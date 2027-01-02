//! Ouroboros handshake protocol implementation.
//!
//! The handshake is the first mini-protocol exchanged on a new connection (protocol ID 0).
//! It negotiates the protocol version and version data before any other communication.
//!
//! ## Client flow
//! 1. Send `MsgProposeVersions` with our supported versions + version data
//! 2. Receive one of:
//!    - `MsgAcceptVersion(version, version_data)` — negotiation succeeded
//!    - `MsgRefuse(version, reason)` — rejected
//!    - `MsgQueryReply(versions)` — if remote was in query mode
//!    - `MsgProposeVersions` — simultaneous open detected
//!
//! ## Server flow
//! 1. Receive `MsgProposeVersions` with remote's supported versions
//! 2. Select highest common version, verify magic, send `MsgAcceptVersion` or `MsgRefuse`
//!
//! ## Wire format (CBOR)
//! - `MsgProposeVersions` = `[0, {version: version_data, ...}]`
//! - `MsgAcceptVersion` = `[1, version, version_data]`
//! - `MsgRefuse` = `[2, [version_mismatch_tag, ...]]`
//! - `MsgQueryReply` = `[3, {version: version_data, ...}]`

pub mod n2c;
pub mod n2n;
mod term;

use minicbor::{Decoder, Encoder};
use std::collections::BTreeMap;
use std::time::Duration;

use crate::error::HandshakeError;
use crate::mux::channel::MuxChannel;

/// Handshake timeout — matches Haskell's 10-second handshake deadline.
/// Prevents indefinite blocking when a peer never responds.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

pub use n2c::N2CVersionData;
pub use n2n::N2NVersionData;

/// Result of a successful handshake.
#[derive(Debug, Clone)]
pub struct HandshakeResult {
    /// Negotiated protocol version.
    pub version: u16,
    /// Whether simultaneous open was detected (received MsgProposeVersions instead of MsgAccept).
    pub simultaneous_open: bool,
    /// Whether this was a query-mode handshake (#880): the peer opened with the
    /// `query` flag set, so we replied with `MsgQueryReply` (the version table)
    /// instead of `MsgAcceptVersion` and the connection carries no
    /// mini-protocols — the caller should close it after the reply. On the
    /// client side this is set when a `MsgQueryReply` was received.
    pub query: bool,
    /// The negotiated (ACCEPTED) `initiator_only` / diffusion-mode flag for
    /// N2N connections — `min(local, remote)` per
    /// `Cardano.Network.NodeToNode.Version.acceptableVersion`, i.e. `true`
    /// (`DataFlow::Unidirectional`) if EITHER side declared `InitiatorOnly`,
    /// `false` (`DataFlow::Duplex`) only when NEITHER side did.
    ///
    /// `None` for N2C (no diffusion-mode concept exists on that transport)
    /// and for the rare client-side query-mode reply (`MsgQueryReply`
    /// carries a version table for enumeration, not an accepted connection —
    /// nothing was actually negotiated).
    ///
    /// It says whether the caller of an ACCEPTED (inbound) N2N connection may
    /// run its own Initiator-role protocols (KeepAlive client, ...) there at
    /// all, not when: a cardano-node that only dials out negotiates `false`
    /// too, so they wait until our governor promotes the peer — see
    /// `.claude/agent-memory/cardano-haskell-oracle/n2n-diffusionmode-dataflow-duplex-gating.md`.
    pub negotiated_initiator_only: Option<bool>,
    /// Whether peer sharing was agreed on: it is on at both ends
    /// (`acceptableVersion`). If not, the connection has no PeerSharing.
    /// `false` where [`Self::negotiated_initiator_only`] is `None`.
    pub negotiated_peer_sharing: bool,
}

// ─── CBOR Message Tags ───

/// MsgProposeVersions tag (client → server).
const MSG_PROPOSE_VERSIONS: u64 = 0;
/// MsgAcceptVersion tag (server → client).
const MSG_ACCEPT_VERSION: u64 = 1;
/// MsgRefuse tag (server → client).
const MSG_REFUSE: u64 = 2;
/// MsgQueryReply tag (server → client, query mode only).
const MSG_QUERY_REPLY: u64 = 3;

/// The longest handshake message: `maxTransmissionUnit` (ouroboros-network
/// 2.1.1.0 `Protocol/Handshake/Codec.hs`). The version table in it has no limit
/// of its own, there or here; this one bounds the work it can cost us.
const MAX_HANDSHAKE_MESSAGE: usize = 4 * 1440;

/// How deep a handshake message may nest: as deep as its bytes allow, so without a bound of
/// its own, as in Haskell. A peer proposes all its versions, and `decodeVersions` reads each
/// with `decodeTerm` and leaves out those it does not know (ouroboros-network 2.1.1.0
/// `Protocol/Handshake/Codec.hs` L230-234): what is in the data of such a version must not
/// end the connection. [`term`] reads it on a stack that grows on the heap, unlike the
/// decoders behind [`crate::codec::MAX_CBOR_DEPTH`].
pub(crate) const MAX_HANDSHAKE_DEPTH: usize = MAX_HANDSHAKE_MESSAGE;

/// The peer's handshake message, within the limits `Codec.hs` sets on it.
async fn receive_message(channel: &mut MuxChannel) -> Result<Vec<u8>, HandshakeError> {
    tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        channel.recv_at_most(MAX_HANDSHAKE_MESSAGE),
    )
    .await
    .map_err(|_| HandshakeError::Timeout)?
    .map_err(HandshakeError::from)
}

/// Run the handshake as the client (initiator) for N2N connections.
///
/// Sends `MsgProposeVersions` with our version table, then waits for the server's response.
/// Returns the negotiated version and whether simultaneous open was detected.
pub async fn run_n2n_handshake_client(
    channel: &mut MuxChannel,
    our_data: &N2NVersionData,
) -> Result<HandshakeResult, HandshakeError> {
    // Build and send MsgProposeVersions
    let msg = encode_propose_versions_n2n(n2n::N2N_VERSIONS, our_data);
    channel.send(msg).await.map_err(HandshakeError::from)?;

    let response = receive_message(channel).await?;

    // On a simultaneous open this is the peer's proposal. Each side has the other's
    // then, both choose the same version, and nothing more is sent: Haskell's client
    // is `Done` there (`MsgReplyVersions`, ouroboros-network 2.1.1.0
    // `Protocol/Handshake/Client.hs` L120-130), and an answer would reach its mux,
    // which has no protocol 0.
    decode_handshake_response(&response, our_data)
}

/// Run the handshake as the server (responder) for N2N connections.
///
/// Receives `MsgProposeVersions`, selects the highest common version, validates
/// magic, and sends `MsgAcceptVersion` or `MsgRefuse`.
pub async fn run_n2n_handshake_server(
    channel: &mut MuxChannel,
    our_data: &N2NVersionData,
) -> Result<HandshakeResult, HandshakeError> {
    let proposal = receive_message(channel).await?;

    let remote_versions = decode_propose_versions_n2n(&proposal)?;

    // Find highest common version
    for &our_version in n2n::N2N_VERSIONS {
        if let Some(their_data) = remote_versions.get(&our_version) {
            let their_data = match their_data {
                Ok(data) => data,
                Err(reason) => {
                    // HandshakeDecodeError (tag 1)
                    let msg = encode_refuse_with_reason(1, our_version, reason);
                    channel.send(msg).await.map_err(HandshakeError::from)?;
                    return Err(HandshakeError::UndecodableVersionData {
                        version: our_version,
                        reason: reason.clone(),
                    });
                }
            };
            // Check if we can accept this version
            if let Some(accepted) = our_data.accept(their_data) {
                // #880: if the peer opened in query mode, reply with
                // MsgQueryReply (our version table, tag 3) instead of
                // MsgAcceptVersion and flag the result as `query` so the caller
                // closes the connection. A query-mode client (e.g. a version
                // enumerator) has no tag-1 arm and would otherwise fail to
                // decode our accept. The Haskell handshake OR's the query flag,
                // so a query proposal from the peer puts us in query mode.
                if their_data.query {
                    let msg = encode_query_reply_n2n(n2n::N2N_VERSIONS, our_data);
                    channel.send(msg).await.map_err(HandshakeError::from)?;
                    return Ok(HandshakeResult {
                        version: our_version,
                        simultaneous_open: false,
                        query: true,
                        negotiated_initiator_only: Some(accepted.initiator_only),
                        negotiated_peer_sharing: accepted.peer_sharing,
                    });
                }
                // #1104: MsgAcceptVersion must carry the NEGOTIATED
                // (accepted) version_data, not our own raw local data.
                // Haskell's `acceptableVersion` (Cardano.Network.NodeToNode.Version)
                // returns `Accept NodeToNodeVersionData { diffusionMode =
                // diffusionMode local `min` diffusionMode remote, peerSharing =
                // peerSharing local <> peerSharing remote, ... }` — a per-field
                // min/AND/OR reduction of local and remote, NOT a copy of
                // either side's raw proposal — and the Handshake protocol
                // driver (Ouroboros.Network.Protocol.Handshake.Server) sends
                // exactly that `Accept`-computed record in `MsgAcceptVersion`.
                // Sending `our_data` unmodified told a peer e.g. peer_sharing
                // was enabled when the negotiated (AND'd) value was disabled.
                let msg = encode_accept_version_n2n(our_version, &accepted);
                channel.send(msg).await.map_err(HandshakeError::from)?;
                return Ok(HandshakeResult {
                    version: our_version,
                    simultaneous_open: false,
                    query: false,
                    negotiated_initiator_only: Some(accepted.initiator_only),
                    negotiated_peer_sharing: accepted.peer_sharing,
                });
            } else {
                // Magic mismatch — use Refused (tag 2) with the matched version and a reason string
                let reason = version_data_mismatch(our_data, their_data);
                let msg = encode_refuse_with_reason(2, our_version, &reason);
                channel.send(msg).await.map_err(HandshakeError::from)?;
                return Err(HandshakeError::NetworkMagicMismatch {
                    ours: our_data.network_magic,
                    theirs: their_data.network_magic,
                });
            }
        }
    }

    // No common version — emit VersionMismatch with our supported version list
    let our_versions: Vec<u16> = n2n::N2N_VERSIONS.to_vec();
    let their_versions: Vec<u16> = remote_versions.keys().copied().collect();
    let msg = encode_refuse_version_mismatch(&our_versions);
    let _ = channel.send(msg).await;
    Err(HandshakeError::VersionMismatch {
        ours: our_versions,
        theirs: their_versions,
    })
}

/// Run the handshake as the client (initiator) for N2C connections.
pub async fn run_n2c_handshake_client(
    channel: &mut MuxChannel,
    our_data: &N2CVersionData,
) -> Result<HandshakeResult, HandshakeError> {
    let msg = encode_propose_versions_n2c(n2c::N2C_VERSIONS, our_data);
    channel.send(msg).await.map_err(HandshakeError::from)?;

    let response = receive_message(channel).await?;

    // Decode, converting wire versions back to logical
    decode_handshake_response_n2c(&response, our_data)
}

/// Run the handshake as the server (responder) for N2C connections.
pub async fn run_n2c_handshake_server(
    channel: &mut MuxChannel,
    our_data: &N2CVersionData,
) -> Result<HandshakeResult, HandshakeError> {
    let proposal = receive_message(channel).await?;

    let remote_versions = decode_propose_versions_n2c(&proposal)?;

    // Find highest common version (N2C versions are already logical after decode)
    for &our_version in n2c::N2C_VERSIONS {
        if let Some(their_data) = remote_versions.get(&our_version) {
            let their_data = match their_data {
                Ok(data) => data,
                Err(reason) => {
                    // HandshakeDecodeError (tag 1)
                    let msg =
                        encode_refuse_with_reason(1, n2c::encode_n2c_version(our_version), reason);
                    channel.send(msg).await.map_err(HandshakeError::from)?;
                    return Err(HandshakeError::UndecodableVersionData {
                        version: our_version,
                        reason: reason.clone(),
                    });
                }
            };
            if let Some(accepted) = our_data.accept(their_data) {
                // #1101: if the peer opened in query mode, reply with
                // MsgQueryReply (our version table, tag 3) instead of
                // MsgAcceptVersion and flag the result as `query` so the
                // caller closes the connection — mirrors
                // `run_n2n_handshake_server`'s #880 query-mode branch, which
                // this function had never implemented.
                if their_data.query {
                    let msg = encode_query_reply_n2c(n2c::N2C_VERSIONS, our_data);
                    channel.send(msg).await.map_err(HandshakeError::from)?;
                    return Ok(HandshakeResult {
                        version: our_version,
                        simultaneous_open: false,
                        query: true,
                        // N2C has no diffusion-mode/DataFlow concept.
                        negotiated_initiator_only: None,
                        negotiated_peer_sharing: false,
                    });
                }
                // #1104: send the NEGOTIATED (accepted) version_data, not our
                // raw local data — see the identical fix + Haskell grounding
                // in `run_n2n_handshake_server` above. For N2CVersionData's
                // current two fields this happens to be byte-identical to
                // `our_data` in every case reachable here (network_magic must
                // already match to reach `Some`, and `query` can only differ
                // in the direction that diverts into the MsgQueryReply arm
                // above), but using the accepted value is still the correct
                // and robust thing to send — it stops being an accident the
                // moment N2CVersionData grows a field with real min/AND/OR
                // semantics, the way N2NVersionData already has.
                let msg = encode_accept_version_n2c(our_version, &accepted);
                channel.send(msg).await.map_err(HandshakeError::from)?;
                return Ok(HandshakeResult {
                    version: our_version,
                    simultaneous_open: false,
                    query: false,
                    // N2C has no diffusion-mode/DataFlow concept.
                    negotiated_initiator_only: None,
                    negotiated_peer_sharing: false,
                });
            } else {
                // Magic mismatch — use Refused (tag 2); wire-encode the version number
                let msg = encode_refuse_with_reason(
                    2,
                    n2c::encode_n2c_version(our_version),
                    &version_data_mismatch(our_data, their_data),
                );
                channel.send(msg).await.map_err(HandshakeError::from)?;
                return Err(HandshakeError::NetworkMagicMismatch {
                    ours: our_data.network_magic,
                    theirs: their_data.network_magic,
                });
            }
        }
    }

    // No common version — emit VersionMismatch with our supported version list (wire-encoded)
    let our_versions: Vec<u16> = n2c::N2C_VERSIONS.to_vec();
    let their_versions: Vec<u16> = remote_versions.keys().copied().collect();
    let wire_versions: Vec<u16> = our_versions
        .iter()
        .map(|&v| n2c::encode_n2c_version(v))
        .collect();
    let msg = encode_refuse_version_mismatch(&wire_versions);
    let _ = channel.send(msg).await;
    Err(HandshakeError::VersionMismatch {
        ours: our_versions,
        theirs: their_versions,
    })
}

/// Query the peer's full supported-version table over N2N
/// (`dugite-cli ping -Q`/`--query-versions`, #1091).
///
/// Distinct from `run_n2n_handshake_client`'s `HandshakeResult`, which
/// collapses a query reply into a single best-match version and DISCARDS
/// each entry's `N2NVersionData` (`decode_handshake_response`'s
/// `MSG_QUERY_REPLY` arm — correct for #880's negotiation-diagnostic use,
/// insufficient for listing every version with its own initiator/peer-
/// sharing flags, which is what `ping -Q` needs to report).
///
/// Handles two reply shapes, both verified against real peers: a
/// `MsgQueryReply` (tag 3) carrying the full version table — what a real
/// cardano-node's N2C/N2N server sends — and, for interop with a server
/// that does not implement query mode at all, a plain `MsgAcceptVersion`
/// (tag 1) is treated as a one-entry table (the single version it
/// accepted). A real `cardano-cli ping -Q` against dugite-node's own N2C
/// socket was observed doing exactly this fallback.
pub async fn query_n2n_versions(
    channel: &mut MuxChannel,
    network_magic: u64,
) -> Result<QueriedVersions<N2NVersionData>, HandshakeError> {
    let mut our_data = N2NVersionData::new(network_magic, true, false);
    our_data.query = true;
    let msg = encode_propose_versions_n2n(n2n::N2N_VERSIONS, &our_data);
    channel.send(msg).await.map_err(HandshakeError::from)?;

    let response = receive_message(channel).await?;

    decode_query_reply_n2n(&response)
}

/// As [`query_n2n_versions`], for N2C.
pub async fn query_n2c_versions(
    channel: &mut MuxChannel,
    network_magic: u64,
) -> Result<QueriedVersions<N2CVersionData>, HandshakeError> {
    let mut our_data = N2CVersionData::new(network_magic);
    our_data.query = true;
    let msg = encode_propose_versions_n2c(n2c::N2C_VERSIONS, &our_data);
    channel.send(msg).await.map_err(HandshakeError::from)?;

    let response = receive_message(channel).await?;

    decode_query_reply_n2c(&response)
}

/// The versions of a queried peer that we know, each with its version data or
/// the reason why that does not decode (`decodeQueryResult`).
pub type QueriedVersions<T> = Vec<(u16, Result<T, String>)>;

fn decode_query_reply_n2n(data: &[u8]) -> Result<QueriedVersions<N2NVersionData>, HandshakeError> {
    decode_query_reply(data, known_n2n, N2NVersionData::decode)
}

fn decode_query_reply_n2c(data: &[u8]) -> Result<QueriedVersions<N2CVersionData>, HandshakeError> {
    decode_query_reply(data, known_n2c, N2CVersionData::decode)
}

fn decode_query_reply<T>(
    data: &[u8],
    known: fn(u16) -> Option<u16>,
    decode: DecodeData<T>,
) -> Result<QueriedVersions<T>, HandshakeError> {
    let mut dec = Decoder::new(data);
    match decode_head(&mut dec)? {
        // Server does not implement query mode; it just accepted the best
        // common version. Report that single version — see doc comment.
        (MSG_ACCEPT_VERSION, 3) => {
            let version = decode_accepted_version(&mut dec, known)?;
            Ok(vec![(version, decode(&mut dec, version))])
        }
        (MSG_REFUSE, 2) => Err(decode_refuse_reason(&mut dec)),
        (MSG_QUERY_REPLY, 2) => {
            let versions = decode_proposed(&mut dec, known, decode)?;
            Ok(versions.into_iter().collect())
        }
        head => Err(unexpected_message(head)),
    }
}

// ─── Encoding helpers ───

/// Encode MsgProposeVersions for N2N: `[0, {version: version_data, ...}]`.
///
/// Map keys MUST be sorted in ascending order — the Haskell node requires
/// canonical CBOR encoding (RFC 7049 §3.9) for the handshake map.
fn encode_propose_versions_n2n(versions: &[u16], data: &N2NVersionData) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    enc.array(2).expect("infallible");
    enc.u64(MSG_PROPOSE_VERSIONS).expect("infallible");
    // Sort versions ascending for canonical CBOR map key ordering
    let mut sorted_versions: Vec<u16> = versions.to_vec();
    sorted_versions.sort();
    enc.map(sorted_versions.len() as u64).expect("infallible");
    for v in &sorted_versions {
        enc.u16(*v).expect("infallible");
        data.encode(&mut enc);
    }
    buf
}

/// Encode MsgProposeVersions for N2C with bit-15 wire encoding.
///
/// Map keys MUST be sorted ascending (canonical CBOR).
fn encode_propose_versions_n2c(versions: &[u16], data: &N2CVersionData) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    enc.array(2).expect("infallible");
    enc.u64(MSG_PROPOSE_VERSIONS).expect("infallible");
    let mut sorted_versions: Vec<u16> = versions.to_vec();
    sorted_versions.sort();
    enc.map(sorted_versions.len() as u64).expect("infallible");
    for v in &sorted_versions {
        enc.u16(n2c::encode_n2c_version(*v)).expect("infallible");
        data.encode(&mut enc);
    }
    buf
}

/// Encode MsgQueryReply for N2N: `[3, {version: version_data, ...}]` (#880).
///
/// Sent by the responder when the initiator opened the handshake in query mode:
/// it carries our full version table (same map shape as MsgProposeVersions) so
/// the querying tool can enumerate supported versions, then the connection is
/// closed. Map keys MUST be sorted ascending (canonical CBOR).
fn encode_query_reply_n2n(versions: &[u16], data: &N2NVersionData) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    enc.array(2).expect("infallible");
    enc.u64(MSG_QUERY_REPLY).expect("infallible");
    let mut sorted_versions: Vec<u16> = versions.to_vec();
    sorted_versions.sort();
    enc.map(sorted_versions.len() as u64).expect("infallible");
    for v in &sorted_versions {
        enc.u16(*v).expect("infallible");
        data.encode(&mut enc);
    }
    buf
}

/// Encode MsgQueryReply for N2C: `[3, {version: version_data, ...}]` (#1101).
///
/// Sent by the responder when the initiator opened the N2C handshake in query
/// mode: mirrors `encode_query_reply_n2n`, carrying our full version table so
/// the querying tool can enumerate supported versions, then the connection is
/// closed. Versions are wire-encoded with bit-15 set, same as
/// `encode_propose_versions_n2c`. Map keys MUST be sorted ascending
/// (canonical CBOR).
fn encode_query_reply_n2c(versions: &[u16], data: &N2CVersionData) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    enc.array(2).expect("infallible");
    enc.u64(MSG_QUERY_REPLY).expect("infallible");
    let mut sorted_versions: Vec<u16> = versions.to_vec();
    sorted_versions.sort();
    enc.map(sorted_versions.len() as u64).expect("infallible");
    for v in &sorted_versions {
        enc.u16(n2c::encode_n2c_version(*v)).expect("infallible");
        data.encode(&mut enc);
    }
    buf
}

/// Encode MsgAcceptVersion for N2N: `[1, version, version_data]`.
fn encode_accept_version_n2n(version: u16, data: &N2NVersionData) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    enc.array(3).expect("infallible");
    enc.u64(MSG_ACCEPT_VERSION).expect("infallible");
    enc.u16(version).expect("infallible");
    data.encode(&mut enc);
    buf
}

/// Encode MsgAcceptVersion for N2C with bit-15 wire encoding.
fn encode_accept_version_n2c(version: u16, data: &N2CVersionData) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    enc.array(3).expect("infallible");
    enc.u64(MSG_ACCEPT_VERSION).expect("infallible");
    enc.u16(n2c::encode_n2c_version(version))
        .expect("infallible");
    data.encode(&mut enc);
    buf
}

/// Encode MsgRefuse for a VersionMismatch: `[2, [0, [v1, v2, ...]]]`.
///
/// Per CDDL `refuseReasonVersionMismatch = (0, [*versionNumber])`.
/// The second element is a list of the versions *we* support, in ascending order
/// (`Map.keys` in `acceptOrRefuse`) — not a `(version, reason_text)` pair as was
/// previously (incorrectly) encoded.
fn encode_refuse_version_mismatch(our_versions: &[u16]) -> Vec<u8> {
    let mut our_versions = our_versions.to_vec();
    our_versions.sort_unstable();
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    enc.array(2).expect("infallible");
    enc.u64(MSG_REFUSE).expect("infallible");
    // RefuseReason: [0, [v1, v2, ...]] — tag 0 with our supported version list
    enc.array(2).expect("infallible");
    enc.u8(0).expect("infallible");
    enc.array(our_versions.len() as u64).expect("infallible");
    for v in &our_versions {
        enc.u16(*v).expect("infallible");
    }
    buf
}

/// Encode MsgRefuse for a non-version-mismatch reason: `[2, [tag, version, reason_text]]`.
///
/// Used for HandshakeDecodeError (tag 1) and Refused (tag 2), both of which carry
/// `(tag, versionNumber, text)` per the CDDL spec.
fn encode_refuse_with_reason(tag: u8, version: u16, reason: &str) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    enc.array(2).expect("infallible");
    enc.u64(MSG_REFUSE).expect("infallible");
    // RefuseReason: [tag, version, reason_text]
    enc.array(3).expect("infallible");
    enc.u8(tag).expect("infallible");
    enc.u16(version).expect("infallible");
    enc.str(reason).expect("infallible");
    buf
}

/// The reason `acceptableVersion` refuses another network's version data with (ouroboros-network
/// f4bf3dd066 `NodeToNode/Version.hs` L146-148, `NodeToClient/Version.hs` L130-132).
fn version_data_mismatch<T: std::fmt::Display>(ours: &T, theirs: &T) -> String {
    format!("version data mismatch: {ours} /= {theirs}")
}

// ─── Decoding helpers ───

/// The versions of a proposal that we know, each with its version data or the
/// reason why that does not decode.
///
/// A peer is only held to the data of the version that is negotiated:
/// `acceptOrRefuse` decodes the greatest common one and no other
/// (ouroboros-network 2.1.1.0 `Handshake/Client.hs` L197-210).
type ProposedVersions<T> = BTreeMap<u16, Result<T, String>>;

fn invalid(e: minicbor::decode::Error) -> HandshakeError {
    HandshakeError::DecodeError(e.to_string())
}

/// Decodes the version data of a version, or says with cardano-node's words why it cannot.
type DecodeData<T> = fn(&mut Decoder<'_>, u16) -> Result<T, String>;

/// `decodeNetworkMagic`: a `Word32`.
fn decode_network_magic(magic: i64) -> Result<u64, String> {
    match u32::try_from(magic) {
        Ok(magic) => Ok(u64::from(magic)),
        Err(_) => Err(format!("networkMagic out of bound: {magic}")),
    }
}

/// The tag of a message and the length of its list. As in `codecHandshake`, each
/// message is known by both, and the length is definite.
fn decode_head(dec: &mut Decoder<'_>) -> Result<(u64, u64), HandshakeError> {
    let len = dec.array().map_err(invalid)?.ok_or_else(|| {
        HandshakeError::DecodeError("indefinite message list not supported".to_string())
    })?;
    Ok((dec.u64().map_err(invalid)?, len))
}

fn unexpected_message((tag, len): (u64, u64)) -> HandshakeError {
    HandshakeError::DecodeError(format!(
        "unexpected handshake message: tag {tag}, list length {len}"
    ))
}

/// Decode a version map, as `decodeVersions` does (ouroboros-network 2.1.1.0
/// `Protocol/Handshake/Codec.hs`). `known` turns a version number on the wire
/// into ours, if it is one we support. The others are skipped, whatever their key
/// is: a peer proposes all its versions, and the data of older ones has another
/// shape. The known ones must come in ascending order, each once.
fn decode_versions<'b>(
    dec: &mut Decoder<'b>,
    known: fn(u16) -> Option<u16>,
) -> Result<BTreeMap<u16, &'b [u8]>, HandshakeError> {
    let map_len = dec
        .map()
        .map_err(invalid)?
        .ok_or_else(|| HandshakeError::DecodeError("indefinite map not supported".to_string()))?;

    let mut versions = BTreeMap::new();
    // An entry takes two bytes or more, so the message ends this soon enough
    // whatever length the map claims.
    for _ in 0..map_len {
        let mut item = || term::next_term(dec).map_err(HandshakeError::DecodeError);
        let (key, data) = (item()?, item()?);
        let Some(version) = Decoder::new(key).u16().ok().and_then(known) else {
            continue;
        };
        if versions
            .last_key_value()
            .is_some_and(|(last, _)| version <= *last)
        {
            return Err(HandshakeError::DecodeError(format!(
                "unordered version {version}"
            )));
        }
        versions.insert(version, data);
    }
    Ok(versions)
}

/// The version map of a `MsgProposeVersions`.
fn decode_proposed<T>(
    dec: &mut Decoder<'_>,
    known: fn(u16) -> Option<u16>,
    decode: DecodeData<T>,
) -> Result<ProposedVersions<T>, HandshakeError> {
    let versions = decode_versions(dec, known)?;
    Ok(versions
        .into_iter()
        .map(|(version, data)| (version, decode(&mut Decoder::new(data), version)))
        .collect())
}

/// The version of a `MsgAcceptVersion`, which must be one we know.
fn decode_accepted_version(
    dec: &mut Decoder<'_>,
    known: fn(u16) -> Option<u16>,
) -> Result<u16, HandshakeError> {
    let version = dec.u16().map_err(invalid)?;
    known(version).ok_or_else(|| {
        HandshakeError::DecodeError(format!(
            "MsgAcceptVersion: not recognized version {version}"
        ))
    })
}

fn known_n2n(version: u16) -> Option<u16> {
    n2n::N2N_VERSIONS.contains(&version).then_some(version)
}

/// Without bit 15 it is a node-to-node version, which no client may propose.
fn known_n2c(wire_version: u16) -> Option<u16> {
    let version = n2c::decode_n2c_version(wire_version);
    (n2c::is_n2c_version(wire_version) && n2c::N2C_VERSIONS.contains(&version)).then_some(version)
}

/// Decode a `MsgProposeVersions`.
fn decode_propose_versions<T>(
    data: &[u8],
    known: fn(u16) -> Option<u16>,
    decode: DecodeData<T>,
) -> Result<ProposedVersions<T>, HandshakeError> {
    let mut dec = Decoder::new(data);
    match decode_head(&mut dec)? {
        (MSG_PROPOSE_VERSIONS, 2) => decode_proposed(&mut dec, known, decode),
        head => Err(unexpected_message(head)),
    }
}

/// Decode MsgProposeVersions for N2N. Returns a map of version → version_data.
fn decode_propose_versions_n2n(
    data: &[u8],
) -> Result<ProposedVersions<N2NVersionData>, HandshakeError> {
    decode_propose_versions(data, known_n2n, N2NVersionData::decode)
}

/// Decode MsgProposeVersions for N2C. Converts wire versions (bit-15) to logical.
fn decode_propose_versions_n2c(
    data: &[u8],
) -> Result<ProposedVersions<N2CVersionData>, HandshakeError> {
    decode_propose_versions(data, known_n2c, N2CVersionData::decode)
}

/// Both decoders of a `MsgProposeVersions`, for the fuzz target.
#[doc(hidden)]
pub fn fuzz_propose_versions(data: &[u8]) {
    // What a refusal would quote, see `term`. The text around it is shorter than 100.
    let bounded = |reason: &String| {
        assert!(reason.is_ascii());
        assert!(reason.len() <= data.len() * term::MAX_SHOWN_PER_BYTE + 100);
    };
    if let Ok(versions) = decode_propose_versions_n2n(data) {
        versions
            .values()
            .filter_map(|data| data.as_ref().err())
            .for_each(bounded);
    }
    if let Ok(versions) = decode_propose_versions_n2c(data) {
        versions
            .values()
            .filter_map(|data| data.as_ref().err())
            .for_each(bounded);
    }
}

/// Decode a RefuseReason from a CBOR decoder positioned after the `[2, ...]` tag.
///
/// RefuseReason variants per CDDL:
/// - `[0, [v1, v2, ...]]` — VersionMismatch
/// - `[1, version, reason_text]` — HandshakeDecodeError
/// - `[2, version, reason_text]` — Refused
fn decode_refuse_reason(dec: &mut Decoder<'_>) -> HandshakeError {
    let _reason_arr = dec.array().ok();
    let reason_tag = dec.u8().unwrap_or(255);
    let reason = match reason_tag {
        0 => {
            // VersionMismatch: [0, [v1, v2, ...]] per CDDL refuseReasonVersionMismatch.
            //
            // #554: the peer may declare `array(u64::MAX)`, so stop at the end of
            // the message.
            let versions: Vec<u16> = if let Ok(Some(n)) = dec.array() {
                (0..n).map_while(|_| dec.u16().ok()).collect()
            } else {
                vec![]
            };
            format!("version mismatch; remote supports: {versions:?}")
        }
        1 => {
            // HandshakeDecodeError: [1, version, reason_text]
            let v = dec.u16().unwrap_or(0);
            let r = dec.str().unwrap_or("unknown").to_owned();
            format!("handshake decode error (v{v}): {r}")
        }
        2 => {
            // Refused: [2, version, reason_text]
            let v = dec.u16().unwrap_or(0);
            let r = dec.str().unwrap_or("unknown").to_owned();
            format!("refused (v{v}): {r}")
        }
        _ => format!("unknown refuse reason tag {reason_tag}"),
    };
    HandshakeError::Refused { version: 0, reason }
}

/// Decode a handshake response (MsgAcceptVersion, MsgRefuse, or MsgProposeVersions for N2N).
///
/// On simultaneous open (receiving MsgProposeVersions instead of MsgAcceptVersion), decodes
/// the remote's version map and negotiates the highest common version — effectively acting
/// as the responder. Both sides do this and converge on the same version since `N2N_VERSIONS`
/// preference order is identical.
fn decode_handshake_response(
    data: &[u8],
    our_data: &N2NVersionData,
) -> Result<HandshakeResult, HandshakeError> {
    let mut dec = Decoder::new(data);
    match decode_head(&mut dec)? {
        (MSG_ACCEPT_VERSION, 3) => {
            let version = decode_accepted_version(&mut dec, known_n2n)?;
            // #880: a peer that accepts with another network magic is on another
            // network. Data that does not decode ends the handshake too, as it
            // would hide the magic: `handshakeClientPeer` gives
            // `HandshakeDecodeError` (ouroboros-network 2.1.1.0
            // `Protocol/Handshake/Client.hs` L154-159). In every version we
            // propose the data has the one shape `N2NVersionData` decodes.
            //
            // #1104 established that a real Handshake responder (dugite's own
            // server, and — per the driver read pinned in
            // handshake-driver-msgacceptversion-negotiated-payload.md — every
            // real cardano-node) sends the AGREED (already-negotiated) data in
            // MsgAcceptVersion, never a raw echo. So `their_data` decoded here
            // already IS the negotiated value — no need to re-run `accept()`.
            let their_data = N2NVersionData::decode(&mut dec, version)
                .map_err(|reason| HandshakeError::UndecodableVersionData { version, reason })?;
            if their_data.network_magic != our_data.network_magic {
                return Err(HandshakeError::NetworkMagicMismatch {
                    ours: our_data.network_magic,
                    theirs: their_data.network_magic,
                });
            }
            Ok(HandshakeResult {
                version,
                simultaneous_open: false,
                query: false,
                negotiated_initiator_only: Some(their_data.initiator_only),
                // Not what the responder says alone: `handshakeClientPeer`
                // applies `acceptableVersion` to its answer once more.
                negotiated_peer_sharing: our_data.peer_sharing && their_data.peer_sharing,
            })
        }
        // Nothing was accepted, and the reply is not held to our magic.
        (MSG_QUERY_REPLY, 2) if !our_data.query => Err(HandshakeError::DecodeError(
            "the peer answered a version query, but we asked none".to_string(),
        )),
        (MSG_QUERY_REPLY, 2) => {
            // #880: the responder answered our query-mode proposal with its
            // version table. Return the highest version we both support (best
            // effort) flagged as a query result; the caller closes the
            // connection (no mini-protocols run in query mode).
            //
            // The data is not decoded, so that bad data of one version does not
            // lose the others (`decodeQueryResult` keeps a result for each).
            let their_versions = decode_versions(&mut dec, known_n2n)?;
            let version = n2n::N2N_VERSIONS
                .iter()
                .find(|v| their_versions.contains_key(v))
                .copied()
                .unwrap_or(0);
            Ok(HandshakeResult {
                version,
                simultaneous_open: false,
                query: true,
                // A query-mode reply enumerates the peer's version table; no
                // connection was actually negotiated.
                negotiated_initiator_only: None,
                negotiated_peer_sharing: false,
            })
        }
        (MSG_REFUSE, 2) => Err(decode_refuse_reason(&mut dec)),
        (MSG_PROPOSE_VERSIONS, 2) => {
            // Simultaneous open — the remote also sent MsgProposeVersions.
            // Decode their version map and negotiate from it, acting as responder.
            let remote_versions = decode_proposed(&mut dec, known_n2n, N2NVersionData::decode)?;

            // Find highest common version (same logic as server-side negotiation)
            for &our_version in n2n::N2N_VERSIONS {
                if let Some(their_data) = remote_versions.get(&our_version) {
                    let their_data = their_data.as_ref().map_err(|reason| {
                        HandshakeError::UndecodableVersionData {
                            version: our_version,
                            reason: reason.clone(),
                        }
                    })?;
                    if let Some(accepted) = our_data.accept(their_data) {
                        return Ok(HandshakeResult {
                            version: our_version,
                            simultaneous_open: true,
                            query: false,
                            negotiated_initiator_only: Some(accepted.initiator_only),
                            negotiated_peer_sharing: accepted.peer_sharing,
                        });
                    }
                    // Magic mismatch on a matching version — reject
                    return Err(HandshakeError::NetworkMagicMismatch {
                        ours: our_data.network_magic,
                        theirs: their_data.network_magic,
                    });
                }
            }

            // No common version
            let our_versions: Vec<u16> = n2n::N2N_VERSIONS.to_vec();
            let their_versions: Vec<u16> = remote_versions.keys().copied().collect();
            Err(HandshakeError::VersionMismatch {
                ours: our_versions,
                theirs: their_versions,
            })
        }
        head => Err(unexpected_message(head)),
    }
}

/// Decode a handshake response for N2C (with bit-15 version decoding).
fn decode_handshake_response_n2c(
    data: &[u8],
    our_data: &N2CVersionData,
) -> Result<HandshakeResult, HandshakeError> {
    let mut dec = Decoder::new(data);
    match decode_head(&mut dec)? {
        (MSG_ACCEPT_VERSION, 3) => {
            let version = decode_accepted_version(&mut dec, known_n2c)?;
            // As in `decode_handshake_response`: another magic is another network,
            // and data that does not decode could hide it.
            let their_data = N2CVersionData::decode(&mut dec, version)
                .map_err(|reason| HandshakeError::UndecodableVersionData { version, reason })?;
            if their_data.network_magic != our_data.network_magic {
                return Err(HandshakeError::NetworkMagicMismatch {
                    ours: our_data.network_magic,
                    theirs: their_data.network_magic,
                });
            }
            Ok(HandshakeResult {
                version,
                simultaneous_open: false,
                query: false,
                // N2C has no diffusion-mode/DataFlow concept.
                negotiated_initiator_only: None,
                negotiated_peer_sharing: false,
            })
        }
        (MSG_REFUSE, 2) => Err(decode_refuse_reason(&mut dec)),
        head => Err(unexpected_message(head)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::PROTOCOL_HANDSHAKE;

    /// A responder that accepts with peer sharing on, although we proposed it
    /// off, does not turn it on: `handshakeClientPeer` applies
    /// `acceptableVersion` to the answer (ouroboros-network 2.1.1.0
    /// `Protocol/Handshake/Client.hs` L161-168).
    #[test]
    fn the_responder_alone_does_not_agree_on_peer_sharing() {
        for (ours, theirs) in [(true, true), (true, false), (false, true), (false, false)] {
            let answer = encode_accept_version_n2n(14, &N2NVersionData::new(2, false, theirs));
            let result = decode_handshake_response(&answer, &N2NVersionData::new(2, false, ours));
            let agreed = result.unwrap().negotiated_peer_sharing;
            assert_eq!(agreed, ours && theirs, "ours {ours}, theirs {theirs}");
        }
    }

    /// #880: query mode — the responder answers a query-mode proposal with
    /// MsgQueryReply (tag 3, the version table), and the client decodes it as a
    /// query result rather than choking on an unexpected tag.
    #[test]
    fn query_mode_reply_roundtrip() {
        let our_data = N2NVersionData::new(2, false, true);
        // Server-side: encode MsgQueryReply as we would emit it.
        let reply = encode_query_reply_n2n(n2n::N2N_VERSIONS, &our_data);
        // First byte structure: array(2), tag 3.
        let mut dec = Decoder::new(&reply);
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u64().unwrap(), MSG_QUERY_REPLY);

        // Client-side: decode_handshake_response must classify it as a query,
        // if we asked one. If not, the peer accepted nothing.
        let asked = N2NVersionData {
            query: true,
            ..our_data.clone()
        };
        let result = decode_handshake_response(&reply, &our_data);
        assert!(result.is_err(), "we asked no query: {result:?}");
        let result = decode_handshake_response(&reply, &asked).unwrap();
        assert!(result.query, "MsgQueryReply must yield a query result");
        assert!(
            n2n::N2N_VERSIONS.contains(&result.version),
            "query result reports a common version"
        );
    }

    /// #880: a MsgAcceptVersion whose version_data carries a DIFFERENT network
    /// magic than ours must be rejected at handshake (cross-network peer),
    /// rather than the accepted version_data being silently discarded.
    #[test]
    fn accept_version_with_mismatched_magic_is_rejected() {
        let ours = N2NVersionData::new(2, false, true); // preview magic 2
        let theirs = N2NVersionData::new(764824073, false, true); // mainnet magic
        let accept = encode_accept_version_n2n(n2n::N2N_VERSIONS[0], &theirs);
        let result = decode_handshake_response(&accept, &ours);
        assert!(
            matches!(
                result,
                Err(HandshakeError::NetworkMagicMismatch {
                    ours: 2,
                    theirs: 764824073
                })
            ),
            "cross-network MsgAcceptVersion must be rejected, got: {result:?}"
        );

        // Sanity: a matching magic still accepts.
        let ok = encode_accept_version_n2n(n2n::N2N_VERSIONS[0], &ours);
        assert!(decode_handshake_response(&ok, &ours).is_ok());
    }

    /// `MsgAcceptVersion` with version 14 and this version data.
    fn accept_v14(version_data: &[u8]) -> Vec<u8> {
        [&[0x83, 0x01, 0x0e][..], version_data].concat()
    }

    /// Version data that does not decode ends the handshake: it can hide that
    /// the peer is on another network (ouroboros-network 2.1.1.0
    /// `Protocol/Handshake/Client.hs` L154-159).
    #[test]
    fn accept_version_with_undecodable_data_is_rejected() {
        let ours = N2NVersionData::new(2, false, true);
        for (version_data, what) in [
            (&[0x84, 0x02, 0xf4, 0x02, 0xf4][..], "peerSharing 2"),
            (
                &[0x84, 0x01, 0xf4, 0x02, 0xf4][..],
                "peerSharing 2, magic 1",
            ),
            (&[0x82, 0x02, 0xf4][..], "two fields, as before version 11"),
            (&[][..], "none"),
        ] {
            let result = decode_handshake_response(&accept_v14(version_data), &ours);
            assert!(
                matches!(
                    result,
                    Err(HandshakeError::UndecodableVersionData { version: 14, .. })
                ),
                "{what}: {result:?}"
            );
        }

        // The same bytes with peerSharing 1: only the magic decides.
        let answer = |magic| accept_v14(&[0x84, magic, 0xf4, 0x01, 0xf4]);
        assert!(decode_handshake_response(&answer(2), &ours).is_ok());
        assert!(matches!(
            decode_handshake_response(&answer(1), &ours),
            Err(HandshakeError::NetworkMagicMismatch { ours: 2, theirs: 1 })
        ));
    }

    /// Bad version data of one version in a `MsgQueryReply` leaves the others
    /// readable.
    #[test]
    fn query_reply_with_undecodable_data_is_read_to_the_end() {
        let bad = [0x84, 0x02, 0xf4, 0x02, 0xf4];
        let good = [0x84, 0x02, 0xf4, 0x01, 0xf4];
        let reply = [&[0x82, 0x03, 0xa2, 0x0e][..], &bad, &[0x0f], &good].concat();
        let ours = N2NVersionData {
            query: true,
            ..N2NVersionData::new(2, false, true)
        };
        let result = decode_handshake_response(&reply, &ours).unwrap();
        assert!(result.query);
        assert_eq!(result.version, 15);

        // `ping -Q` shows both (`decodeQueryResult`), and so for N2C.
        let versions = decode_query_reply_n2n(&reply).map(|versions| versions.len());
        assert!(matches!(versions, Ok(2)), "{versions:?}");
        let reply = [0x82, 0x03, 0xa1, 0x19, 0x80, 0x17, 0x81, 0x02];
        let versions = decode_query_reply_n2c(&reply).map(|versions| versions.len());
        assert!(matches!(versions, Ok(1)), "{versions:?}");
    }

    #[test]
    fn n2n_propose_encode_decode_roundtrip() {
        let data = N2NVersionData::new(2, false, true);
        let encoded = encode_propose_versions_n2n(n2n::N2N_VERSIONS, &data);
        let decoded = decode_propose_versions_n2n(&encoded).unwrap();
        assert!(decoded.contains_key(&14));
        assert!(decoded.contains_key(&15));
        assert_eq!(decoded[&14].as_ref().unwrap().network_magic, 2);
        assert!(decoded[&15].as_ref().unwrap().peer_sharing);
    }

    #[test]
    fn n2n_accept_encode_decode() {
        let data = N2NVersionData::new(2, false, true);
        let encoded = encode_accept_version_n2n(15, &data);
        let result = decode_handshake_response(&encoded, &data).unwrap();
        assert_eq!(result.version, 15);
        assert!(!result.simultaneous_open);
    }

    #[test]
    fn n2n_refuse_version_mismatch_decode() {
        // VersionMismatch (tag 0): [0, [v1, v2, ...]] per CDDL
        let data = N2NVersionData::new(2, false, true);
        let encoded = encode_refuse_version_mismatch(&[14, 15]);
        let result = decode_handshake_response(&encoded, &data);
        assert!(result.is_err());
        if let Err(HandshakeError::Refused { reason, .. }) = result {
            assert!(
                reason.contains("version mismatch"),
                "expected 'version mismatch' in reason, got: {reason}"
            );
        } else {
            panic!("expected HandshakeError::Refused");
        }
    }

    #[test]
    fn n2n_refuse_refused_decode() {
        // Refused (tag 2): [2, version, reason_text]
        let data = N2NVersionData::new(2, false, true);
        let encoded = encode_refuse_with_reason(2, 15, "bad magic");
        let result = decode_handshake_response(&encoded, &data);
        assert!(result.is_err());
        if let Err(HandshakeError::Refused { reason, .. }) = result {
            assert!(reason.contains("bad magic"));
        } else {
            panic!("expected HandshakeError::Refused");
        }
    }

    #[test]
    fn n2c_propose_encode_decode_roundtrip() {
        let data = N2CVersionData::new(2);
        let encoded = encode_propose_versions_n2c(n2c::N2C_VERSIONS, &data);
        let decoded = decode_propose_versions_n2c(&encoded).unwrap();
        // As logical versions.
        assert_eq!(decoded.len(), n2c::N2C_VERSIONS.len());
        for v in n2c::N2C_VERSIONS {
            assert_eq!(decoded[v].as_ref().unwrap().network_magic, 2);
        }
    }

    #[test]
    fn n2c_accept_encode_decode() {
        let data = N2CVersionData::new(2);
        let encoded = encode_accept_version_n2c(23, &data);
        let result = decode_handshake_response_n2c(&encoded, &data).unwrap();
        assert_eq!(result.version, 23); // logical, not wire

        // #880: a mismatched magic on the accepted version_data is rejected.
        let ours = N2CVersionData::new(1);
        assert!(matches!(
            decode_handshake_response_n2c(&encoded, &ours),
            Err(HandshakeError::NetworkMagicMismatch { .. })
        ));
    }

    #[test]
    fn n2c_bit15_wire_format() {
        // Verify the wire format contains bit-15 encoded versions
        let data = N2CVersionData::new(2);
        let encoded = encode_propose_versions_n2c(&[n2c::N2C_V23], &data);
        // The encoded bytes should contain 32791 (V23 | 0x8000) as a CBOR integer
        let mut dec = Decoder::new(&encoded);
        dec.array().unwrap(); // outer array
        dec.u64().unwrap(); // tag 0
        let map_len = dec.map().unwrap().unwrap();
        assert_eq!(map_len, 1);
        let wire_version = dec.u16().unwrap();
        assert_eq!(wire_version, 32791); // 23 | 0x8000
    }

    /// #1101: `run_n2c_handshake_server` never checked the client's `query`
    /// flag and always replied with `MsgAcceptVersion`, unlike its N2N
    /// sibling `run_n2n_handshake_server` (which has the correct branch —
    /// see `query_mode_reply_roundtrip` above). Drives the REAL server
    /// function through a `MuxChannel` backed by plain mpsc queues (the same
    /// idiom used by every other protocol server test in this crate, e.g.
    /// `peersharing::server::tests::make_test_channel`), sends a
    /// `MsgProposeVersions` with `query = true`, and asserts the reply on the
    /// wire is `MsgQueryReply` (tag 3) carrying the full `N2C_VERSIONS`
    /// table — not a lone `MsgAcceptVersion` (tag 1).
    #[tokio::test]
    async fn n2c_query_mode_server_replies_with_query_reply() {
        use bytes::Bytes;
        use std::sync::atomic::AtomicUsize;
        use std::sync::Arc;
        use tokio::sync::mpsc;

        let (egress_tx, mut egress_rx) = mpsc::channel(8);
        let (ingress_tx, ingress_rx) = mpsc::channel(8);
        let mut channel = MuxChannel::new(
            0,
            crate::mux::Direction::ResponderDir,
            egress_tx,
            ingress_rx,
            65536,
            Arc::new(AtomicUsize::new(0)),
        );

        let our_data = N2CVersionData::new(2);
        let handle =
            tokio::spawn(async move { run_n2c_handshake_server(&mut channel, &our_data).await });

        // Client opens in query mode.
        let their_data = N2CVersionData {
            network_magic: 2,
            query: true,
        };
        let proposal = encode_propose_versions_n2c(n2c::N2C_VERSIONS, &their_data);
        ingress_tx.send(Bytes::from(proposal)).await.unwrap();

        let result = handle.await.unwrap().unwrap();
        assert!(
            result.query,
            "server must flag a query-mode handshake as such"
        );

        let reply = egress_rx.recv().await.expect("server must reply");
        let mut dec = Decoder::new(&reply.2);
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(
            dec.u64().unwrap(),
            MSG_QUERY_REPLY,
            "N2C handshake server must answer a query-mode proposal with \
             MsgQueryReply (tag 3), not MsgAcceptVersion (tag 1)"
        );
        let map_len = dec.map().unwrap().unwrap();
        assert_eq!(
            map_len,
            n2c::N2C_VERSIONS.len() as u64,
            "MsgQueryReply must carry the full supported-version table"
        );
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..map_len {
            let wire_version = dec.u16().unwrap();
            seen.insert(n2c::decode_n2c_version(wire_version));
            // Skip the version_data that follows each key.
            let _ = N2CVersionData::decode(&mut dec, 23).unwrap();
        }
        for &v in n2c::N2C_VERSIONS {
            assert!(seen.contains(&v), "query reply missing version {v}");
        }
    }

    /// The answer of our server, `n2n` or `n2c`, of magic 42, to `proposal`.
    async fn answer_of_magic_42(n2n: bool, proposal: Vec<u8>) -> Vec<u8> {
        let (egress_tx, mut egress_rx) = tokio::sync::mpsc::channel(8);
        let (ingress_tx, ingress_rx) = tokio::sync::mpsc::channel(8);
        let mut channel = MuxChannel::new(
            PROTOCOL_HANDSHAKE,
            crate::mux::Direction::ResponderDir,
            egress_tx,
            ingress_rx,
            65536,
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        ingress_tx
            .send(bytes::Bytes::from(proposal))
            .await
            .expect("open");
        let result = if n2n {
            run_n2n_handshake_server(&mut channel, &N2NVersionData::new(42, false, false)).await
        } else {
            run_n2c_handshake_server(&mut channel, &N2CVersionData::new(42)).await
        };
        assert!(
            matches!(
                result,
                Err(HandshakeError::NetworkMagicMismatch {
                    ours: 42,
                    theirs: 43
                })
            ),
            "{result:?}"
        );
        egress_rx.recv().await.expect("an answer").2.to_vec()
    }

    /// The whole answer of cardano-node 12.0.1 (magic 42, no peer sharing) to the same proposal
    /// of magic 43, measured for the versions 14, 15 and 16.
    #[tokio::test]
    async fn a_peer_of_another_network_is_told_both_version_data() {
        let text = "version data mismatch: \
            NodeToNodeVersionData {networkMagic = NetworkMagic 42, \
            diffusionMode = InitiatorAndResponderDiffusionMode, \
            peerSharing = PeerSharingDisabled, query = False, perasSupport = PerasUnsupported} /= \
            NodeToNodeVersionData {networkMagic = NetworkMagic 43, \
            diffusionMode = InitiatorAndResponderDiffusionMode, \
            peerSharing = PeerSharingDisabled, query = False, perasSupport = PerasUnsupported}";
        for version in [14, 15, 16] {
            // `[0, {version: [43, false, 0, false]}]`
            let proposal = vec![
                0x82, 0x00, 0xa1, version, 0x84, 0x18, 0x2b, 0xf4, 0x00, 0xf4,
            ];
            let mut expected = vec![0x82, 0x02, 0x83, 0x02, version, 0x79, 0x01, 0x95];
            expected.extend_from_slice(text.as_bytes());
            assert_eq!(
                hex::encode(answer_of_magic_42(true, proposal).await),
                hex::encode(expected),
                "version {version}"
            );
        }
    }

    /// The text cardano-node 11.2.4 gives a local client of another network, measured.
    #[tokio::test]
    async fn a_client_of_another_network_is_told_both_version_data() {
        let proposal = encode_propose_versions_n2c(&[n2c::N2C_V23], &N2CVersionData::new(43));
        let expected = encode_refuse_with_reason(
            2,
            0x8017,
            "version data mismatch: \
             NodeToClientVersionData {networkMagic = NetworkMagic 42, query = False} /= \
             NodeToClientVersionData {networkMagic = NetworkMagic 43, query = False}",
        );
        assert_eq!(
            hex::encode(answer_of_magic_42(false, proposal).await),
            hex::encode(expected)
        );
    }

    /// The other values of the fields, as Haskell's derived `Show` writes them.
    #[test]
    fn version_data_is_shown_as_haskell_shows_it() {
        let mut n2n = N2NVersionData::new(1, true, true);
        n2n.query = true;
        assert_eq!(
            n2n.to_string(),
            "NodeToNodeVersionData {networkMagic = NetworkMagic 1, \
             diffusionMode = InitiatorOnlyDiffusionMode, peerSharing = PeerSharingEnabled, \
             query = True, perasSupport = PerasUnsupported}"
        );
        let mut n2c = N2CVersionData::new(1);
        n2c.query = true;
        assert_eq!(
            n2c.to_string(),
            "NodeToClientVersionData {networkMagic = NetworkMagic 1, query = True}"
        );
    }

    /// #1104: `run_n2n_handshake_server` computed the negotiated
    /// (`our_data.accept(their_data)`) version_data correctly but then
    /// discarded it and sent its own raw `our_data` in `MsgAcceptVersion`
    /// instead. Grounded in `Ouroboros.Network.Protocol.Handshake.Server`'s
    /// `handshakeServerPeer` (`acceptOrRefuse` -> `Accept agreedData` ->
    /// `Yield (MsgAcceptVersion vNumber (encodeData vNumber agreedData))`,
    /// IntersectMBO/ouroboros-network) — the wire reply carries the
    /// `Accept`-computed record, never a raw local or remote value.
    ///
    /// Drives the REAL server function through a `MuxChannel` (same idiom as
    /// `n2c_query_mode_server_replies_with_query_reply` above). The server
    /// declares `peer_sharing = true`; the client proposes
    /// `peer_sharing = false`. `peer_sharing` negotiates by AND
    /// (`N2NVersionData::accept`), so the correct accepted value is
    /// `false` — but the server's own raw `our_data.peer_sharing` is `true`.
    /// Before the fix this test fails (`our_data` sent unmodified, so the
    /// wire shows `true`); after the fix it passes.
    #[tokio::test]
    async fn n2n_accept_version_sends_negotiated_not_raw_local_data() {
        use bytes::Bytes;
        use std::sync::atomic::AtomicUsize;
        use std::sync::Arc;
        use tokio::sync::mpsc;

        let (egress_tx, mut egress_rx) = mpsc::channel(8);
        let (ingress_tx, ingress_rx) = mpsc::channel(8);
        let mut channel = MuxChannel::new(
            0,
            crate::mux::Direction::ResponderDir,
            egress_tx,
            ingress_rx,
            65536,
            Arc::new(AtomicUsize::new(0)),
        );

        // Server: peer_sharing enabled, full duplex.
        let our_data = N2NVersionData::new(2, false, true);
        let our_data_for_check = our_data.clone();
        let handle =
            tokio::spawn(async move { run_n2n_handshake_server(&mut channel, &our_data).await });

        // Client: peer_sharing DISABLED, and initiator-only (a second field
        // whose negotiated value also differs from the server's raw data —
        // min/OR semantics, so the accepted value must be `true` even though
        // the server's own `initiator_only` is `false`).
        let their_data = N2NVersionData {
            network_magic: 2,
            initiator_only: true,
            peer_sharing: false,
            query: false,
        };
        let proposal = encode_propose_versions_n2n(n2n::N2N_VERSIONS, &their_data);
        ingress_tx.send(Bytes::from(proposal)).await.unwrap();

        let result = handle.await.unwrap().unwrap();
        assert!(!result.query);
        assert!(!result.simultaneous_open);

        let reply = egress_rx.recv().await.expect("server must reply");
        let mut dec = Decoder::new(&reply.2);
        assert_eq!(dec.array().unwrap(), Some(3));
        assert_eq!(dec.u64().unwrap(), MSG_ACCEPT_VERSION);
        let _version = dec.u16().unwrap();
        let sent = N2NVersionData::decode(&mut dec, 15).unwrap();

        // The value actually reachable via the real N2NVersionData::accept()
        // rule — this is what the wire MUST carry.
        let expected = our_data_for_check.accept(&their_data).unwrap();
        assert_eq!(
            sent, expected,
            "MsgAcceptVersion must carry the NEGOTIATED version_data, not our_data"
        );
        assert!(
            !sent.peer_sharing,
            "peer_sharing negotiates by AND(true, false) = false, but the \
             server's own raw peer_sharing is true — sending true would tell \
             the peer peer sharing is enabled when it is not"
        );
        assert!(
            sent.initiator_only,
            "initiator_only negotiates by min/OR(false, true) = true, but \
             the server's own raw initiator_only is false"
        );
        assert_ne!(
            sent, our_data_for_check,
            "the negotiated value must differ from our_data in this scenario \
             — otherwise this test cannot distinguish the fix from the bug"
        );
    }

    /// #1104 (N2C half): `run_n2c_handshake_server` has the identical
    /// discard-the-accepted-value pattern that `run_n2n_handshake_server` had
    /// (see `n2n_accept_version_sends_negotiated_not_raw_local_data` above).
    /// Fixed identically: use `our_data.accept(their_data)`'s result, not
    /// `our_data`, in the `MsgAcceptVersion` reply.
    ///
    /// Unlike N2N this is NOT currently wire-observable: `N2CVersionData` has
    /// exactly two fields, `network_magic` (must already be EQUAL to reach
    /// `Some` at all — `accept` early-returns `None` on any mismatch) and
    /// `query` (OR semantics, gated by a diversion into the `MsgQueryReply`
    /// arm the instant `their_data.query` is true — the one case where OR
    /// could raise the accepted value above `our_data.query` never reaches
    /// this code path). So `accepted == our_data` is a mathematical
    /// invariant of every reachable call today, and this test cannot fail
    /// under the pre-fix code — it instead pins the invariant this fix
    /// relies on. `assert_eq!(sent, our_data)` documents why, and
    /// `assert_eq!(sent, expected)` is the assertion that stops being
    /// vacuous the moment `N2CVersionData` grows a field with real
    /// min/AND/OR semantics, mirroring `N2NVersionData`.
    #[tokio::test]
    async fn n2c_accept_version_sends_negotiated_value() {
        use bytes::Bytes;
        use std::sync::atomic::AtomicUsize;
        use std::sync::Arc;
        use tokio::sync::mpsc;

        let (egress_tx, mut egress_rx) = mpsc::channel(8);
        let (ingress_tx, ingress_rx) = mpsc::channel(8);
        let mut channel = MuxChannel::new(
            0,
            crate::mux::Direction::ResponderDir,
            egress_tx,
            ingress_rx,
            65536,
            Arc::new(AtomicUsize::new(0)),
        );

        let our_data = N2CVersionData::new(2);
        let our_data_for_check = our_data.clone();
        let handle =
            tokio::spawn(async move { run_n2c_handshake_server(&mut channel, &our_data).await });

        let their_data = N2CVersionData {
            network_magic: 2,
            query: false,
        };
        let proposal = encode_propose_versions_n2c(n2c::N2C_VERSIONS, &their_data);
        ingress_tx.send(Bytes::from(proposal)).await.unwrap();

        let result = handle.await.unwrap().unwrap();
        assert!(!result.query);

        let reply = egress_rx.recv().await.expect("server must reply");
        let mut dec = Decoder::new(&reply.2);
        assert_eq!(dec.array().unwrap(), Some(3));
        assert_eq!(dec.u64().unwrap(), MSG_ACCEPT_VERSION);
        let _wire_version = dec.u16().unwrap();
        let sent = N2CVersionData::decode(&mut dec, 23).unwrap();

        let expected = our_data_for_check.accept(&their_data).unwrap();
        assert_eq!(
            sent, expected,
            "MsgAcceptVersion must carry the NEGOTIATED version_data"
        );
        assert_eq!(
            sent, our_data_for_check,
            "reachable N2C fields make accepted == our_data today (see doc comment)"
        );
    }

    #[test]
    fn simultaneous_open_negotiates_version() {
        // When we receive MsgProposeVersions (simultaneous open), the decoder should
        // negotiate the highest common version instead of returning version 0.
        let our_data = N2NVersionData::new(2, false, true);
        let their_data = N2NVersionData::new(2, false, true);
        let proposal = encode_propose_versions_n2n(n2n::N2N_VERSIONS, &their_data);
        let result = decode_handshake_response(&proposal, &our_data).unwrap();
        assert!(result.simultaneous_open);
        // Should negotiate the highest common version (first in N2N_VERSIONS preference order)
        assert_eq!(result.version, n2n::N2N_VERSIONS[0]);
        assert_ne!(result.version, 0, "version must not be the old sentinel 0");
    }

    #[test]
    fn simultaneous_open_version_mismatch() {
        // No common versions between the two sides — should return VersionMismatch.
        let our_data = N2NVersionData::new(2, false, true);
        // Build a proposal with a version we don't support (e.g., version 99)
        let fake_data = N2NVersionData::new(2, false, true);
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(2).expect("infallible");
        enc.u64(MSG_PROPOSE_VERSIONS).expect("infallible");
        enc.map(1).expect("infallible");
        enc.u16(99).expect("infallible");
        fake_data.encode(&mut enc);

        let result = decode_handshake_response(&buf, &our_data);
        assert!(
            matches!(result, Err(HandshakeError::VersionMismatch { .. })),
            "expected VersionMismatch, got: {result:?}"
        );
    }

    /// The answers of cardano-node 12.0.1 (magic 42, no peer sharing), measured: version 16 has
    /// LeiosNotify and LeiosFetch, and is the highest. 17 has Peras, which neither offers.
    #[tokio::test]
    async fn version_16_is_the_highest_one_agreed_on() {
        let answer = |versions: &'static [u16]| async move {
            let (mut channel, mut egress, peer) = make_test_mux_channel(PROTOCOL_HANDSHAKE);
            let data = N2NVersionData::new(42, false, false);
            let proposal = encode_propose_versions_n2n(versions, &data);
            peer.send(proposal.into()).await.unwrap();
            let result = run_n2n_handshake_server(&mut channel, &data).await;
            (result, egress.recv().await.expect("an answer").2)
        };
        let (agreed, reply) = answer(&[n2n::N2N_V16, n2n::N2N_V15, n2n::N2N_V14]).await;
        assert_eq!(agreed.unwrap().version, n2n::N2N_V16);
        assert_eq!(hex::encode(&reply), "83011084182af400f4");
        let (refused, reply) = answer(&[17]).await;
        assert!(refused.is_err(), "{refused:?}");
        // `[2, [0, [14, 15, 16]]]`: VersionMismatch with what we have.
        assert_eq!(hex::encode(&reply), "82028200830e0f10");
    }

    #[test]
    fn simultaneous_open_magic_mismatch() {
        // Same version numbers but different network magic — should fail.
        let our_data = N2NVersionData::new(2, false, true);
        let their_data = N2NVersionData::new(764824073, false, true); // mainnet magic
        let proposal = encode_propose_versions_n2n(n2n::N2N_VERSIONS, &their_data);
        let result = decode_handshake_response(&proposal, &our_data);
        assert!(
            matches!(result, Err(HandshakeError::NetworkMagicMismatch { .. })),
            "expected NetworkMagicMismatch, got: {result:?}"
        );
    }

    // ── What cardano-node answers ────────────────────────────────────────────

    /// Proposals and the answers of cardano-node to them, recorded on a network with magic 42:
    /// 12.0.1. The texts are from `nodeToNodeCodecCBORTerm` (ouroboros-network f4bf3dd066
    /// `NodeToNode/Version.hs` L203, L213, L225) and `nodeToClientCodecCBORTerm`
    /// (`NodeToClient/Version.hs` L148, L152); `acceptOrRefuse` puts them into the refusal
    /// (`Protocol/Handshake/Client.hs` L210).
    #[tokio::test]
    async fn the_answers_are_those_of_cardano_node_byte_for_byte() {
        const N2N: &[(&str, &str, &str)] = &[
            (
                "query",
                "8200a10f84182af500f5",
                "8203a30e84182af400f40f84182af400f41084182af400f4",
            ),
            (
                "peerSharing 2 in version 16",
                "8200a11084182af502f4",
                "8202830110781e7065657253686172696e67206973206f7574206f6620626f756e643a2032",
            ),
            (
                "peerSharing 2",
                "8200a10f84182af502f4",
                "820283010f781e7065657253686172696e67206973206f7574206f6620626f756e643a2032",
            ),
            (
                "magic above 32 bits",
                "8200a10f841b0000000100000000f500f4",
                "820283010f78256e6574776f726b4d61676963206f7574206f6620626f756e643a203432393439\
                 3637323936",
            ),
            (
                "data without fields",
                "8200a10f81182a",
                "820283010f7848756e657870656374656420656e636f64696e67207768656e206465636f64696e\
                 67204e6f6465546f4e6f646556657273696f6e446174613a20544c697374205b54496e74203432\
                 5d",
            ),
        ];
        const N2C: &[(&str, &str, &str)] = &[
            (
                "query",
                "8200a119801782182af5",
                "8203a219801782182af419801882182af4",
            ),
            (
                "data without query",
                "8200a119801781182a",
                "820283011980177821756e6b6e6f776e20656e636f64696e673a20544c697374205b54496e7420\
                 34325d",
            ),
            (
                "magic above 32 bits",
                "8200a1198017821b0000000100000000f4",
                "8202830119801778256e6574776f726b4d61676963206f7574206f6620626f756e643a20343239\
                 34393637323936",
            ),
        ];
        for (n2n, cases) in [(true, N2N), (false, N2C)] {
            for (what, sent, answer) in cases {
                let (mut channel, mut egress, peer) = make_test_mux_channel(PROTOCOL_HANDSHAKE);
                peer.send(hex::decode(sent).unwrap().into()).await.unwrap();
                let result = if n2n {
                    let ours = N2NVersionData::new(42, false, false);
                    run_n2n_handshake_server(&mut channel, &ours).await
                } else {
                    run_n2c_handshake_server(&mut channel, &N2CVersionData::new(42)).await
                };
                assert_eq!(result.is_ok(), *what == "query", "{what}: {result:?}");
                let reply = egress.recv().await.expect("an answer").2;
                assert_eq!(hex::encode(&reply), *answer, "{what}");
            }
        }
    }

    /// The longest proposal there can be, with one term as its data.
    fn longest_proposal(term: impl Fn(usize) -> Vec<u8>) -> Vec<u8> {
        let head = [0x82, 0x00, 0xa1, 0x0e];
        let msg = [&head[..], &term(MAX_HANDSHAKE_MESSAGE - head.len())].concat();
        assert_eq!(msg.len(), MAX_HANDSHAKE_MESSAGE);
        msg
    }

    /// The deepest and the largest terms that a peer can get to the decoder: refused in full,
    /// within the bound that `term` states.
    #[tokio::test]
    async fn the_deepest_and_the_largest_terms_are_refused_in_full() {
        const BYTES: usize = MAX_HANDSHAKE_MESSAGE - 4;
        const DEPTH: usize = BYTES - 1;
        let deep = longest_proposal(|_| [&[0xd7; DEPTH][..], &[0xf6]].concat());
        let deep_text = format!(
            "{}TTagged 23 TNull{}",
            "TTagged 23 (".repeat(DEPTH - 1),
            ")".repeat(DEPTH - 1)
        );
        let wide = longest_proposal(|n| {
            let [high, low] = (n as u16 - 3).to_be_bytes();
            [vec![0x99, high, low], vec![0x37; n - 3]].concat()
        });
        let wide_text = format!("TList [{}]", vec!["TInt (-24)"; BYTES - 3].join(","));
        let bignum = longest_proposal(|n| {
            let [high, low] = (n as u16 - 4).to_be_bytes();
            [vec![0xc2, 0x59, high, low], vec![0xff; n - 4]].concat()
        });
        let value = (num_bigint::BigInt::from(1) << (8 * (BYTES - 4))) - 1;
        let bignum_text = format!("TInteger {value}");
        for (msg, shown) in [(deep, deep_text), (wide, wide_text), (bignum, bignum_text)] {
            assert!(shown.len() <= BYTES * term::MAX_SHOWN_PER_BYTE);
            let (mut channel, mut egress, peer) = make_test_mux_channel(PROTOCOL_HANDSHAKE);
            peer.send(msg.into()).await.unwrap();
            let ours = N2NVersionData::new(42, false, false);
            let error = run_n2n_handshake_server(&mut channel, &ours)
                .await
                .unwrap_err();
            let text = format!("unexpected encoding when decoding NodeToNodeVersionData: {shown}");
            let reply = egress.recv().await.expect("a refusal").2;
            assert!(reply == encode_refuse_with_reason(1, 14, &text));
            // The log gets the beginning of it only.
            assert!(error.to_string().len() < 300, "{error}");
        }
    }

    /// A term without an end gets no answer. The mux channel waits for the rest, and the
    /// handshake runs into its time limit.
    #[tokio::test(start_paused = true)]
    async fn a_term_without_an_end_gets_no_answer() {
        let endless = |head| longest_proposal(|n| vec![head; n]);
        for msg in [endless(0xd7), endless(0x81), endless(0x9f)] {
            let (mut channel, mut egress, peer) = make_test_mux_channel(PROTOCOL_HANDSHAKE);
            peer.send(msg.into()).await.unwrap();
            let ours = N2NVersionData::new(42, false, false);
            let result = run_n2n_handshake_server(&mut channel, &ours).await;
            assert!(matches!(result, Err(HandshakeError::Timeout)), "{result:?}");
            assert!(egress.try_recv().is_err());
        }
    }

    /// What `decodeTerm` does not read gets no answer, also in a version that is not ours.
    /// The connection ends at once, as with cardano-node (`DecodeFail`).
    #[tokio::test(start_paused = true)]
    async fn data_that_is_no_term_gets_no_answer() {
        for version in [0x0e, 0x03] {
            // A text that is not UTF-8.
            let msg = [0x82, 0x00, 0xa1, version, 0x61, 0xff];
            let (mut channel, mut egress, peer) = make_test_mux_channel(PROTOCOL_HANDSHAKE);
            peer.send(msg.to_vec().into()).await.unwrap();
            let ours = N2NVersionData::new(42, false, false);
            let start = tokio::time::Instant::now();
            let result = run_n2n_handshake_server(&mut channel, &ours).await;
            assert!(result.is_err(), "version {version}: {result:?}");
            assert_eq!(start.elapsed().as_secs(), 0, "version {version}");
            assert!(egress.try_recv().is_err(), "version {version}");
        }
    }

    // ── What bounds a handshake message ──────────────────────────────────────

    /// `MsgProposeVersions` of exactly `bytes` bytes: version 14 with `data`, and
    /// an unknown one whose data fills the rest.
    fn n2n_proposal_of(bytes: usize) -> Vec<u8> {
        let mut msg = vec![0x82, 0x00, 0xa2, 0x0e, 0x84, 0x02, 0xf4, 0x00, 0xf4];
        msg.extend([0x18, 0x63, 0x59]);
        let rest = bytes - msg.len() - 2;
        msg.extend((rest as u16).to_be_bytes());
        msg.resize(bytes, 0);
        msg
    }

    /// Our answer to `chunks`, after which the peer waits, and how long it took.
    async fn answer_to(chunks: &[&[u8]]) -> (Result<HandshakeResult, HandshakeError>, u64) {
        let (mut channel, _sent, peer) = make_test_mux_channel(PROTOCOL_HANDSHAKE);
        for chunk in chunks {
            peer.send(bytes::Bytes::copy_from_slice(chunk))
                .await
                .unwrap();
        }
        let start = tokio::time::Instant::now();
        let ours = N2NVersionData::new(2, false, false);
        let result = run_n2n_handshake_server(&mut channel, &ours).await;
        (result, start.elapsed().as_secs())
    }

    /// `byteLimitsHandshake` (ouroboros-network 2.1.1.0
    /// `Protocol/Handshake/Codec.hs`): 4 * 1440 bytes, in one piece or several.
    #[tokio::test(start_paused = true)]
    async fn a_handshake_message_has_5760_bytes_at_most() {
        let longest = n2n_proposal_of(5760);
        for chunks in [vec![&longest[..]], longest.chunks(1000).collect()] {
            let (result, _) = answer_to(&chunks).await;
            assert_eq!(result.unwrap().version, 14);
        }
        let too_long = n2n_proposal_of(5761);
        for chunks in [vec![&too_long[..]], too_long.chunks(1000).collect()] {
            let (result, _) = answer_to(&chunks).await;
            assert!(result.is_err(), "{result:?}");
        }
    }

    /// What comes with the message and after it does not count
    /// (`runDecoderWithLimit`).
    #[tokio::test(start_paused = true)]
    async fn bytes_after_the_message_do_not_count() {
        let mut bytes = n2n_proposal_of(5760);
        bytes.extend([0; 1000]);
        let (result, _) = answer_to(&[&bytes]).await;
        assert_eq!(result.unwrap().version, 14);
    }

    /// A message past the limit is refused when that is known, not when it is
    /// complete or the time is up.
    #[tokio::test(start_paused = true)]
    async fn an_unfinished_message_past_the_limit_ends_the_handshake_at_once() {
        let unfinished = &n2n_proposal_of(8000)[..5761];
        let (result, secs) = answer_to(&[unfinished]).await;
        assert!(result.is_err() && secs == 0, "{result:?} after {secs} s");
        let (result, secs) = answer_to(&[&unfinished[..5760]]).await;
        assert!(result.is_err() && secs == 10, "{result:?} after {secs} s");
    }

    /// `MsgProposeVersions` with our version 14 and before it a version 1 with `data`.
    fn proposal_with(data: &[u8]) -> Vec<u8> {
        let ours = encode_propose_versions_n2n(&[14], &N2NVersionData::new(2, false, false));
        assert_eq!(ours[..3], [0x82, 0x00, 0xa1]);
        [&[0x82, 0x00, 0xa2, 0x01][..], data, &ours[3..]].concat()
    }

    /// `decodeVersions` leaves out a version it does not know, whatever its data is.
    #[tokio::test(start_paused = true)]
    async fn the_data_of_an_unknown_version_may_be_any_cbor() {
        let deep = |byte: u8| [vec![byte; 5000], vec![0x00]].concat();
        for data in [
            vec![0x5f, 0x41, 0x00, 0x41, 0x01, 0xff],
            vec![0x7f, 0x61, 0x61, 0xff],
            vec![0x3b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
            vec![0xf9, 0x3c, 0x00],
            deep(0x81),
            deep(0xc1),
        ] {
            let proposal = proposal_with(&data);
            for chunks in [vec![&proposal[..]], proposal.chunks(3).take(8).collect()] {
                // The test channel holds eight chunks: the last one has the rest.
                let sent: usize = chunks.iter().map(|chunk| chunk.len()).sum();
                let mut chunks = chunks;
                if sent < proposal.len() {
                    chunks.pop();
                    chunks.push(&proposal[21..]);
                }
                let (result, secs) = answer_to(&chunks).await;
                assert_eq!(result.unwrap().version, 14, "{:02x?}", &data[..3]);
                assert_eq!(secs, 0);
            }
        }
    }

    /// A proposal that is no CBOR ends the handshake with the byte that makes it so.
    #[tokio::test(start_paused = true)]
    async fn a_malformed_proposal_ends_the_handshake_at_once() {
        let proposal = proposal_with(&[0x1c]);
        let (result, secs) = answer_to(&[&proposal[..5]]).await;
        assert!(result.is_err() && secs == 0, "{result:?} after {secs} s");
        let (result, secs) = answer_to(&[&proposal[..4]]).await;
        assert!(result.is_err() && secs == 10, "{result:?} after {secs} s");
    }

    /// 5760 levels, more than fit into a message with the rest of it, on a small stack: the walk
    /// to the end of the message uses none for a level, and the decoders of the versions let
    /// it grow on the heap.
    #[test]
    fn the_deepest_handshake_message_needs_no_large_stack() {
        let check = || {
            for byte in [0x81, 0x9f, 0xc1] {
                let mut data = vec![byte; MAX_HANDSHAKE_DEPTH];
                data.push(0x00);
                if byte == 0x9f {
                    data.extend(vec![0xff; MAX_HANDSHAKE_DEPTH]);
                }
                let mut walk = crate::codec::CborBoundary::with_max_depth(MAX_HANDSHAKE_DEPTH);
                assert_eq!(walk.find_end(&data), Some(data.len()), "{byte:02x}");
                let proposal = proposal_with(&data);
                assert!(decode_propose_versions_n2n(&proposal).is_ok(), "{byte:02x}");
                // The same as data of a version we know, which the refusal quotes.
                let known = [&[0x82, 0x00, 0xa1, 0x0e][..], &data].concat();
                let refused = decode_propose_versions_n2n(&known).unwrap();
                assert!(refused[&14].is_err(), "{byte:02x}");
                assert!(decode_propose_versions_n2c(&proposal).is_ok(), "{byte:02x}");
                let mut reply = proposal;
                reply[1] = MSG_QUERY_REPLY as u8;
                assert!(decode_query_reply_n2n(&reply).is_ok(), "{byte:02x}");
            }
        };
        let thread = std::thread::Builder::new().stack_size(128 * 1024);
        thread.spawn(check).unwrap().join().unwrap();
    }

    /// The length a version map claims costs nothing (security audit 2026-05-19,
    /// A-003).
    #[test]
    fn a_huge_version_map_ends_with_the_message() {
        let msg = [&[0x82, 0x00, 0xbb][..], &[0xff; 8]].concat();
        assert!(decode_propose_versions_n2n(&msg).is_err());
        assert!(decode_propose_versions_n2c(&msg).is_err());
        let reply = [&[0x82, 0x03, 0xbb][..], &[0xff; 8]].concat();
        assert!(decode_query_reply_n2n(&reply).is_err());
        assert!(decode_query_reply_n2c(&reply).is_err());
        // So does the length of the list in a `VersionMismatch` (#554).
        let refusal = [&[0x82, 0x02, 0x82, 0x00, 0x9b][..], &[0xff; 8], &[0x0e]].concat();
        let result = decode_query_reply_n2n(&refusal);
        assert!(
            matches!(&result, Err(HandshakeError::Refused { reason, .. }) if reason.contains("[14]")),
            "{result:?}"
        );
    }

    // ── What a client takes for an answer ────────────────────────────────────

    /// The answers of `codecHandshake` in `StConfirm`
    /// (`Protocol/Handshake/Codec.hs`): anything else ends the handshake.
    #[test]
    fn a_client_takes_only_the_answers_of_the_codec() {
        let n2n =
            |msg: &[u8]| decode_handshake_response(msg, &N2NVersionData::new(2, false, false));
        let n2c = |msg: &[u8]| decode_handshake_response_n2c(msg, &N2CVersionData::new(2));
        let data = [0x84, 0x02, 0xf4, 0x00, 0xf4];

        let accept = |head: &[u8]| n2n(&[head, &data].concat());
        assert_eq!(accept(&[0x83, 0x01, 0x0e]).unwrap().version, 14);
        for (head, what) in [
            (&[0x82, 0x01, 0x0e][..], "a list of two"),
            (&[0x84, 0x01, 0x0e], "a list of four"),
            (&[0x83, 0x01, 0x0d], "version 13"),
            (&[0x83, 0x01, 0x11], "version 17"),
        ] {
            assert!(accept(head).is_err(), "{what}");
        }
        let asked = N2NVersionData {
            query: true,
            ..N2NVersionData::new(2, false, false)
        };
        let query_reply = |entries: &[u8]| {
            let reply = [&[0x82, 0x03, 0xa2][..], entries].concat();
            decode_handshake_response(&reply, &asked)
        };
        let (low, high) = ([&[0x0e], &data[..]].concat(), [&[0x0f], &data[..]].concat());
        assert_eq!(
            query_reply(&[&low[..], &high].concat()).unwrap().version,
            15
        );
        assert!(
            query_reply(&[&high[..], &low].concat()).is_err(),
            "unordered"
        );

        assert_eq!(
            n2c(&[0x83, 0x01, 0x19, 0x80, 0x17, 0x82, 0x02, 0xf4])
                .unwrap()
                .version,
            23
        );
        for (msg, what) in [
            (
                &[0x83, 0x01, 0x17, 0x82, 0x02, 0xf4][..],
                "23 without bit 15",
            ),
            (
                &[0x83, 0x01, 0x19, 0x80, 0x16, 0x82, 0x02, 0xf4],
                "version 22",
            ),
            (
                &[0x82, 0x01, 0x19, 0x80, 0x17, 0x82, 0x02, 0xf4],
                "a list of two",
            ),
        ] {
            assert!(n2c(msg).is_err(), "{what}");
        }
        let undecodable = n2c(&[0x83, 0x01, 0x19, 0x80, 0x17, 0x81, 0x02]);
        assert!(
            matches!(
                undecodable,
                Err(HandshakeError::UndecodableVersionData { version: 23, .. })
            ),
            "{undecodable:?}"
        );
    }

    // ── #1091: `ping -Q`/`--query-versions` full-table decode ────────────

    /// The common case: a real `MsgQueryReply` carrying every version the
    /// peer supports, each with its OWN `N2NVersionData` — this is what a
    /// real `cardano-node` sends (see `dugite-cli`'s `ping.rs` module doc
    /// for the live capture this is grounded in).
    #[test]
    fn decode_query_reply_n2n_full_table() {
        let mut data_by_version = BTreeMap::new();
        data_by_version.insert(n2n::N2N_V14, N2NVersionData::new(2, false, true));
        data_by_version.insert(n2n::N2N_V15, N2NVersionData::new(2, true, false));
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u64(MSG_QUERY_REPLY).unwrap();
        enc.map(data_by_version.len() as u64).unwrap();
        for (v, d) in &data_by_version {
            enc.u16(*v).unwrap();
            d.encode(&mut enc);
        }

        let versions = decode_query_reply_n2n(&buf).unwrap();
        assert_eq!(versions.len(), 2);
        let expected = data_by_version.into_iter().map(|(v, data)| (v, Ok(data)));
        assert_eq!(versions, expected.collect::<Vec<_>>());
    }

    /// A server that does NOT implement query mode (dugite-node's own N2C
    /// handshake responder, at time of writing — see `ping.rs`'s module
    /// doc) replies with a plain `MsgAcceptVersion` instead of
    /// `MsgQueryReply`. Real `cardano-cli ping -Q` tolerates this and
    /// reports the one accepted version; `decode_query_reply_n2n` must do
    /// the same rather than erroring on an "unexpected tag".
    #[test]
    fn decode_query_reply_n2n_falls_back_to_plain_accept() {
        let data = N2NVersionData::new(2, true, false);
        let accept = encode_accept_version_n2n(n2n::N2N_V15, &data);
        let versions = decode_query_reply_n2n(&accept).unwrap();
        assert_eq!(versions, vec![(n2n::N2N_V15, Ok(data))]);
    }

    #[test]
    fn decode_query_reply_n2n_propagates_refuse() {
        let msg = encode_refuse_with_reason(2, n2n::N2N_V15, "nope");
        let result = decode_query_reply_n2n(&msg);
        assert!(matches!(result, Err(HandshakeError::Refused { .. })));
    }

    #[test]
    fn decode_query_reply_n2n_rejects_unexpected_tag() {
        let msg =
            encode_propose_versions_n2n(n2n::N2N_VERSIONS, &N2NVersionData::new(2, true, false));
        // A bare MsgProposeVersions (tag 0) is neither a reply nor an accept.
        let result = decode_query_reply_n2n(&msg);
        assert!(result.is_err());
    }

    /// As `decode_query_reply_n2n_full_table`, for N2C — including the
    /// bit-15 wire encoding round-trip.
    #[test]
    fn decode_query_reply_n2c_full_table() {
        // As cardano-node before 11.2 answers: also with versions we do not know.
        let mut data_by_version = BTreeMap::new();
        data_by_version.insert(22, N2CVersionData::new(2));
        data_by_version.insert(n2c::N2C_V23, N2CVersionData::new(2));
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u64(MSG_QUERY_REPLY).unwrap();
        enc.map(data_by_version.len() as u64).unwrap();
        for (v, d) in &data_by_version {
            enc.u16(n2c::encode_n2c_version(*v)).unwrap();
            d.encode(&mut enc);
        }

        let versions = decode_query_reply_n2c(&buf).unwrap();
        assert_eq!(versions, vec![(n2c::N2C_V23, Ok(N2CVersionData::new(2)))]);
    }

    /// Live-verified fallback (see `ping.rs`'s module doc): dugite-node's
    /// N2C handshake server does not implement query mode at all and
    /// always replies with a plain `MsgAcceptVersion`.
    #[test]
    fn decode_query_reply_n2c_falls_back_to_plain_accept() {
        let data = N2CVersionData::new(2);
        let accept = encode_accept_version_n2c(n2c::N2C_V23, &data);
        let versions = decode_query_reply_n2c(&accept).unwrap();
        assert_eq!(versions, vec![(n2c::N2C_V23, Ok(data))]);
    }

    #[tokio::test]
    async fn query_n2n_versions_over_a_real_channel() {
        let (mut client_ch, mut server_rx, server_tx) = make_test_mux_channel(PROTOCOL_HANDSHAKE);

        let data = N2NVersionData::new(9, true, false);
        let accept = encode_accept_version_n2n(n2n::N2N_V15, &data);
        let server = tokio::spawn(async move {
            let _proposal = server_rx.recv().await.unwrap();
            server_tx.send(bytes::Bytes::from(accept)).await.unwrap();
        });

        let versions = query_n2n_versions(&mut client_ch, 9).await.unwrap();
        assert_eq!(versions, vec![(n2n::N2N_V15, Ok(data))]);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn query_n2c_versions_over_a_real_channel() {
        let (mut client_ch, mut server_rx, server_tx) = make_test_mux_channel(PROTOCOL_HANDSHAKE);

        let mut table = BTreeMap::new();
        table.insert(n2c::N2C_V23, N2CVersionData::new(9));
        let mut reply = Vec::new();
        let mut enc = Encoder::new(&mut reply);
        enc.array(2).unwrap();
        enc.u64(MSG_QUERY_REPLY).unwrap();
        enc.map(table.len() as u64).unwrap();
        for (v, d) in &table {
            enc.u16(n2c::encode_n2c_version(*v)).unwrap();
            d.encode(&mut enc);
        }
        let server = tokio::spawn(async move {
            let _proposal = server_rx.recv().await.unwrap();
            server_tx.send(bytes::Bytes::from(reply)).await.unwrap();
        });

        let versions = query_n2c_versions(&mut client_ch, 9).await.unwrap();
        let expected = table.into_iter().map(|(v, data)| (v, Ok(data)));
        assert_eq!(versions, expected.collect::<Vec<_>>());
        server.await.unwrap();
    }

    /// Minimal `MuxChannel` test harness, mirroring the one in
    /// `protocol/keepalive/client.rs`'s own tests: an mpsc pair standing in
    /// for the mux's egress/ingress routing.
    fn make_test_mux_channel(
        protocol_id: u16,
    ) -> (
        MuxChannel,
        tokio::sync::mpsc::Receiver<(u16, crate::mux::Direction, bytes::Bytes)>,
        tokio::sync::mpsc::Sender<bytes::Bytes>,
    ) {
        let (egress_tx, egress_rx) = tokio::sync::mpsc::channel(8);
        let (ingress_tx, ingress_rx) = tokio::sync::mpsc::channel(8);
        let channel = MuxChannel::new(
            protocol_id,
            crate::mux::Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            4 * 1024 * 1024,
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        (channel, egress_rx, ingress_tx)
    }
}
