//! Single multiplexed connection to one Cardano peer.
//!
//! # Haskell Architecture Reference
//!
//! In the Haskell cardano-node, `ConnectionHandler` (ouroboros-network-framework) creates
//! exactly **one TCP connection per peer**. All Ouroboros mini-protocols share that single
//! multiplexed connection via `TemperatureBundle` in `Cardano.Network.NodeToNode`:
//!
//! - **ChainSync** (protocol 2) — block header synchronization
//! - **BlockFetch** (protocol 3) — full block download
//! - **TxSubmission2** (protocol 4) — transaction relay
//! - **KeepAlive** (protocol 8) — liveness probing
//! - **PeerSharing** (protocol 10) — peer address exchange
//!
//! Protocol tasks are started and stopped based on peer temperature transitions
//! (Cold -> Warm -> Hot) WITHOUT creating new TCP connections. The mux stays alive
//! across temperature changes; only the protocol tasks on top of it change.
//!
//! ## Temperature Lifecycle
//!
//! - **Cold -> Warm**: TCP connect + handshake, then start KeepAlive
//! - **Warm -> Hot**: Start ChainSync + BlockFetch + TxSubmission2 (channels already exist)
//! - **Hot -> Warm**: Stop hot protocol tasks, keep mux + KeepAlive alive
//! - **Warm -> Cold**: Stop KeepAlive, close mux + TCP connection
//!
//! This module provides `PeerConnection` — the struct that owns the single mux and
//! manages protocol channel lifecycle. The actual protocol logic (what ChainSync does
//! with blocks, etc.) is NOT in this file; external task functions receive the channels.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::accept_limit::{Counts, InboundConnections, InboundSlot};
use dugite_network::handshake::n2n::{N2NVersionData, N2N_V16, N2N_VERSIONS};
use dugite_network::handshake::{run_n2n_handshake_client, run_n2n_handshake_server};
use dugite_network::log_for_peer;
use dugite_network::mux::channel::MuxChannel;
use dugite_network::mux::segment::Direction;
use dugite_network::mux::{Mux, MuxEnd, MuxHandle};
use dugite_network::protocol::{
    leios_fetch, leios_notify, PROTOCOL_HANDSHAKE, PROTOCOL_N2N_BLOCKFETCH, PROTOCOL_N2N_CHAINSYNC,
    PROTOCOL_N2N_KEEPALIVE, PROTOCOL_N2N_LEIOSFETCH, PROTOCOL_N2N_LEIOSNOTIFY,
    PROTOCOL_N2N_PEERSHARING, PROTOCOL_N2N_TXSUBMISSION, SMALL_BYTE_LIMIT,
};
use dugite_network::{BearerError, MuxError, TcpBearer, TxWindow};

/// Ingress queue byte limit of the handshake.
///
/// Haskell runs the handshake on the bearer itself, before there is a mux, so it has no such
/// queue there. The message is limited where it is read (`MAX_HANDSHAKE_MESSAGE`).
const HANDSHAKE_INGRESS_LIMIT: usize = 4 * 1024 * 1024;

/// What the peer may have sent on BlockFetch that our client has not read yet: ten Byron blocks
/// of 2 MiB, which is more than the 100 blocks of 90_112 bytes, each in a batch of its own, and
/// ten percent (`blockFetchProtocolLimits`, `Cardano/Network/NodeToNode.hs`, the same in
/// cardano-node 11.2.4 and 12.0.1). 23_083_962 bytes.
///
/// `connection_lifecycle.rs` keeps what it asks for below it, at compile time.
pub(crate) const BLOCKFETCH_INGRESS_LIMIT: usize = {
    let ten_of_byron = 10 * block_in_batch(2_097_154);
    let the_pipeline = 100 * block_in_batch(90_112);
    with_margin(if ten_of_byron > the_pipeline {
        ten_of_byron
    } else {
        the_pipeline
    })
};

/// `blockInBatch`: `MsgStartBatch`, `MsgBlock` and `MsgBatchDone`, sent separately.
const fn block_in_batch(block: usize) -> usize {
    2 * framed_size(2) + framed_size(block)
}

/// How many `MsgRequestNext` a ChainSync client may have in flight: `DUGITE_PIPELINE_DEPTH`, or
/// 300. The ingress limit of the replies follows it.
pub(crate) fn chainsync_pipeline_depth() -> usize {
    std::env::var("DUGITE_PIPELINE_DEPTH")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300)
}

/// `framedSize`: a message with the header of each SDU it takes, 12_288 bytes of payload at
/// most in one.
pub(crate) const fn framed_size(payload: usize) -> usize {
    payload + payload.div_ceil(12_288) * dugite_network::mux::segment::HEADER_SIZE
}

/// `ingressLimitWithMargin`: ten percent more.
const fn with_margin(bytes: usize) -> usize {
    bytes + bytes / 10
}

/// How many bytes the peer may have sent on a mini-protocol that we have not read yet, with the
/// headers of their SDUs. More ends the connection (`IngressQueueOverrun`, as Haskell's
/// `IngressQueueOverRun`).
///
/// The limits of cardano-diffusion 1.4.1.0 (`Cardano/Network/NodeToNode.hs`,
/// `chainSyncProtocolLimits` and the ones after it), each for one direction: `InitiatorDir` is
/// our client, which gets the replies, `ResponderDir` our server, which gets the requests.
///
/// A-006 (security audit 2026-05-19): a peer that sends and is not read costs us this much, on
/// each protocol of each connection.
fn n2n_ingress_limit(protocol: u16, direction: Direction) -> usize {
    match (protocol, direction) {
        // A reply of up to 1400 bytes for each request in flight.
        (PROTOCOL_N2N_CHAINSYNC, Direction::InitiatorDir) => {
            chainsync_replies_limit(chainsync_pipeline_depth())
        }
        (PROTOCOL_N2N_CHAINSYNC, Direction::ResponderDir) => {
            with_margin(framed_size(SMALL_BYTE_LIMIT))
        }
        (PROTOCOL_N2N_BLOCKFETCH, Direction::InitiatorDir) => BLOCKFETCH_INGRESS_LIMIT,
        // `MsgRequestRange`s of 90 bytes: `smallByteLimit` of them, and at least 100.
        (PROTOCOL_N2N_BLOCKFETCH, Direction::ResponderDir) => {
            with_margin(SMALL_BYTE_LIMIT.div_ceil(90).max(100) * framed_size(90))
        }
        // For each id a request that announces it, acknowledges it and asks for its tx, 58
        // bytes in three messages: `smallByteLimit` of them, and at least the 10 of the window.
        (PROTOCOL_N2N_TXSUBMISSION, Direction::InitiatorDir) => with_margin(
            SMALL_BYTE_LIMIT.div_ceil(58).max(10) * (framed_size(48) + 2 * framed_size(5)),
        ),
        // For each of the 10 unacknowledged ids its reply and its tx (`max_TX_SIZE`).
        (PROTOCOL_N2N_TXSUBMISSION, Direction::ResponderDir) => {
            with_margin(10 * (framed_size(48) + framed_size(65_540)))
        }
        (PROTOCOL_N2N_KEEPALIVE, _) => with_margin(framed_size(1280)),
        // Four segments of 1440 bytes, which is all a reply may be; one for a request.
        (PROTOCOL_N2N_PEERSHARING, Direction::InitiatorDir) => 4 * 1440,
        (PROTOCOL_N2N_PEERSHARING, Direction::ResponderDir) => with_margin(1440),
        // Haskell gives both directions this much.
        (PROTOCOL_N2N_LEIOSNOTIFY, _) => with_margin(
            leios_notify::MAX_OPEN_REQUESTS * framed_size(leios_notify::BUSY_BYTE_LIMIT),
        ),
        // All that the fetch logic lets a peer owe, and the reply that it began with. Haskell's
        // 60 MB are for a budget that we do not give.
        (PROTOCOL_N2N_LEIOSFETCH, Direction::InitiatorDir) => with_margin(framed_size(
            leios_fetch::PEER_BYTES as usize + leios_fetch::BLOCK_BYTE_LIMIT,
        )),
        (PROTOCOL_N2N_LEIOSFETCH, Direction::ResponderDir) => with_margin(1_000_000),
        _ => HANDSHAKE_INGRESS_LIMIT,
    }
}

/// The ChainSync client's limit for a pipeline of `depth` requests. Haskell's depth is 300; a
/// smaller one here does not lower the limit.
fn chainsync_replies_limit(depth: usize) -> usize {
    let bytes = depth.max(300).saturating_mul(framed_size(1400));
    bytes.saturating_add(bytes / 10)
}

/// The channels of LeiosNotify and LeiosFetch on one connection.
#[derive(Default)]
pub(crate) struct LeiosChannels {
    pub notify_client: Option<MuxChannel>,
    pub fetch_client: Option<MuxChannel>,
    notify_server: Option<MuxChannel>,
    fetch_server: Option<MuxChannel>,
}

impl LeiosChannels {
    /// Before the handshake, if we offer a version that has the two protocols.
    fn subscribe(mux: &mut Mux<TcpBearer>, with_clients: bool) -> Self {
        if !N2N_VERSIONS.contains(&N2N_V16) {
            return Self::default();
        }
        let mut channel = |protocol, direction| Some(subscribe_n2n(mux, protocol, direction));
        let mut channels = Self {
            notify_server: channel(PROTOCOL_N2N_LEIOSNOTIFY, Direction::ResponderDir),
            fetch_server: channel(PROTOCOL_N2N_LEIOSFETCH, Direction::ResponderDir),
            ..Self::default()
        };
        if with_clients {
            channels.notify_client = channel(PROTOCOL_N2N_LEIOSNOTIFY, Direction::InitiatorDir);
            channels.fetch_client = channel(PROTOCOL_N2N_LEIOSFETCH, Direction::InitiatorDir);
        }
        channels
    }
}

/// Below NodeToNodeV_16 a connection has neither of the two protocols.
fn unsubscribe_leios(version: u16, mux: &MuxHandle) {
    if version < N2N_V16 {
        mux.unsubscribe(PROTOCOL_N2N_LEIOSNOTIFY);
        mux.unsubscribe(PROTOCOL_N2N_LEIOSFETCH);
    }
}

/// Subscribes a mini-protocol of an N2N connection with its ingress limit.
fn subscribe_n2n(mux: &mut Mux<TcpBearer>, protocol: u16, direction: Direction) -> MuxChannel {
    mux.subscribe(protocol, direction, n2n_ingress_limit(protocol, direction))
}

/// Timeout for graceful protocol task shutdown (seconds).
///
/// dugite's own bound for a task that was CANCELLED (a close, or the join of hot tasks that
/// have ended already). It is not Haskell's `spsDeactivateTimeout`, which is 300 s
/// (`deactivateTimeout`, ouroboros-network 2.1.1.0 `Diffusion/Policies.hs` L31-32) and bounds
/// protocols that were asked to end themselves: that one is `DEACTIVATE_TIMEOUT` in
/// `connection_lifecycle.rs`. A task that does not end within this window is aborted.
const PROTOCOL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a handshake reply may take to be written: `sduHandshakeTimeout`
/// (ouroboros-network 2.1.1.0 `ConnectionHandler.hs` L101-102).
const REPLY_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Default TCP connect timeout.
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// A single multiplexed TCP connection to one Cardano peer.
///
/// Owns the mux task and provides protocol channels that can be taken
/// by protocol tasks when peer temperature changes. The mux stays alive
/// across Warm <-> Hot transitions; only the protocol tasks change.
///
/// # Channel Lifecycle
///
/// Channels are created during `connect()` / `accept()` and stored as
/// `Option<MuxChannel>`. When a protocol task starts, it takes the channel
/// (`Option::take`). When the task stops, the channel is consumed (mux
/// channels are not reusable after protocol completion — the mux handles
/// cleanup internally).
/// Aborts a spawned mux task unless explicitly disarmed (#924).
///
/// The mux task owns the `TcpBearer`, so simply dropping its `JoinHandle` on an
/// early return does **not** stop it — tokio detaches the task and it keeps the
/// socket open indefinitely. Every failed handshake therefore leaked a live
/// connection: an unauthenticated peer could send one malformed handshake per
/// socket and hold them all open. cardano-node closes the connection on every
/// refused handshake; dugite closed none of them.
///
/// Wrap the handle immediately after `tokio::spawn` and call [`Self::disarm`]
/// only once the connection is fully established and ownership moves into
/// `PeerConnection`.
pub(crate) struct MuxAbortGuard(Option<JoinHandle<Result<(), MuxError>>>);

impl MuxAbortGuard {
    pub(crate) fn new(handle: JoinHandle<Result<(), MuxError>>) -> Self {
        Self(Some(handle))
    }

    /// Take the handle back, cancelling the abort-on-drop behaviour.
    pub(crate) fn disarm(mut self) -> JoinHandle<Result<(), MuxError>> {
        self.0.take().expect("guard disarmed exactly once")
    }
}

impl Drop for MuxAbortGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// Closes the connection when the task that holds it panics. A responder's
/// supervisor that is gone would leave the peer with a protocol that never
/// answers.
struct CloseOnPanic(ConnectionTeardown);

impl Drop for CloseOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.close();
        }
    }
}

/// Close a connection whose handshake ended with a reply, once the reply is on the socket:
/// cardano-node writes it with `sendAll` (network-mux 1.2.0.0 `Bearer/Socket.hs` L484)
/// before it closes. A close with `SO_LINGER` 0 can be a reset (see `accept_n2n`), which can
/// still overtake a reply that needs a retransmission.
///
/// `written` is the mux's [`Mux::first_write`], `close` its [`Mux::close_token`], and
/// `ended` is cancelled when the mux ends. A refusal quotes what the peer sent, so it can
/// take more than one SDU: the mux writes the rest before it closes.
pub(crate) async fn close_after_reply(
    written: &CancellationToken,
    close: &CancellationToken,
    ended: &CancellationToken,
) {
    let _ = tokio::time::timeout(REPLY_WRITE_TIMEOUT, async {
        tokio::select! {
            () = written.cancelled() => {}
            () = ended.cancelled() => {}
        }
        close.cancel();
        ended.cancelled().await;
    })
    .await;
}

pub struct PeerConnection {
    /// Remote peer address.
    pub addr: SocketAddr,

    /// Local socket address (source endpoint of this connection).
    ///
    /// Together with `addr`, this forms the `ConnectionId` used by the
    /// lifecycle manager to distinguish concurrent connections to the same
    /// remote. For outbound connections this is the OS-chosen ephemeral
    /// source (or a bound listen-port when [`PeerConnection::connect`] was
    /// given a `local_listen_addr`). For inbound connections this is our
    /// listen address. Matches Haskell ouroboros-network's
    /// `ConnectionId { localAddress, remoteAddress }`.
    pub local_addr: SocketAddr,

    /// Whether we initiated this TCP connection (outbound) or accepted it (inbound).
    ///
    /// Determines which connection in a duplex pair runs initiator-side hot
    /// protocols (ChainSync client / BlockFetch client / TxSubmission2 client).
    /// In Haskell, the outbound side runs the client bundle; the inbound side
    /// only runs the responder bundle (servers).
    pub direction: PeerConnectionDirection,

    /// Negotiated N2N protocol version (14 to 16).
    pub version: u16,

    /// Cardano network magic (e.g. 2 for preview, 764824073 for mainnet).
    pub network_magic: u64,

    /// Whether this connection's negotiated N2N `DataFlow` is `Duplex`
    /// (`true`) rather than `Unidirectional` (`false`).
    ///
    /// Derived from the ACCEPTED version data at handshake completion —
    /// `min(local, remote)` `diffusionMode` per
    /// `Cardano.Network.NodeToNode.Version.acceptableVersion` — NOT from
    /// either side's raw locally-declared `initiator_only`. `Duplex` only
    /// when NEITHER side declared `InitiatorOnly`.
    ///
    /// It decides whether our governor may take a connection that the peer opened, and run
    /// our clients on it (`acquireOutboundConnection`, ouroboros-network 2.1.1.0
    /// `ConnectionManager/Core.hs` L1267-1372). Until it does, no client of ours runs
    /// there, duplex or not: a cardano-node with `DiffusionMode: InitiatorOnly` offers
    /// its peer's mode, so duplex, but has no responder, and ends the connection at our
    /// first message.
    ///
    /// See `.claude/agent-memory/cardano-haskell-oracle/n2n-diffusionmode-dataflow-duplex-gating.md`.
    pub(crate) negotiated_duplex: bool,
    /// Whether both sides agreed on peer sharing. If not, we neither ask this
    /// peer for addresses nor answer it.
    pub peer_sharing: bool,

    // ── Client protocol channels ──
    // Created during mux setup, taken when protocol tasks start.
    // `None` means the channel is currently in use by a running task.
    // For outbound connections: subscribed on InitiatorDir.
    // For inbound connections: subscribed on InitiatorDir (we act as client on initiator's direction).
    /// ChainSync client channel (protocol 2).
    pub(crate) chainsync_client_channel: Option<MuxChannel>,

    /// BlockFetch client channel (protocol 3).
    pub(crate) blockfetch_client_channel: Option<MuxChannel>,

    /// TxSubmission2 client channel (protocol 4).
    pub(crate) txsubmission_client_channel: Option<MuxChannel>,
    pub(crate) leios: LeiosChannels,

    /// KeepAlive client channel (protocol 8).
    pub(crate) keepalive_client_channel: Option<MuxChannel>,

    /// PeerSharing client channel (protocol 10).
    ///
    /// In Haskell, the PeerSharing initiator is part of the `Established`
    /// mini-protocol bundle — it runs for the lifetime of the warm (or hotter)
    /// connection and loops on a per-peer mailbox waiting for governor-driven
    /// share requests.  In dugite we mirror this: when a connection is promoted
    /// to warm, `take_peersharing_client_channel()` hands this channel to the
    /// spawned `peersharing_client_task` which loops waiting for request amounts
    /// from `ConnectionLifecycleManager::peersharing_request_txs`.  The channel
    /// comes back when our governor gives the connection up
    /// ([`Self::recover_warm_channels`]).
    ///
    /// Reference:
    /// `ouroboros-network/lib/Ouroboros/Network/PeerSharing.hs` —
    /// `peerSharingClient` / `PeerSharingController`.
    // Allow dead-code under `feature = "test-utils"` — the field is read by
    // the binary's `connection_lifecycle` module, which is not exposed via
    // the lib crate when `test-utils` re-exports `peer_connection`.
    #[allow(dead_code)]
    pub(crate) peersharing_client_channel: Option<MuxChannel>,

    // ── Server protocol channels ──
    // Always populated on both outbound and inbound connections.
    // For outbound connections: subscribed on ResponderDir (remote initiates, we respond).
    // For inbound connections: subscribed on ResponderDir (remote initiates, we respond).
    /// ChainSync server channel (protocol 2, ResponderDir).
    pub(crate) chainsync_server_channel: Option<MuxChannel>,

    /// BlockFetch server channel (protocol 3, ResponderDir).
    pub(crate) blockfetch_server_channel: Option<MuxChannel>,

    /// TxSubmission2 server channel (protocol 4, ResponderDir).
    pub(crate) txsubmission_server_channel: Option<MuxChannel>,

    /// KeepAlive server channel (protocol 8, ResponderDir).
    pub(crate) keepalive_server_channel: Option<MuxChannel>,

    /// PeerSharing server channel (protocol 10, ResponderDir).
    pub(crate) peersharing_server_channel: Option<MuxChannel>,

    // ── Mux lifecycle ──
    /// Handle to the spawned mux task. When this completes, the connection is dead.
    mux_handle: JoinHandle<Result<(), MuxError>>,

    /// Re-subscription handle for Hot→Warm demotion without TCP close.
    ///
    /// Populated at connect/accept time. Used by `stop_hot_protocols_and_recover()` to
    /// create fresh `MuxChannel` instances after hot protocol tasks have exited,
    /// mirroring Haskell's `deactivatePeerConnection` which keeps the mux alive.
    ///
    /// Reference: <https://github.com/IntersectMBO/ouroboros-network/blob/main/ouroboros-network/lib/Ouroboros/Network/PeerSelection/PeerStateActions.hs#L978>
    mux_resubscribe: MuxHandle,

    /// Top-level cancellation token for the entire connection.
    cancel: CancellationToken,

    /// Parent of every responder (server) task's token, a child of `cancel`. The mux task
    /// cancels it when the bearer dies, so a responder parked inside a handler (a tx waiting
    /// for mempool room, holding its places in the admission queues) is torn down at once, as
    /// Haskell's mux job pool cancels the mini-protocol threads. The CLIENT tasks hang off
    /// `cancel` itself, which a mux exit does not cancel, so their teardown is exactly what
    /// it was before: a client's channel does NOT see the bearer close (the `MuxHandle` keeps
    /// the ingress senders alive), so the connection is found dead by the sweep
    /// (`cleanup_dead_connections`, which sees the mux task finished), which shuts it down.
    server_cancel: CancellationToken,

    /// Cancelled when the mux task ends, however it ends (bearer closed, mux
    /// error, aborted by [`ConnectionTeardown`]). See [`Self::mux_ended`].
    mux_ended: CancellationToken,

    /// See [`ConnectionNumber`].
    number: ConnectionNumber,

    // ── Running protocol task handles ──
    //
    // Each entry carries a `&'static str` protocol name alongside the handle
    // and token (#1097): `stop_tasks`/`stop_hot_protocols_and_recover` used
    // to log a timeout/join-error with no indication of WHICH protocol was
    // slow to respond to cancellation, so a burst of "channel recovery
    // failed" warnings during peer-governor churn gave no way to tell
    // ChainSync, BlockFetch and TxSubmission2 apart — or to notice a pattern
    // (e.g. always the same protocol) that would point at a real regression.
    /// Warm-temperature protocol tasks: KeepAlive, and PeerSharing if it was agreed on.
    /// They run while our governor has the connection.
    warm_tasks: Vec<(&'static str, JoinHandle<()>, CancellationToken)>,

    /// Where the channels of [`Self::warm_tasks`] come back.
    warm_channels: Vec<tokio::sync::oneshot::Receiver<MuxChannel>>,

    /// Asks our KeepAlive client to end with `MsgDone`. A new one for each run.
    warm_end: CancellationToken,

    /// Since when our governor is giving the connection up, see
    /// [`Self::begin_release`].
    releasing_since: Option<tokio::time::Instant>,

    /// Hot-temperature protocol tasks (ChainSync, BlockFetch, TxSubmission2).
    hot_tasks: Vec<(&'static str, JoinHandle<()>, CancellationToken)>,

    /// Server protocol tasks (ChainSync, BlockFetch, TxSubmission2, KeepAlive, PeerSharing responders).
    /// Always populated — server protocols run on all connections so remote peers can pull blocks.
    server_tasks: Vec<(&'static str, JoinHandle<()>, CancellationToken)>,

    /// Who uses the connection.
    in_use: Arc<watch::Sender<InUse>>,
}

/// Who uses a connection. It is changed with [`InUse::change`] only.
struct InUse {
    /// The peer has opened it, and is no local root.
    by_stranger: bool,
    /// Our governor has taken this connection: we dialled it, or promoted the
    /// peer to hot on it (`acquireOutboundConnection` in Haskell). It is then
    /// the governor's to give up, whether or not the peer uses it.
    ours: bool,
    /// The governor gave it up when the peer had not used it for the idle timeout, and
    /// the peer has not since (`OutboundIdleState`).
    outbound_idle: bool,
    /// The governor gave it up, but it counts as if it had not.
    given_up_for_room: bool,
    /// How many responders run for the peer, as the inbound governor counts them
    /// (ouroboros-network 2.1.1.0 `InboundGovernor.hs` `inboundGovernorMuxTracer`):
    /// one runs from its start, on the first bytes the peer sends, to its clean end.
    running: usize,
    /// How many times the peer has started a responder.
    starts: u64,
    /// Since when `running` is 0 (`RemoteIdle`, the initial state).
    idle_since: tokio::time::Instant,
    /// The place of the connection among those that count as inbound. `None` before it
    /// has one and once it is being closed.
    slot: Option<InboundSlot>,
    /// [`InboundSlot::pruned`], also after that.
    pruned: Option<CancellationToken>,
}

impl InUse {
    fn new(ours: bool) -> Arc<watch::Sender<Self>> {
        Arc::new(watch::Sender::new(Self {
            by_stranger: !ours,
            ours,
            outbound_idle: false,
            given_up_for_room: false,
            running: 0,
            starts: 0,
            idle_since: tokio::time::Instant::now(),
            slot: None,
            pruned: None,
        }))
    }

    /// A peer that this node did not choose. See [`dugite_network::log_for_peer!`].
    fn is_stranger(&self) -> bool {
        self.by_stranger && !self.ours
    }

    fn counts(&self) -> Counts {
        let ours = self.ours || self.given_up_for_room;
        match self.running {
            0 if ours || self.outbound_idle => Counts::No,
            1.. if ours => Counts::Duplex,
            _ => Counts::Inbound,
        }
    }

    /// Make a change, and count the connection as inbound or not as it then is. See
    /// `crate::accept_limit`. Returns whether others are closed for it.
    fn change(in_use: &watch::Sender<Self>, change: impl FnOnce(&mut Self)) -> bool {
        let mut made_room = false;
        in_use.send_modify(|now| {
            change(now);
            now.outbound_idle &= !now.ours && now.running == 0;
            let counts = now.counts();
            if let Some(slot) = &mut now.slot {
                made_room = slot.set_counts(counts);
            }
        });
        made_room
    }
}

impl Drop for PeerConnection {
    /// A connection dropped without [`PeerConnection::shutdown`] must not leave its protocol
    /// tasks running: a responder parked on a full mempool holds its place in both admission
    /// queues, and nothing else would ever release it. Cancelling the connection token reaches
    /// every task's child token; aborting the mux closes the socket.
    fn drop(&mut self) {
        // The responders hold it too, and end later.
        self.release_inbound_slot();
        self.cancel.cancel();
        self.mux_handle.abort();
    }
}

/// Direction of a peer connection at the TCP level.
///
/// Mirrors `Ouroboros.Network.ConnectionManager.Types.Provenance` and is used
/// by the lifecycle manager to pick the correct connection for client-side
/// hot-protocol promotion when both an outbound and an inbound connection
/// exist to the same remote (duplex peer).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerConnectionDirection {
    /// We dialed the peer (TCP `connect`).
    Outbound,
    /// The peer dialed us (TCP `accept`).
    Inbound,
}

/// A boxed future type for protocol task factories.
///
/// Protocol task factories are async closures that receive a `MuxChannel`
/// and a `CancellationToken`, and run the protocol until cancelled or
/// the channel closes. Used by `start_warm_protocols` and `start_hot_protocols`.
pub type ProtocolTaskFn = Box<
    dyn FnOnce(
            MuxChannel,
            CancellationToken,
        ) -> Pin<Box<dyn Future<Output = ClientProtocolOutcome> + Send>>
        + Send,
>;

/// How a client-side (initiator) mini-protocol instance ended.
#[derive(Debug)]
pub enum ClientProtocolOutcome {
    /// It was cancelled, or finished without an error.
    Ended,
    /// A protocol error, a timeout or a bearer error. Fatal to the whole
    /// connection, as a responder's [`ServerProtocolOutcome::Failed`] is.
    Failed(String),
}

pub use crate::connection_number::ConnectionNumber;

/// Run a task of the connection with `addr`. A panic in it is logged, and `None`
/// is returned.
pub(crate) async fn catch_panic<T>(
    addr: SocketAddr,
    task: &'static str,
    run: impl Future<Output = T>,
) -> Option<T> {
    use futures::FutureExt;
    let panic = match std::panic::AssertUnwindSafe(run).catch_unwind().await {
        Ok(outcome) => return Some(outcome),
        Err(panic) => panic,
    };
    let text = panic
        .downcast_ref::<&'static str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no text");
    error!(
        %addr,
        task,
        panic = text,
        "a connection's task panicked, an error of this node and not of the peer"
    );
    None
}

/// Ends a connection because one of its mini-protocols failed.
///
/// network-mux 1.2.0.0 `Network/Mux.hs` `monitor`: `EventJobResult
/// (MiniProtocolException ..)` fails the mux whichever direction the
/// mini-protocol runs in. Cancelling the token alone is not a teardown: the
/// mux task owns the bearer, so it is aborted too.
#[derive(Clone)]
pub struct ConnectionTeardown {
    cancel: CancellationToken,
    mux_abort: tokio::task::AbortHandle,
    addr: SocketAddr,
    in_use: Arc<watch::Sender<InUse>>,
}

impl ConnectionTeardown {
    fn close(&self) {
        self.cancel.cancel();
        self.mux_abort.abort();
    }

    /// Run a mini-protocol. A panic in it closes this connection, and `None` is
    /// returned.
    ///
    /// In cardano-node any exception in a mini-protocol ends the mux
    /// (network-mux 1.2.0.0 `Network/Mux.hs` `jobHandler`), and one no policy
    /// knows closes that connection only (`RethrowPolicy.hs`, `ShutdownPeer`).
    /// The governor counts a failure whoever is to blame. A failure of the store
    /// that must stop the node has set the halt before it panics; that stands.
    async fn catch_panic<T>(
        &self,
        protocol: &'static str,
        run: impl Future<Output = T>,
    ) -> Option<T> {
        let outcome = catch_panic(self.addr, protocol, run).await;
        if outcome.is_none() {
            self.close();
        }
        outcome
    }

    fn client_failed(&self, protocol: &'static str, reason: &str) {
        // Already being torn down: this is a consequence, not a cause.
        if !self.cancel.is_cancelled() {
            log_for_peer!(
                WARN,
                stranger = self.in_use.borrow().is_stranger(),
                addr = %self.addr,
                protocol,
                reason,
                "client protocol failed, tearing down the connection"
            );
        }
        self.close();
    }
}

/// How a server-side (responder) mini-protocol instance ended.
///
/// Upstream `ouroboros-network` has exactly two terminal outcomes for a
/// responder, and dugite must reproduce both — see [`ServerProtocolTaskFn`].
#[derive(Debug)]
pub enum ServerProtocolOutcome {
    /// The remote ended this mini-protocol normally — its `MsgDone`.
    ///
    /// This is NOT the end of the connection. cardano-node sends ChainSync
    /// `MsgDone` on every Hot->Warm demotion (`deactivatePeerConnection`) and
    /// starts a fresh ChainSync session on the SAME bearer when it re-promotes.
    ClientDone,
    /// The task was cancelled through its token — the connection is being torn
    /// down by us, so there is nothing to re-arm.
    Cancelled,
    /// A protocol error. Fatal to the whole connection, not just this route.
    Failed(String),
}

/// A RESTARTABLE server-side protocol task factory.
///
/// `Fn`, not `FnOnce`: a responder must be re-runnable on the same connection.
/// That is the whole point — see [`PeerConnection::start_server_protocols`].
pub type ServerProtocolTaskFn = Arc<
    dyn Fn(
            MuxChannel,
            CancellationToken,
        ) -> Pin<Box<dyn Future<Output = ServerProtocolOutcome> + Send>>
        + Send
        + Sync,
>;

/// More than this many responder restarts inside
/// [`SERVER_RESTART_WINDOW`] is treated as abuse and kills the connection.
///
/// Legitimate Hot->Warm->Hot churn runs at roughly one demotion per tens of
/// seconds. A peer that can make us re-arm a route hundreds of times a second
/// is spamming `MsgDone`. Upstream has no such guard.
const SERVER_RESTART_BURST: u32 = 64;

/// How long after its end the KeepAlive responder does not start with another
/// one, only on its own data.
///
/// The inbound governor hears of the end from the mux and then arms KeepAlive
/// again (`MiniProtocolTerminated`, ouroboros-network 2.1.1.0
/// `InboundGovernor.hs` L465-470). Meanwhile the mux starts the responders for
/// which data has come (`EventStartOnDemand`, network-mux 1.2.0.0 `Mux.hs`
/// L750-763), without KeepAlive. That matters whenever a cardano-node gives us
/// up: it ends all its clients in one transaction (`closePeerConnection`,
/// `PeerStateActions.hs` L1057-1061), and one that was never used, such as
/// PeerSharing, starts our responder with its `MsgDone`. KeepAlive would start
/// too, with no client behind it, and fail the connection after 97 s.
///
/// Our responders are tasks of their own, with no queue that orders the two
/// events, so this is a time. The messages leave the peer together: a second
/// covers a retransmission of the later one. It is below the 5 s after which an
/// unused connection is closed.
const KEEPALIVE_REARM_DELAY: Duration = Duration::from_secs(1);

/// Window over which [`SERVER_RESTART_BURST`] is measured.
const SERVER_RESTART_WINDOW: Duration = Duration::from_secs(10);

impl PeerConnection {
    /// Returns `true` if this connection has server-side (responder) channels.
    ///
    /// Server channels are always present on both outbound and inbound connections.
    /// This check exists for defensive correctness — it should always return true.
    pub fn has_server_channels(&self) -> bool {
        self.chainsync_server_channel.is_some()
    }

    /// Establish an outbound connection to a peer.
    ///
    /// Performs TCP connect (with timeout), creates the mux, subscribes all
    /// protocol channels on `InitiatorDir`, spawns the mux task, and runs
    /// the N2N handshake. Returns a `PeerConnection` with channels ready
    /// for protocol tasks.
    ///
    /// # Arguments
    ///
    /// * `addr` — Remote peer socket address
    /// * `network_magic` — Cardano network identifier
    /// * `initiator_only` — True when DiffusionMode is InitiatorOnly
    /// * `peer_sharing` — Whether to advertise peer sharing support
    /// * `timeout` — Optional TCP connect timeout (defaults to 10s)
    ///
    /// # Errors
    ///
    /// Returns `NetworkError` on TCP connect failure, mux error, or
    /// handshake failure (version mismatch, network magic mismatch, etc.).
    pub async fn connect(
        addr: SocketAddr,
        network_magic: u64,
        initiator_only: bool,
        peer_sharing: bool,
        timeout: Option<Duration>,
        local_listen_addr: Option<SocketAddr>,
    ) -> Result<Self, PeerConnectionError> {
        let connect_timeout = timeout.unwrap_or(DEFAULT_CONNECT_TIMEOUT);

        // TCP connect with timeout. When the caller provides our N2N listen
        // address, we bind the outbound source port to it so remote peers see
        // a duplex-paired connection from (our_ip, our_listen_port) — matching
        // Haskell ouroboros-network's `configureOutboundSocket` convention.
        // An initiator-only connection has no responder to pair with, and is
        // not bound (`ConnectionManager/Core.hs` L1481-1489).
        let local_listen_addr = local_listen_addr.filter(|_| !initiator_only);
        let bearer_fut = async {
            match local_listen_addr {
                Some(local) => TcpBearer::connect_from(addr, local).await,
                None => TcpBearer::connect(addr).await,
            }
        };
        let bearer = tokio::time::timeout(connect_timeout, bearer_fut)
            .await
            .map_err(|_| PeerConnectionError::ConnectTimeout(addr))?
            .map_err(|e| PeerConnectionError::Connect(addr, e.to_string()))?;

        // Capture the OS-assigned (or REUSEPORT-bound) local source address
        // before the bearer moves into the mux. Used to build `ConnectionId`
        // — matches Haskell `Ouroboros.Network.ConnectionId` keying.
        let local_addr = bearer.local_addr().unwrap_or_else(|_| match addr {
            SocketAddr::V4(_) => "0.0.0.0:0".parse().unwrap(),
            SocketAddr::V6(_) => "[::]:0".parse().unwrap(),
        });
        Self::open(
            bearer,
            addr,
            local_addr,
            network_magic,
            initiator_only,
            peer_sharing,
        )
        .await
    }

    /// The part of [`Self::connect`] after the TCP connect: the mux and the
    /// handshake on a connection that we opened.
    async fn open(
        bearer: TcpBearer,
        addr: SocketAddr,
        local_addr: SocketAddr,
        network_magic: u64,
        initiator_only: bool,
        peer_sharing: bool,
    ) -> Result<Self, PeerConnectionError> {
        info!(%addr, %local_addr, "TCP connected, starting mux + handshake");
        // `connect_from` has done this for a bound socket already.
        bearer
            .reset_on_close()
            .map_err(|e| PeerConnectionError::Connect(addr, e.to_string()))?;

        // Create mux (we are initiator).
        let mut mux = Mux::new(bearer, true);

        // Subscribe handshake channel (protocol 0) — consumed during handshake. In
        // both directions: a peer that opened the connection at the same moment
        // proposes as an initiator too.
        let mut handshake_ch = mux.subscribe_both_directions(
            PROTOCOL_HANDSHAKE,
            Direction::InitiatorDir,
            n2n_ingress_limit(PROTOCOL_HANDSHAKE, Direction::InitiatorDir),
        );

        // Subscribe all N2N client protocol channels on InitiatorDir.
        // For outbound connections, we are the TCP initiator so our client
        // protocols use InitiatorDir.
        let chainsync_client_ch =
            subscribe_n2n(&mut mux, PROTOCOL_N2N_CHAINSYNC, Direction::InitiatorDir);
        let blockfetch_client_ch =
            subscribe_n2n(&mut mux, PROTOCOL_N2N_BLOCKFETCH, Direction::InitiatorDir);
        let txsubmission_client_ch =
            subscribe_n2n(&mut mux, PROTOCOL_N2N_TXSUBMISSION, Direction::InitiatorDir);
        let keepalive_client_ch =
            subscribe_n2n(&mut mux, PROTOCOL_N2N_KEEPALIVE, Direction::InitiatorDir);
        let peersharing_client_ch =
            subscribe_n2n(&mut mux, PROTOCOL_N2N_PEERSHARING, Direction::InitiatorDir);

        // Always subscribe ResponderDir channels for server protocols, regardless
        // of initiator_only. The mux flips direction on ingress: remote's InitiatorDir
        // messages arrive on our ResponderDir. The remote peer needs to pull blocks
        // from us via ChainSync/BlockFetch on this connection.
        //
        // With InitiatorOnly they run too, but no peer can count on them: cardano-node
        // runs no responders in that mode (`Diffusion.hs` L777-796), and as a relay it
        // does not use a connection that was negotiated as Unidirectional
        // (`ConnectionManager/Core.hs` L1710-1712, L1735-1736, `ForbiddenConnection`).
        let cs_srv = subscribe_n2n(&mut mux, PROTOCOL_N2N_CHAINSYNC, Direction::ResponderDir);
        let bf_srv = subscribe_n2n(&mut mux, PROTOCOL_N2N_BLOCKFETCH, Direction::ResponderDir);
        let tx_srv = subscribe_n2n(&mut mux, PROTOCOL_N2N_TXSUBMISSION, Direction::ResponderDir);
        let ka_srv = subscribe_n2n(&mut mux, PROTOCOL_N2N_KEEPALIVE, Direction::ResponderDir);
        let ps_srv = subscribe_n2n(&mut mux, PROTOCOL_N2N_PEERSHARING, Direction::ResponderDir);

        let leios = LeiosChannels::subscribe(&mut mux, true);

        // Take the re-subscription handle BEFORE consuming the mux into run().
        // This must happen after all subscribe() calls and before spawning run().
        let mux_resubscribe = mux.take_handle();

        // Spawn mux task — runs until bearer closes or error.
        // Issue #747: log WARN on unexpected mux exit so ingress-overflow and
        // other mux-level failures are not silently swallowed (they previously
        // produced no log output — the protocol tasks simply saw closed channels
        // and reported generic "send failed" errors, making root-cause analysis
        // very difficult).
        let cancel = CancellationToken::new();
        let server_cancel = cancel.child_token();
        let mux_addr_for_log = addr;
        let mux_cancel = server_cancel.clone();
        let mux_ended = CancellationToken::new();
        let in_use = InUse::new(true);
        let mux_handle = supervise_mux(
            mux_addr_for_log,
            mux.end(),
            mux.run(),
            mux_cancel,
            mux_ended.clone(),
            in_use.clone(),
        );

        // Abort the mux task (and so close the socket) if the handshake below
        // fails — see `MuxAbortGuard` (#924).
        let mux_guard = MuxAbortGuard::new(mux_handle);

        // Run N2N handshake on the handshake channel.
        let our_data = N2NVersionData::new(network_magic, initiator_only, peer_sharing);
        let handshake_result = run_n2n_handshake_client(&mut handshake_ch, &our_data)
            .await
            .map_err(|e| PeerConnectionError::Handshake(addr, e))?;

        let version = handshake_result.version;
        info!(%addr, version, "N2N handshake complete");
        unsubscribe_leios(version, &mux_resubscribe);
        let mux_handle = mux_guard.disarm();

        Ok(Self {
            addr,
            local_addr,
            direction: PeerConnectionDirection::Outbound,
            version,
            network_magic,
            // Dialing intrinsically means we run our own client role on this
            // connection — DataFlow only gates whether an ACCEPTED connection
            // may ALSO be used for our client role, not an outbound one.
            negotiated_duplex: true,
            peer_sharing: handshake_result.negotiated_peer_sharing,
            chainsync_client_channel: Some(chainsync_client_ch),
            blockfetch_client_channel: Some(blockfetch_client_ch),
            txsubmission_client_channel: Some(txsubmission_client_ch),
            leios,
            keepalive_client_channel: Some(keepalive_client_ch),
            peersharing_client_channel: Some(peersharing_client_ch),
            chainsync_server_channel: Some(cs_srv),
            blockfetch_server_channel: Some(bf_srv),
            txsubmission_server_channel: Some(tx_srv),
            keepalive_server_channel: Some(ka_srv),
            peersharing_server_channel: Some(ps_srv),
            mux_handle,
            mux_resubscribe,
            cancel,
            server_cancel,
            mux_ended,
            number: ConnectionNumber::next(),
            warm_tasks: Vec::new(),
            warm_channels: Vec::new(),
            warm_end: CancellationToken::new(),
            releasing_since: None,
            hot_tasks: Vec::new(),
            server_tasks: Vec::new(),
            in_use,
        })
    }

    /// Accept an inbound connection from a peer.
    ///
    /// Creates the mux from an already-accepted `TcpStream`, subscribes all
    /// protocol channels on `ResponderDir`, spawns the mux task, and runs
    /// the N2N handshake as server. Returns a `PeerConnection` with channels
    /// ready for protocol tasks.
    ///
    /// # Arguments
    ///
    /// * `stream` — Already-accepted TCP stream
    /// * `addr` — Remote peer socket address (for logging/identification)
    /// * `network_magic` — Cardano network identifier
    /// * `initiator_only` — True when DiffusionMode is InitiatorOnly
    /// * `peer_sharing` — Whether to advertise peer sharing support
    pub async fn accept(
        stream: tokio::net::TcpStream,
        addr: SocketAddr,
        network_magic: u64,
        initiator_only: bool,
        peer_sharing: bool,
    ) -> Result<Self, PeerConnectionError> {
        // Capture the local (listen-side) address from the accepted socket
        // before it moves into the bearer. Pairs with `addr` (peer) to form
        // the `ConnectionId`. Matches Haskell `Ouroboros.Network.Server.Sock`
        // which records `localAddress` from the accepted socket.
        let local_addr = stream.local_addr().unwrap_or_else(|_| match addr {
            SocketAddr::V4(_) => "0.0.0.0:0".parse().unwrap(),
            SocketAddr::V6(_) => "[::]:0".parse().unwrap(),
        });

        let bearer = TcpBearer::new(stream)
            .map_err(|e| PeerConnectionError::Connect(addr, e.to_string()))?;

        info!(%addr, %local_addr, "accepted inbound connection, starting mux + handshake");

        // Create mux (we are responder).
        let mut mux = Mux::new(bearer, false);
        let (replied, close) = (mux.first_write(), mux.close_token());

        // Subscribe handshake channel on ResponderDir.
        let mut handshake_ch = subscribe_n2n(&mut mux, PROTOCOL_HANDSHAKE, Direction::ResponderDir);

        // Subscribe all N2N server protocol channels on ResponderDir.
        // For inbound connections, we are the TCP responder. The remote peer's
        // InitiatorDir messages arrive on our ResponderDir, so our server
        // protocols use ResponderDir.
        let chainsync_server_ch =
            subscribe_n2n(&mut mux, PROTOCOL_N2N_CHAINSYNC, Direction::ResponderDir);
        let blockfetch_server_ch =
            subscribe_n2n(&mut mux, PROTOCOL_N2N_BLOCKFETCH, Direction::ResponderDir);
        let txsubmission_server_ch =
            subscribe_n2n(&mut mux, PROTOCOL_N2N_TXSUBMISSION, Direction::ResponderDir);
        let keepalive_server_ch =
            subscribe_n2n(&mut mux, PROTOCOL_N2N_KEEPALIVE, Direction::ResponderDir);
        let peersharing_server_ch =
            subscribe_n2n(&mut mux, PROTOCOL_N2N_PEERSHARING, Direction::ResponderDir);

        // In duplex mode, also subscribe InitiatorDir channels for client protocols.
        // For inbound connections in duplex mode, we can also act as client by
        // sending on InitiatorDir. The mux flips direction on egress so our
        // InitiatorDir messages reach the remote's ResponderDir.
        let (cs_cli, bf_cli, tx_cli, ka_cli, ps_cli) = if !initiator_only {
            let cs = subscribe_n2n(&mut mux, PROTOCOL_N2N_CHAINSYNC, Direction::InitiatorDir);
            let bf = subscribe_n2n(&mut mux, PROTOCOL_N2N_BLOCKFETCH, Direction::InitiatorDir);
            let tx = subscribe_n2n(&mut mux, PROTOCOL_N2N_TXSUBMISSION, Direction::InitiatorDir);
            let ka = subscribe_n2n(&mut mux, PROTOCOL_N2N_KEEPALIVE, Direction::InitiatorDir);
            let ps = subscribe_n2n(&mut mux, PROTOCOL_N2N_PEERSHARING, Direction::InitiatorDir);
            (Some(cs), Some(bf), Some(tx), Some(ka), Some(ps))
        } else {
            (None, None, None, None, None)
        };
        let leios = LeiosChannels::subscribe(&mut mux, !initiator_only);

        // Take the re-subscription handle BEFORE consuming the mux into run().
        let mux_resubscribe = mux.take_handle();

        // Spawn mux task.
        // Issue #747: log WARN on unexpected mux exit (same as outbound path).
        let cancel = CancellationToken::new();
        let server_cancel = cancel.child_token();
        let mux_addr_for_log = addr;
        let mux_cancel = server_cancel.clone();
        let mux_ended = CancellationToken::new();
        let in_use = InUse::new(false);
        let mux_handle = supervise_mux(
            mux_addr_for_log,
            mux.end(),
            mux.run(),
            mux_cancel,
            mux_ended.clone(),
            in_use.clone(),
        );

        // Abort the mux task (and so close the socket) on any early return
        // below — see `MuxAbortGuard` (#924). This is the inbound path, so a
        // leak here is remotely triggerable by an unauthenticated peer.
        let mux_guard = MuxAbortGuard::new(mux_handle);

        // Run N2N handshake as server.
        let our_data = N2NVersionData::new(network_magic, initiator_only, peer_sharing);
        let handshake_result = match run_n2n_handshake_server(&mut handshake_ch, &our_data).await {
            Ok(result) => result,
            Err(e) => {
                if e.refused_the_peer() {
                    close_after_reply(&replied, &close, &server_cancel).await;
                }
                return Err(PeerConnectionError::Handshake(addr, e));
            }
        };

        // #880: a query-mode handshake enumerated our versions (we already sent
        // MsgQueryReply): no mini-protocols run on it, and we close it as soon as the
        // reply is written, as cardano-node does. Its 20 s wait
        // (`handshake_QUERY_SHUTDOWN_DELAY`, ouroboros-network 2.1.1.0
        // `ConnectionHandler.hs` L475-479) holds no connection open: the handler writes
        // its promise first, `includeInboundConnection` returns `Disconnected` for a
        // query (`ConnectionManager/Core.hs` L903-905), and the accept thread closes the
        // socket on that (`Server.hs` L246-248) while the handler sleeps.
        if handshake_result.query {
            info!(%addr, "N2N version query answered, closing");
            close_after_reply(&replied, &close, &server_cancel).await;
            return Err(PeerConnectionError::Queried(addr));
        }

        let version = handshake_result.version;
        // The negotiated DataFlow comes from the ACCEPTED version data, not
        // from our own local `initiator_only` config.
        // `run_n2n_handshake_server` always returns `Some` for a completed
        // (non-query) N2N accept; default to `false` (Unidirectional — no
        // client protocols) if that were ever violated, since under-running
        // a client role is silent while over-running one sends unsolicited
        // traffic a peer may not be able to handle.
        let negotiated_duplex = !handshake_result.negotiated_initiator_only.unwrap_or(true);
        info!(%addr, version, negotiated_duplex, "N2N handshake complete (inbound)");
        unsubscribe_leios(version, &mux_resubscribe);
        let mux_handle = mux_guard.disarm();

        Ok(Self {
            addr,
            local_addr,
            direction: PeerConnectionDirection::Inbound,
            version,
            network_magic,
            negotiated_duplex,
            peer_sharing: handshake_result.negotiated_peer_sharing,
            chainsync_client_channel: cs_cli,
            blockfetch_client_channel: bf_cli,
            txsubmission_client_channel: tx_cli,
            leios,
            keepalive_client_channel: ka_cli,
            peersharing_client_channel: ps_cli,
            chainsync_server_channel: Some(chainsync_server_ch),
            blockfetch_server_channel: Some(blockfetch_server_ch),
            txsubmission_server_channel: Some(txsubmission_server_ch),
            keepalive_server_channel: Some(keepalive_server_ch),
            peersharing_server_channel: Some(peersharing_server_ch),
            mux_handle,
            mux_resubscribe,
            cancel,
            server_cancel,
            mux_ended,
            number: ConnectionNumber::next(),
            warm_tasks: Vec::new(),
            warm_channels: Vec::new(),
            warm_end: CancellationToken::new(),
            releasing_since: None,
            hot_tasks: Vec::new(),
            server_tasks: Vec::new(),
            in_use,
        })
    }

    fn teardown(&self) -> ConnectionTeardown {
        ConnectionTeardown {
            cancel: self.cancel.clone(),
            mux_abort: self.mux_handle.abort_handle(),
            addr: self.addr,
            in_use: self.in_use.clone(),
        }
    }

    /// A client of this connection panics.
    #[cfg(test)]
    pub fn a_client_panics(&self) {
        let teardown = self.teardown();
        tokio::spawn(async move {
            teardown
                .catch_panic("chainsync", async { panic!("a test") })
                .await
        });
    }

    /// See [`ConnectionNumber`].
    pub fn number(&self) -> ConnectionNumber {
        self.number
    }

    /// Run one client protocol; if it fails or panics, end the connection.
    pub(crate) fn spawn_client(
        &self,
        protocol: &'static str,
        factory: ProtocolTaskFn,
        channel: MuxChannel,
        token: CancellationToken,
    ) -> JoinHandle<()> {
        let teardown = self.teardown();
        tokio::spawn(async move {
            let run = async move { (factory)(channel, token).await };
            let outcome = teardown.catch_panic(protocol, run).await;
            if let Some(ClientProtocolOutcome::Failed(reason)) = outcome {
                teardown.client_failed(protocol, &reason);
            }
        })
    }

    /// Start warm-temperature protocols (KeepAlive).
    ///
    /// Takes the `keepalive_channel` and spawns a protocol task using the
    /// provided factory function. The factory receives the channel and a
    /// cancellation token, and should run the KeepAlive protocol until
    /// cancelled, or until `end` asks it to finish with `MsgDone`.
    ///
    /// # Panics
    ///
    /// Returns `Err` if the keepalive channel has already been taken
    /// (protocols already running).
    pub fn start_warm_protocols(
        &mut self,
        keepalive_fn: ProtocolTaskFn,
        end: CancellationToken,
    ) -> Result<(), PeerConnectionError> {
        let ch = self
            .keepalive_client_channel
            .take()
            .ok_or(PeerConnectionError::ChannelUnavailable("keepalive"))?;

        self.warm_end = end;
        self.start_warm_client("keepalive", keepalive_fn, ch);
        debug!(addr = %self.addr, "started warm protocols (KeepAlive)");
        Ok(())
    }

    /// Run a client for as long as our governor has the connection. Its channel comes
    /// back when it ends.
    pub(crate) fn start_warm_client(
        &mut self,
        protocol: &'static str,
        factory: ProtocolTaskFn,
        channel: MuxChannel,
    ) {
        let (lent, returned) = channel.lend();
        let token = self.cancel.child_token();
        let handle = self.spawn_client(protocol, factory, lent, token.clone());
        self.warm_tasks.push((protocol, handle, token));
        self.warm_channels.push(returned);
    }

    /// Our governor gives the connection up. The caller asks the PeerSharing client to
    /// end by dropping its requests' sender, and that client asks our KeepAlive client
    /// when its `MsgDone` has left. If none runs, KeepAlive is asked here. The connection
    /// stays ours until both have ended (`closePeerConnection`, ouroboros-network 2.1.1.0
    /// `PeerStateActions.hs` L1043-1111).
    ///
    /// cardano-node asks both at once, so its behaviour allows this order and does not
    /// guarantee it. The other order can end a good connection: a PeerSharing `MsgDone`
    /// that comes when the peer's KeepAlive responder has ended and waits on demand again
    /// starts that one too (network-mux 1.2.0.0 `Mux.hs` L750-763), and nobody
    /// pings it within its 97 s. This gives the order on the wire, not the order in which
    /// the peer handles the two: `Mux.hs` L584-606 prefers an ended responder and a command
    /// to a start on demand.
    pub fn begin_release(&mut self) {
        let peersharing_runs = self
            .warm_tasks
            .iter()
            .any(|(protocol, task, _)| *protocol == "peersharing" && !task.is_finished());
        if !peersharing_runs {
            self.warm_end.cancel();
        }
        self.releasing_since
            .get_or_insert_with(tokio::time::Instant::now);
    }

    /// Since when our governor is giving this connection up.
    pub fn releasing_since(&self) -> Option<tokio::time::Instant> {
        self.releasing_since
    }

    /// Every warm client has ended.
    pub fn warm_protocols_ended(&self) -> bool {
        self.warm_tasks.iter().all(|(_, h, _)| h.is_finished())
    }

    /// Take back the channels of the warm clients, which have ended, for the next time
    /// that our governor takes the connection. False if one is lost: the connection is
    /// of no more use then.
    pub fn recover_warm_channels(&mut self) -> bool {
        self.warm_tasks.clear();
        let mut all = true;
        for mut returned in std::mem::take(&mut self.warm_channels) {
            match returned.try_recv() {
                Ok(ch) if ch.protocol_id() == PROTOCOL_N2N_KEEPALIVE => {
                    self.keepalive_client_channel = Some(ch);
                }
                Ok(ch) => self.peersharing_client_channel = Some(ch),
                Err(_) => all = false,
            }
        }
        all
    }

    /// Start hot-temperature protocols (ChainSync, BlockFetch, TxSubmission2).
    ///
    /// Takes the corresponding channels and spawns each protocol as an
    /// independent tokio task using the provided factory functions. Each
    /// factory receives its channel and a cancellation token.
    ///
    /// The actual protocol logic (block processing, tx relay, etc.) is
    /// provided by the caller — this struct only manages the lifecycle.
    ///
    /// # Arguments
    ///
    /// * `chainsync_fn` — Factory for the ChainSync protocol task
    /// * `blockfetch_fn` — Factory for the BlockFetch protocol task
    /// * `txsubmission_fn` — Factory for the TxSubmission2 protocol task
    pub fn start_hot_protocols(
        &mut self,
        chainsync_fn: ProtocolTaskFn,
        blockfetch_fn: ProtocolTaskFn,
        txsubmission_fn: ProtocolTaskFn,
    ) -> Result<(), PeerConnectionError> {
        let cs_ch = self
            .chainsync_client_channel
            .take()
            .ok_or(PeerConnectionError::ChannelUnavailable("chainsync"))?;
        let bf_ch = self
            .blockfetch_client_channel
            .take()
            .ok_or(PeerConnectionError::ChannelUnavailable("blockfetch"))?;
        let tx_ch = self
            .txsubmission_client_channel
            .take()
            .ok_or(PeerConnectionError::ChannelUnavailable("txsubmission"))?;

        // Spawn ChainSync task.
        let cs_token = self.cancel.child_token();
        let cs_handle = self.spawn_client("chainsync", chainsync_fn, cs_ch, cs_token.clone());
        self.hot_tasks.push(("chainsync", cs_handle, cs_token));

        // Spawn BlockFetch task.
        let bf_token = self.cancel.child_token();
        let bf_handle = self.spawn_client("blockfetch", blockfetch_fn, bf_ch, bf_token.clone());
        self.hot_tasks.push(("blockfetch", bf_handle, bf_token));

        // Spawn TxSubmission2 task.
        let tx_token = self.cancel.child_token();
        let tx_handle = self.spawn_client("txsubmission", txsubmission_fn, tx_ch, tx_token.clone());
        self.hot_tasks.push(("txsubmission", tx_handle, tx_token));

        debug!(addr = %self.addr, "started hot protocols (ChainSync, BlockFetch, TxSubmission2)");
        Ok(())
    }

    /// Haskell counts the unacknowledged txids by the negotiated version
    /// (`txSubmissionConfigForVersion`, `txOutboundVersion`).
    pub fn tx_window(&self) -> TxWindow {
        match self.version >= N2N_V16 {
            true => TxWindow::Ours,
            false => TxWindow::OfTheProtocol,
        }
    }

    /// Whether LeiosNotify and LeiosFetch run on this connection.
    pub(crate) fn has_leios(&self) -> bool {
        self.version >= N2N_V16
    }

    /// Starts the clients of LeiosNotify and LeiosFetch, on a connection that
    /// [has](Self::has_leios) them.
    pub fn start_leios(
        &mut self,
        notify: ProtocolTaskFn,
        fetch: ProtocolTaskFn,
    ) -> Result<(), PeerConnectionError> {
        for (name, task, channel) in [
            ("leiosnotify", notify, self.leios.notify_client.take()),
            ("leiosfetch", fetch, self.leios.fetch_client.take()),
        ] {
            let channel = channel.ok_or(PeerConnectionError::ChannelUnavailable(name))?;
            let token = self.cancel.child_token();
            let handle = self.spawn_client(name, task, channel, token.clone());
            self.hot_tasks.push((name, handle, token));
        }
        Ok(())
    }

    /// Stop hot-temperature protocol tasks.
    ///
    /// Cancels all hot protocol tasks via their individual cancellation tokens
    /// and waits up to [`PROTOCOL_SHUTDOWN_TIMEOUT`] (5 seconds, dugite's own bound) for
    /// each to end. Any tasks that do not finish in time are forcibly aborted.
    pub async fn stop_hot_protocols(&mut self) {
        Self::stop_tasks(&mut self.hot_tasks, "hot", self.addr).await;
    }

    /// Stop hot-temperature protocol tasks and recover their channels.
    ///
    /// The last step of Haskell's `deactivatePeerConnection` (link below). The caller
    /// (`settle_clean_ends`) has asked the hot protocols to end themselves and waited up to
    /// `DEACTIVATE_TIMEOUT` (300 s, Haskell's `spsDeactivateTimeout`) for that; this joins the
    /// tasks, which have ended, within [`PROTOCOL_SHUTDOWN_TIMEOUT`], then uses
    /// `MuxHandle::resubscribe()` to atomically install fresh ingress receivers — keeping
    /// TCP+Mux alive.
    ///
    /// On success, `chainsync_client_channel`, `blockfetch_client_channel`, and
    /// `txsubmission_client_channel` are `Some` again and `start_hot_protocols`
    /// can be called immediately on the NEXT governor `PromoteToHot`.
    ///
    /// On timeout (task did not stop within 5 s), the task is forcibly aborted
    /// and the channel for that slot is left as `None` — the caller must fall
    /// back to full TCP close (matching Haskell's `Mux.stop pchMux` fallback).
    ///
    /// Reference:
    /// <https://github.com/IntersectMBO/ouroboros-network/blob/main/ouroboros-network/lib/Ouroboros/Network/PeerSelection/PeerStateActions.hs#L978>
    pub async fn stop_hot_protocols_and_recover(&mut self) -> bool {
        // Signal cancellation to all hot tasks.
        for (_, _, token) in &self.hot_tasks {
            token.cancel();
        }

        // Join each task within `PROTOCOL_SHUTDOWN_TIMEOUT` (5 s).
        // Must await each task individually so we can detect timeouts.
        let mut all_stopped = true;
        let drain = std::mem::take(&mut self.hot_tasks);
        for (name, handle, _) in drain {
            let abort_handle = handle.abort_handle();
            match tokio::time::timeout(PROTOCOL_SHUTDOWN_TIMEOUT, handle).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    warn!(addr = %self.addr, protocol = name, error = %e, "hot protocol task join error during deactivation");
                }
                Err(_) => {
                    // #1097: named so a burst of these during peer-governor churn
                    // can be told apart — e.g. "always blockfetch" points at a
                    // real regression in that task's cancellation handling,
                    // while an even mix across chainsync/blockfetch/txsubmission
                    // is consistent with ordinary real-network scheduling
                    // variance under load (see `demote_to_warm`'s fallback log,
                    // which this feeds, for the fuller picture).
                    warn!(
                        addr = %self.addr,
                        protocol = name,
                        "hot protocol task did not end within 5 s of its cancellation during deactivation, aborting"
                    );
                    abort_handle.abort();
                    all_stopped = false;
                }
            }
        }

        if !all_stopped {
            // Haskell fallback: if any task refused to stop, the connection is
            // considered corrupt — caller must do a full TCP close.
            warn!(addr = %self.addr, "hot protocol tasks did not stop cleanly — channel recovery skipped");
            return false;
        }

        // A hot protocol that failed while stopping has ended the connection.
        if self.cancel.is_cancelled() {
            return false;
        }

        // Re-subscribe hot client channels via the running mux's swappable senders.
        // This atomically installs new ingress receivers without touching TCP.
        // Both outbound and inbound-duplex connections use InitiatorDir for client
        // protocols (ChainSync/BlockFetch/TxSubmission are always client-side).
        let dir = Direction::InitiatorDir;

        let cs_ch = self
            .mux_resubscribe
            .resubscribe(PROTOCOL_N2N_CHAINSYNC, dir);
        let bf_ch = self
            .mux_resubscribe
            .resubscribe(PROTOCOL_N2N_BLOCKFETCH, dir);
        let tx_ch = self
            .mux_resubscribe
            .resubscribe(PROTOCOL_N2N_TXSUBMISSION, dir);

        if self.has_leios() {
            let again = |protocol| self.mux_resubscribe.resubscribe(protocol, dir);
            self.leios.notify_client = again(PROTOCOL_N2N_LEIOSNOTIFY);
            self.leios.fetch_client = again(PROTOCOL_N2N_LEIOSFETCH);
        }

        match (cs_ch, bf_ch, tx_ch) {
            (Some(cs), Some(bf), Some(tx)) => {
                self.chainsync_client_channel = Some(cs);
                self.blockfetch_client_channel = Some(bf);
                self.txsubmission_client_channel = Some(tx);
                debug!(addr = %self.addr, "hot protocol channels recovered via mux resubscribe");
                true
            }
            _ => {
                // Defensive: channels not in the handle (e.g. inbound-only connection
                // without client subscriptions). Caller falls back to TCP close.
                warn!(addr = %self.addr, "mux resubscribe returned None for hot channels — falling back to TCP close");
                false
            }
        }
    }

    /// Stop warm-temperature protocol tasks (KeepAlive).
    ///
    /// Same graceful-then-abort pattern as [`stop_hot_protocols`].
    pub async fn stop_warm_protocols(&mut self) {
        Self::stop_tasks(&mut self.warm_tasks, "warm", self.addr).await;
    }

    /// Start all five server-side (responder) protocol tasks on this
    /// connection, each under a supervisor that reproduces upstream's
    /// responder-termination policy (#980).
    ///
    /// Server protocols run the responder side: they wait for requests from
    /// the remote peer's client protocols and respond accordingly. In duplex
    /// mode, both client and server protocols run simultaneously on the same
    /// multiplexed connection.
    ///
    /// # Why a supervisor at all
    ///
    /// These tasks used to be spawned bare: whatever the protocol returned was
    /// logged and the task exited. Nothing observed the handles. The mux, the
    /// bearer and the TCP socket all stayed up, and
    /// [`crate::node::peer_connection`]'s ingress task silently discards frames
    /// for a route whose receiver has been dropped. So a downstream peer kept a
    /// live connection on which one mini-protocol answered nothing, forever,
    /// with no error and no disconnect — issue #980's exact fingerprint,
    /// including "restarting the downstream fixes it" (a new connection gets a
    /// new task).
    ///
    /// The trigger is ordinary, not exotic: cardano-node sends ChainSync
    /// `MsgDone` on every Hot->Warm demotion, dugite's server returned
    /// `Ok(())`, and the route was gone for the life of the connection. Under
    /// load the peer governor churns more, so it reproduced as "load-dependent".
    ///
    /// # The policy, from ouroboros-network
    ///
    /// `network-mux/src/Network/Mux.hs` on an exception in a mini-protocol:
    ///
    /// ```text
    /// | MiniProtocolException MiniProtocolNum MiniProtocolDir SomeException
    ///   -- ^ A mini-protocol thread terminated with an exception. We always
    ///   -- respond by terminating the whole mux.
    /// ```
    ///
    /// and `Ouroboros/Network/InboundGovernor.hs` on a clean termination:
    ///
    /// ```text
    /// MiniProtocolTerminated Terminated { tConnId, tMux, tMiniProtocolData = mpd, tResult } -> do
    ///   case tResult' of
    ///     Left e  -> ...  -- mux will shutdown, connection manager tears down the socket
    ///     Right _ -> runResponder tMux mpd >>= ...  -- TrResponderRestarted
    /// ```
    ///
    /// So: **error => kill the connection, clean exit => re-arm the route.**
    /// Upstream cannot even express the third state dugite was in — its
    /// responders are typed so that returning mid-protocol is not constructible,
    /// and an orphaned ingress queue eventually overruns and kills the mux
    /// anyway.
    ///
    /// The responder gets its channel back for the next run, with what the peer
    /// has sent meanwhile ([`MuxChannel::lend`]).
    pub fn start_server_protocols(
        &mut self,
        chainsync_server_fn: ServerProtocolTaskFn,
        blockfetch_server_fn: ServerProtocolTaskFn,
        txsubmission_server_fn: ServerProtocolTaskFn,
        keepalive_server_fn: ServerProtocolTaskFn,
        peersharing_server_fn: ServerProtocolTaskFn,
        leios: Option<[ServerProtocolTaskFn; 2]>,
    ) -> Result<(), PeerConnectionError> {
        type Server = (&'static str, u16, ServerProtocolTaskFn, Option<MuxChannel>);
        let mut specs: Vec<Server> = vec![
            (
                "chainsync",
                PROTOCOL_N2N_CHAINSYNC,
                chainsync_server_fn,
                self.chainsync_server_channel.take(),
            ),
            (
                "blockfetch",
                PROTOCOL_N2N_BLOCKFETCH,
                blockfetch_server_fn,
                self.blockfetch_server_channel.take(),
            ),
            (
                "txsubmission",
                PROTOCOL_N2N_TXSUBMISSION,
                txsubmission_server_fn,
                self.txsubmission_server_channel.take(),
            ),
            (
                "keepalive",
                PROTOCOL_N2N_KEEPALIVE,
                keepalive_server_fn,
                self.keepalive_server_channel.take(),
            ),
            (
                "peersharing",
                PROTOCOL_N2N_PEERSHARING,
                peersharing_server_fn,
                self.peersharing_server_channel.take(),
            ),
        ];
        if let Some([notify, fetch]) = leios {
            let channel = self.leios.notify_server.take();
            specs.push(("leiosnotify", PROTOCOL_N2N_LEIOSNOTIFY, notify, channel));
            let channel = self.leios.fetch_server.take();
            specs.push(("leiosfetch", PROTOCOL_N2N_LEIOSFETCH, fetch, channel));
        }

        // The peer's idle time counts from when it can be served.
        InUse::change(&self.in_use, |now| {
            now.idle_since = tokio::time::Instant::now()
        });
        for (label, protocol_id, factory, channel) in specs {
            let channel = channel.ok_or(PeerConnectionError::ChannelUnavailable(label))?;
            let task_token = self.server_cancel.child_token();
            let handle = Self::spawn_server_supervisor(
                label,
                protocol_id,
                factory,
                channel,
                task_token.clone(),
                self.teardown(),
                Arc::clone(&self.in_use),
            );
            self.server_tasks.push((label, handle, task_token));
        }

        debug!(addr = %self.addr, "started server protocols (ChainSync, BlockFetch, TxSubmission2, KeepAlive, PeerSharing)");
        Ok(())
    }

    /// Run one responder to termination, then apply the upstream policy.
    ///
    /// Tearing down ([`ConnectionTeardown::close`]) means BOTH cancelling the
    /// connection's token and aborting its mux. The token alone is not enough and
    /// would have been a silent no-op for the purpose at hand: nothing in the node aborts the mux when the connection
    /// token fires — `shutdown()` cancels the token and aborts `mux_handle` as
    /// two separate steps, and `is_alive()` reads only the mux handle. Cancel
    /// on its own would therefore stop the five protocol tasks while leaving
    /// the bearer and TCP socket open and the connection still "alive" to the
    /// reaper, which is a strictly worse version of the silence this whole fix
    /// exists to remove.
    ///
    /// Aborting the mux drops the bearer, closes the socket, and lets the
    /// downstream peer observe a disconnect and reconnect — the same
    /// observable outcome as upstream's mux dying on a `MiniProtocolException`.
    #[allow(clippy::too_many_arguments)]
    fn spawn_server_supervisor(
        label: &'static str,
        protocol_id: u16,
        factory: ServerProtocolTaskFn,
        initial_channel: MuxChannel,
        task_token: CancellationToken,
        connection: ConnectionTeardown,
        in_use: Arc<watch::Sender<InUse>>,
    ) -> JoinHandle<()> {
        let addr = connection.addr;
        let mut any_started = in_use.subscribe();
        let close_on_panic = CloseOnPanic(connection.clone());
        tokio::spawn(async move {
            let _close_on_panic = close_on_panic;
            let mut channel = initial_channel;
            let mut window_start = Instant::now();
            let mut restarts_in_window: u32 = 0;
            // When KeepAlive starts with the others again.
            let mut rearmed_at = None;

            loop {
                // Responders start on demand (cardano-diffusion 1.4.1.0
                // `NodeToNode.hs` L268-335): on the peer's first bytes, and
                // KeepAlive, a `StartOnDemandAny`, also when any other one
                // starts. A time limit on the peer's first message therefore
                // does not run while the peer runs nothing.
                let on_any = protocol_id == PROTOCOL_N2N_KEEPALIVE;
                let by_peer = tokio::select! {
                    biased;
                    _ = task_token.cancelled() => return,
                    data = channel.wait_for_data() => {
                        if let Err(e) = data {
                            debug!(%addr, protocol = label, error = %e, "connection closed");
                            connection.close();
                            return;
                        }
                        true
                    }
                    () = async {
                        let seen = match rearmed_at {
                            // None, even if another responder has started
                            // before this task first runs.
                            None => 0,
                            Some(at) => {
                                tokio::time::sleep_until(at).await;
                                any_started.borrow_and_update().starts
                            }
                        };
                        let _ = any_started.wait_for(|remote| remote.starts != seen).await;
                    }, if on_any => false,
                };
                InUse::change(&in_use, |remote| {
                    remote.running += 1;
                    remote.starts += u64::from(by_peer);
                });
                let (lent, mut returned) = channel.lend();
                let run = async { (factory)(lent, task_token.clone()).await };
                let outcome = connection.catch_panic(label, run).await;
                InUse::change(&in_use, |remote| {
                    remote.running -= 1;
                    if remote.running == 0 {
                        remote.idle_since = tokio::time::Instant::now();
                    }
                });
                rearmed_at = Some(tokio::time::Instant::now() + KEEPALIVE_REARM_DELAY);
                let Some(outcome) = outcome else {
                    return;
                };
                match outcome {
                    ServerProtocolOutcome::Cancelled => {
                        debug!(%addr, protocol = label, "server protocol cancelled");
                        return;
                    }
                    ServerProtocolOutcome::Failed(reason) => {
                        // Haskell: "We always respond by terminating the whole
                        // mux." Reject loudly beats going quiet — a peer that
                        // sees a disconnect reconnects; a peer that sees
                        // silence waits forever.
                        log_for_peer!(
                            WARN,
                            stranger = connection.in_use.borrow().is_stranger(),
                            %addr,
                            protocol = label,
                            reason = %reason,
                            "server protocol failed — tearing down the connection \
                             (a mini-protocol error is fatal to the whole mux upstream)"
                        );
                        connection.close();
                        return;
                    }
                    ServerProtocolOutcome::ClientDone => {
                        if task_token.is_cancelled() {
                            return;
                        }
                        // Rate guard — see SERVER_RESTART_BURST.
                        if window_start.elapsed() > SERVER_RESTART_WINDOW {
                            window_start = Instant::now();
                            restarts_in_window = 0;
                        }
                        restarts_in_window += 1;
                        if restarts_in_window > SERVER_RESTART_BURST {
                            log_for_peer!(
                                WARN,
                                stranger = connection.in_use.borrow().is_stranger(),
                                %addr,
                                protocol = label,
                                restarts = restarts_in_window,
                                window_secs = SERVER_RESTART_WINDOW.as_secs(),
                                "server protocol restarted too often — treating as \
                                 abusive and tearing down the connection"
                            );
                            connection.close();
                            return;
                        }

                        // What the peer has sent after its `MsgDone` starts
                        // the next run.
                        match returned.try_recv() {
                            Ok(same) => {
                                debug!(
                                    %addr,
                                    protocol = label,
                                    "responder re-armed after client MsgDone \
                                     (InboundGovernor TrResponderRestarted)"
                                );
                                channel = same;
                            }
                            Err(_) => {
                                // The responder has kept the channel, so the
                                // route would be silent from here on.
                                // Silence is the one outcome that is never
                                // acceptable: kill the connection instead.
                                warn!(
                                    %addr,
                                    protocol = label,
                                    "responder ended but the route cannot be re-armed \
                                     — tearing down rather than going silent"
                                );
                                connection.close();
                                return;
                            }
                        }
                    }
                }
            }
        })
    }

    /// Stop server-side protocol tasks.
    ///
    /// Same graceful-then-abort pattern as [`stop_hot_protocols`].
    pub async fn stop_server_protocols(&mut self) {
        Self::stop_tasks(&mut self.server_tasks, "server", self.addr).await;
    }

    /// Internal helper: cancel tasks, wait with timeout, abort stragglers.
    ///
    /// `label` names the temperature category ("hot"/"warm"/"server"); each
    /// task also carries its own `&'static str` protocol name (#1097) so a
    /// timeout/join-error log identifies WHICH protocol (chainsync,
    /// blockfetch, txsubmission, keepalive, peersharing) was slow, not just
    /// that "a" task in the category was.
    async fn stop_tasks(
        tasks: &mut Vec<(&'static str, JoinHandle<()>, CancellationToken)>,
        label: &str,
        addr: SocketAddr,
    ) {
        if tasks.is_empty() {
            return;
        }

        debug!(%addr, label, count = tasks.len(), "stopping protocol tasks");

        // Signal cancellation to all tasks.
        for (_, _, token) in tasks.iter() {
            token.cancel();
        }

        // Wait for graceful shutdown with timeout.
        // Get abort handles BEFORE moving JoinHandles into the timeout future,
        // so we can forcibly abort tasks that don't stop within the timeout.
        let drain = std::mem::take(tasks);
        for (protocol, handle, _) in drain {
            let abort_handle = handle.abort_handle();
            match tokio::time::timeout(PROTOCOL_SHUTDOWN_TIMEOUT, handle).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    // JoinError — task panicked or was cancelled.
                    warn!(%addr, label, protocol, error = %e, "protocol task join error");
                }
                Err(_) => {
                    // Timeout expired — forcibly abort the task.
                    warn!(%addr, label, protocol, "protocol task did not stop within timeout, aborting");
                    abort_handle.abort();
                }
            }
        }
    }

    /// Shut down the entire connection: stop all protocols, cancel the mux.
    ///
    /// This is the clean teardown path for Cold transition. After this call,
    /// the `PeerConnection` is no longer usable.
    pub async fn shutdown(&mut self) {
        info!(addr = %self.addr, "shutting down peer connection");

        // Stop protocol tasks first (graceful).
        self.stop_hot_protocols().await;
        self.stop_warm_protocols().await;
        self.stop_server_protocols().await;

        // Cancel the top-level token — this will signal any remaining child tasks.
        self.cancel.cancel();

        // Abort the mux task (drops the bearer, closing the TCP connection).
        self.mux_handle.abort();
        let _ = (&mut self.mux_handle).await;
    }

    /// The peer has opened it, but the topology names its address. Before the protocols
    /// are started.
    pub fn comes_from_local_root(&mut self) {
        InUse::change(&self.in_use, |now| now.by_stranger = false);
    }

    /// Whether the peer has opened it, is no local root, and our governor does not have it.
    pub fn is_by_stranger(&self) -> bool {
        self.in_use.borrow().is_stranger()
    }

    /// The place of this connection, which the peer has opened, among the inbound ones.
    /// If it is chosen to be closed, the mux ends at once, and with it the connection.
    pub fn count_as_inbound(&mut self, slot: InboundSlot) {
        let pruned = slot.pruned();
        let mux = self.mux_handle.abort_handle();
        let closed = self.cancel.clone();
        tokio::spawn({
            let pruned = pruned.clone();
            async move {
                tokio::select! {
                    () = pruned.cancelled() => mux.abort(),
                    () = closed.cancelled() => {}
                }
            }
        });
        InUse::change(&self.in_use, |now| {
            now.slot = Some(slot);
            now.pruned = Some(pruned);
        });
    }

    /// Whether this connection was closed to make room for another.
    pub fn is_pruned(&self) -> bool {
        let in_use = self.in_use.borrow();
        in_use.pruned.as_ref().is_some_and(|p| p.is_cancelled())
    }

    /// If we have opened this connection, count it as inbound while the peer uses it or
    /// we do not.
    pub fn count_if_used_by_peer(&mut self, inbound: &InboundConnections, local_root: bool) {
        if self.direction == PeerConnectionDirection::Outbound {
            self.count_as_inbound(inbound.free_slot(self.addr, local_root));
        }
    }

    /// It is being closed, and counts no more.
    pub fn release_inbound_slot(&mut self) {
        InUse::change(&self.in_use, |now| now.slot = None);
    }

    /// Our governor takes this connection.
    pub fn take_into_use(&mut self) {
        InUse::change(&self.in_use, |now| {
            now.ours = true;
            now.given_up_for_room = false;
        });
    }

    /// Our governor gives this connection up. If the peer has not used it for
    /// `idle_timeout`, it does not count as inbound until the peer does: `OutboundDupState`
    /// is `Expired` then and becomes `OutboundIdleState`, not `InboundIdleState`
    /// (ouroboros-network 2.1.1.0 `ConnectionManager/Core.hs` L1889-1903). If others are
    /// closed for it, it goes on counting as before (L1903-1935).
    pub fn release_from_use(&mut self, idle_timeout: Duration) {
        let made_room = InUse::change(&self.in_use, |now| {
            now.ours = false;
            now.outbound_idle = now.idle_since.elapsed() >= idle_timeout;
        });
        self.releasing_since = None;
        if made_room {
            InUse::change(&self.in_use, |now| now.given_up_for_room = true);
        }
    }

    /// Whether our governor has this connection.
    pub fn is_in_our_use(&self) -> bool {
        self.in_use.borrow().ours
    }

    /// Whether this connection counts as inbound, by its use and not by its place.
    pub fn counts_as_inbound(&self) -> bool {
        self.in_use.borrow().counts() != Counts::No
    }

    /// Whether the peer runs a mini-protocol on this connection.
    pub fn is_used_by_peer(&self) -> bool {
        self.in_use.borrow().running > 0
    }

    /// Whether neither side uses this connection, and the peer has not for
    /// `idle_timeout`.
    pub fn unused_for(&self, idle_timeout: Duration) -> bool {
        let remote = self.in_use.borrow();
        !remote.ours && remote.running == 0 && remote.idle_since.elapsed() >= idle_timeout
    }

    /// How many responders run, and how many the peer has started.
    #[cfg(test)]
    pub fn responders(&self) -> (usize, u64) {
        let remote = self.in_use.borrow();
        (remote.running, remote.starts)
    }

    /// Check if the underlying mux is still running.
    ///
    /// Returns `false` if the mux task has completed (connection is dead).
    /// The node should treat this as a connection failure and clean up.
    pub fn is_alive(&self) -> bool {
        !self.mux_ended.is_cancelled() && !self.mux_handle.is_finished()
    }

    /// Cancelled as soon as the mux task has ended, for whatever reason.
    pub fn mux_ended(&self) -> CancellationToken {
        self.mux_ended.clone()
    }

    /// Get the top-level cancellation token for this connection.
    ///
    /// Child tokens derived from this are used by individual protocol tasks.
    /// Cancelling this token will signal all protocol tasks to stop.
    pub fn cancel_token(&self) -> &CancellationToken {
        &self.cancel
    }

    /// Check if warm protocols are currently running.
    pub fn has_warm_protocols(&self) -> bool {
        !self.warm_tasks.is_empty()
    }

    /// The hot protocols were started, and every one has ended.
    pub fn hot_protocols_ended(&self) -> bool {
        !self.hot_tasks.is_empty() && self.hot_tasks.iter().all(|(_, h, _)| h.is_finished())
    }

    /// Check if hot protocols are currently running.
    pub fn has_hot_protocols(&self) -> bool {
        !self.hot_tasks.is_empty()
    }

    /// Take the PeerSharing client channel for use by the peersharing client task.
    ///
    /// Returns `None` if the channel is unavailable (not subscribed on this
    /// connection, or in use by a running task).  For inbound connections
    /// that were accepted with `initiator_only = true`, the initiator-direction
    /// channels are `None` and this correctly returns `None`.
    // Allow dead-code: only called from the binary's
    // `connection_lifecycle.rs`, which is not part of the lib crate when
    // built with `--all-features` (test-utils re-exports peer_connection
    // only).
    #[allow(dead_code)]
    pub(crate) fn take_peersharing_client_channel(&mut self) -> Option<MuxChannel> {
        self.peersharing_client_channel.take()
    }

    /// Check whether the hot client protocol channels are still available for use.
    ///
    /// Returns `true` only if ALL three hot client channels (ChainSync, BlockFetch,
    /// TxSubmission2) are present.  Once `start_hot_protocols` has been called,
    /// all three channels are moved (`Option::take`) into their respective tasks
    /// and this method returns `false` — the channels cannot be reclaimed without
    /// closing the TCP connection and opening a fresh `PeerConnection`.
    ///
    /// Used as a pre-flight check in `promote_to_hot` to detect the warm→hot
    /// promotion race (#516) early and emit a clear diagnostic before returning
    /// `PeerConnectionError::ChannelUnavailable`.
    pub fn has_hot_client_channels(&self) -> bool {
        self.chainsync_client_channel.is_some()
            && self.blockfetch_client_channel.is_some()
            && self.txsubmission_client_channel.is_some()
    }
}

/// Errors specific to `PeerConnection` lifecycle operations.
#[derive(Debug)]
pub enum PeerConnectionError {
    /// TCP connect timed out.
    ConnectTimeout(SocketAddr),
    /// TCP connect or bearer creation failed.
    Connect(SocketAddr, String),
    /// N2N handshake failed.
    Handshake(SocketAddr, dugite_network::error::HandshakeError),
    /// The peer asked for our versions and has the answer. The connection is closed.
    Queried(SocketAddr),
    /// Requested protocol channel is unavailable (already taken or not subscribed).
    ChannelUnavailable(&'static str),
    /// Mux error during operation.
    Mux(MuxError),
}

impl std::fmt::Display for PeerConnectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ConnectTimeout(addr) => write!(f, "TCP connect timeout to {addr}"),
            Self::Connect(addr, reason) => write!(f, "connect to {addr} failed: {reason}"),
            Self::Handshake(addr, reason) => write!(f, "handshake with {addr} failed: {reason}"),
            Self::Queried(addr) => write!(f, "{addr} queried our versions"),
            Self::ChannelUnavailable(proto) => {
                write!(f, "{proto} channel unavailable (already taken)")
            }
            Self::Mux(e) => write!(f, "mux error: {e}"),
        }
    }
}

impl std::error::Error for PeerConnectionError {}

impl From<MuxError> for PeerConnectionError {
    fn from(e: MuxError) -> Self {
        Self::Mux(e)
    }
}

/// Test-only and `test-utils`-feature helpers for constructing fake
/// `PeerConnection` instances in unit and integration tests.
///
/// All methods in this block are excluded from production builds.  They are
/// compiled when running `cargo test` (the crate's own unit tests) OR when
/// the `test-utils` feature is enabled (integration tests in
/// `tests/lifecycle_invariants.rs`).
#[cfg(any(test, feature = "test-utils"))]
impl PeerConnection {
    /// Create a minimal `PeerConnection` for use in unit tests.
    ///
    /// Spawns a no-op mux task so the `JoinHandle` is valid.  All protocol
    /// channels are `None`, and all task lists are empty.  The instance
    /// must be created inside a tokio runtime context (e.g. `#[tokio::test]`).
    pub fn fake_for_test(addr: SocketAddr) -> Self {
        let local_addr: SocketAddr = match addr {
            SocketAddr::V4(_) => "127.0.0.1:0".parse().unwrap(),
            SocketAddr::V6(_) => "[::1]:0".parse().unwrap(),
        };
        Self::fake_for_test_with_local(addr, local_addr, PeerConnectionDirection::Outbound)
    }

    /// Variant of [`fake_for_test`] that also pins the `local_addr` and
    /// direction so tests can build distinct `ConnectionId`s for the same
    /// remote (e.g. an outbound + inbound duplex pair).
    pub fn fake_for_test_with_local(
        addr: SocketAddr,
        local_addr: SocketAddr,
        direction: PeerConnectionDirection,
    ) -> Self {
        let mux_handle = tokio::spawn(async { Ok::<(), MuxError>(()) });
        let cancel = tokio_util::sync::CancellationToken::new();
        let server_cancel = cancel.child_token();
        Self {
            addr,
            local_addr,
            direction,
            version: 0,
            network_magic: 0,
            // Generic test helper, not used to exercise duplex gating —
            // default permissive. Tests that need the gating itself use
            // `set_negotiated_duplex_for_test`.
            negotiated_duplex: true,
            peer_sharing: true,
            chainsync_client_channel: None,
            blockfetch_client_channel: None,
            txsubmission_client_channel: None,
            leios: LeiosChannels::default(),
            keepalive_client_channel: None,
            peersharing_client_channel: None,
            chainsync_server_channel: None,
            blockfetch_server_channel: None,
            txsubmission_server_channel: None,
            keepalive_server_channel: None,
            peersharing_server_channel: None,
            mux_handle,
            mux_resubscribe: MuxHandle::empty(),
            cancel,
            server_cancel,
            mux_ended: CancellationToken::new(),
            number: ConnectionNumber::next(),
            warm_tasks: Vec::new(),
            warm_channels: Vec::new(),
            warm_end: CancellationToken::new(),
            releasing_since: None,
            hot_tasks: Vec::new(),
            server_tasks: Vec::new(),
            in_use: InUse::new(direction == PeerConnectionDirection::Outbound),
        }
    }

    /// Create a `PeerConnection` with **fake but present** hot client channels.
    ///
    /// Each channel is backed by a disconnected `mpsc` pair (the sender side is
    /// kept alive for the lifetime of this helper).  The channels are functional
    /// enough for `start_hot_protocols` / `has_hot_client_channels` checks; they
    /// will return `MuxError::BearerClosed` on the first actual `recv()`.
    ///
    /// Used by regression tests for the warm→hot promotion race (#516).
    pub fn fake_with_hot_channels(addr: SocketAddr) -> Self {
        use std::sync::atomic::AtomicUsize;
        use tokio::sync::mpsc;

        fn make_channel(protocol_id: u16) -> MuxChannel {
            // Shared egress queue — the sender end is kept alive by the channel itself.
            let (egress_tx, _egress_rx) = mpsc::channel(32);
            // Ingress: receiver lives inside MuxChannel; sender dropped immediately so
            // recv() returns BearerClosed, mimicking a closed connection.
            let (_ingress_tx, ingress_rx) = mpsc::channel(32);
            MuxChannel::new(
                protocol_id,
                dugite_network::mux::segment::Direction::InitiatorDir,
                egress_tx,
                ingress_rx,
                65536,
                std::sync::Arc::new(AtomicUsize::new(0)),
            )
        }

        let local_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let mux_handle = tokio::spawn(async { Ok::<(), MuxError>(()) });

        use dugite_network::protocol::{
            PROTOCOL_N2N_BLOCKFETCH, PROTOCOL_N2N_CHAINSYNC, PROTOCOL_N2N_KEEPALIVE,
            PROTOCOL_N2N_TXSUBMISSION,
        };

        let cancel = tokio_util::sync::CancellationToken::new();
        let server_cancel = cancel.child_token();
        Self {
            addr,
            local_addr,
            direction: PeerConnectionDirection::Outbound,
            version: 0,
            network_magic: 0,
            // Default permissive — callers exercising the Unidirectional
            // case use `set_negotiated_duplex_for_test(false)`.
            negotiated_duplex: true,
            peer_sharing: true,
            chainsync_client_channel: Some(make_channel(PROTOCOL_N2N_CHAINSYNC)),
            blockfetch_client_channel: Some(make_channel(PROTOCOL_N2N_BLOCKFETCH)),
            txsubmission_client_channel: Some(make_channel(PROTOCOL_N2N_TXSUBMISSION)),
            leios: LeiosChannels::default(),
            keepalive_client_channel: Some(make_channel(PROTOCOL_N2N_KEEPALIVE)),
            peersharing_client_channel: None,
            chainsync_server_channel: None,
            blockfetch_server_channel: None,
            txsubmission_server_channel: None,
            keepalive_server_channel: None,
            peersharing_server_channel: None,
            mux_handle,
            mux_resubscribe: MuxHandle::empty(),
            cancel,
            server_cancel,
            mux_ended: CancellationToken::new(),
            number: ConnectionNumber::next(),
            warm_tasks: Vec::new(),
            warm_channels: Vec::new(),
            warm_end: CancellationToken::new(),
            releasing_since: None,
            hot_tasks: Vec::new(),
            server_tasks: Vec::new(),
            in_use: InUse::new(true),
        }
    }

    /// Build a `PeerConnection` with real, mux-backed SERVER (responder)
    /// channels, for the #980 responder-restart integration test.
    ///
    /// The initiator-side twin already exists ([`Self::fake_with_mux_resubscribe`]).
    /// This one is what makes the responder half testable at all: the property
    /// under test — "a responder that ends cleanly is re-armed on the same
    /// bearer" — is only observable when `MuxHandle::resubscribe` has genuine
    /// `SwappableSender` entries for `ResponderDir`.
    #[allow(clippy::too_many_arguments)]
    pub fn fake_with_server_channels(
        addr: SocketAddr,
        local_addr: SocketAddr,
        cs_ch: MuxChannel,
        bf_ch: MuxChannel,
        tx_ch: MuxChannel,
        ka_ch: MuxChannel,
        ps_ch: MuxChannel,
        mux_task: JoinHandle<Result<(), MuxError>>,
        mux_resubscribe: MuxHandle,
    ) -> Self {
        // As in the real accept path, the end of the mux cancels the connection's tokens. The
        // caller's task is aborted if this wrapper is, so aborting the connection still closes
        // the bearer.
        let cancel = tokio_util::sync::CancellationToken::new();
        let server_cancel = cancel.child_token();
        let mux_cancel = server_cancel.clone();
        let mux_ended = CancellationToken::new();
        let in_use = InUse::new(false);
        let mux_task = supervise_mux(
            addr,
            MuxEnd::default(),
            async move {
                struct AbortOnDrop(JoinHandle<Result<(), MuxError>>);
                impl Drop for AbortOnDrop {
                    fn drop(&mut self) {
                        self.0.abort();
                    }
                }
                let mut inner = AbortOnDrop(mux_task);
                (&mut inner.0).await.unwrap_or(Ok(()))
            },
            mux_cancel,
            mux_ended.clone(),
            in_use.clone(),
        );
        Self {
            addr,
            local_addr,
            direction: PeerConnectionDirection::Inbound,
            version: 0,
            network_magic: 0,
            // Server-channels-only fake for the #980 responder-restart test —
            // no client protocols are exercised, so the value is inert.
            negotiated_duplex: true,
            peer_sharing: true,
            chainsync_client_channel: None,
            blockfetch_client_channel: None,
            txsubmission_client_channel: None,
            leios: LeiosChannels::default(),
            keepalive_client_channel: None,
            peersharing_client_channel: None,
            chainsync_server_channel: Some(cs_ch),
            blockfetch_server_channel: Some(bf_ch),
            txsubmission_server_channel: Some(tx_ch),
            keepalive_server_channel: Some(ka_ch),
            peersharing_server_channel: Some(ps_ch),
            mux_handle: mux_task,
            mux_resubscribe,
            cancel,
            server_cancel,
            mux_ended,
            number: ConnectionNumber::next(),
            warm_tasks: Vec::new(),
            warm_channels: Vec::new(),
            warm_end: CancellationToken::new(),
            releasing_since: None,
            hot_tasks: Vec::new(),
            server_tasks: Vec::new(),
            in_use,
        }
    }

    /// The connection-wide cancellation token, so a test can observe that a
    /// failing responder tore the whole connection down (#980).
    pub fn cancel_token_for_test(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// The protocol names currently in `hot_tasks`, in push order, so a test
    /// can verify `start_hot_protocols` labels each spawned task correctly
    /// (#1097) — the labels are what let an operator tell ChainSync,
    /// BlockFetch and TxSubmission2 apart in a "channel recovery failed"
    /// warning during peer-governor churn.
    pub fn hot_task_names_for_test(&self) -> Vec<&'static str> {
        self.hot_tasks.iter().map(|(name, _, _)| *name).collect()
    }

    /// The protocol names currently in `warm_tasks`, in push order.
    pub fn warm_task_names_for_test(&self) -> Vec<&'static str> {
        self.warm_tasks.iter().map(|(name, _, _)| *name).collect()
    }

    /// Override the negotiated-`Duplex` flag on a fake connection, for tests
    /// of a connection that our clients cannot use (`fake_with_hot_channels` defaults to
    /// `true`).
    pub fn set_negotiated_duplex_for_test(&mut self, duplex: bool) {
        self.negotiated_duplex = duplex;
    }

    /// Create a `PeerConnection` backed by caller-supplied channels and a real
    /// `MuxHandle` for the `stop_hot_protocols_and_recover()` integration test.
    ///
    /// Used exclusively by `tests/lifecycle_invariants.rs` to construct a
    /// connection from a manually-built mux (bypassing the N2N handshake) so
    /// that `MuxHandle::resubscribe()` has real `SwappableSender` entries.
    ///
    /// # Parameters
    ///
    /// * `addr` — Nominal remote peer address (used for logging).
    /// * `local_addr` — Local socket address.
    /// * `direction` — `Outbound` for initiator-side connections.
    /// * `cs_ch`, `bf_ch`, `tx_ch`, `ka_ch` — Pre-subscribed client channels.
    /// * `mux_task` — `JoinHandle` for the spawned mux task.
    /// * `mux_resubscribe` — `MuxHandle` taken from the same mux before `run()`.
    #[allow(clippy::too_many_arguments)]
    pub fn fake_with_mux_resubscribe(
        addr: SocketAddr,
        local_addr: SocketAddr,
        direction: PeerConnectionDirection,
        cs_ch: MuxChannel,
        bf_ch: MuxChannel,
        tx_ch: MuxChannel,
        ka_ch: MuxChannel,
        mux_task: tokio::task::JoinHandle<Result<(), MuxError>>,
        mux_resubscribe: MuxHandle,
    ) -> Self {
        let cancel = tokio_util::sync::CancellationToken::new();
        let server_cancel = cancel.child_token();
        Self {
            addr,
            local_addr,
            direction,
            version: 0,
            network_magic: 0,
            // `tests/lifecycle_invariants.rs` helper — bypasses the N2N
            // handshake entirely, so there is no negotiated value to derive;
            // default permissive.
            negotiated_duplex: true,
            peer_sharing: true,
            chainsync_client_channel: Some(cs_ch),
            blockfetch_client_channel: Some(bf_ch),
            txsubmission_client_channel: Some(tx_ch),
            leios: LeiosChannels::default(),
            keepalive_client_channel: Some(ka_ch),
            peersharing_client_channel: None,
            chainsync_server_channel: None,
            blockfetch_server_channel: None,
            txsubmission_server_channel: None,
            keepalive_server_channel: None,
            peersharing_server_channel: None,
            mux_handle: mux_task,
            mux_resubscribe,
            cancel,
            server_cancel,
            mux_ended: CancellationToken::new(),
            number: ConnectionNumber::next(),
            warm_tasks: Vec::new(),
            warm_channels: Vec::new(),
            warm_end: CancellationToken::new(),
            releasing_since: None,
            hot_tasks: Vec::new(),
            server_tasks: Vec::new(),
            in_use: InUse::new(direction == PeerConnectionDirection::Outbound),
        }
    }
}

/// Spawn the task that runs a connection's mux, for the outbound and the inbound path alike,
/// and the one place the end of the mux is turned into the end of the connection's responders.
///
/// When the mux ends (the bearer is gone, or it failed: the failure is logged) the responder
/// tasks are cancelled at once, as Haskell's mux job pool cancels the mini-protocol threads when
/// the mux ends. A responder parked in a handler (a tx waiting for mempool room) holds the
/// submitters' admission turns, and so would block every other submitter until the periodic
/// dead-connection sweep. The client tasks are not cancelled here: they do not see the bearer
/// close, and their teardown is the sweep's, as before.
///
/// `mux_cancel` is the token the responder tasks are children of (`server_cancel`). `mux_ended`
/// is cancelled with it, when the task is aborted as well as when the mux returns: the lifecycle
/// manager waits on it to account for the connection's end at once.
///
/// One line says how a connection ended that this node did not end, and how long it lived.
/// cardano-node traces that for each connection too (`PeerMonitoringError`, ouroboros-network
/// 2.1.1.0 `PeerStateActions.hs` L846), with `BearerClosed` for the end of the stream
/// (network-mux 1.2.0.0 `Bearer/Socket.hs` L457) and the `IOException` for a reset.
fn supervise_mux<F>(
    addr: SocketAddr,
    end: MuxEnd,
    mux_run: F,
    mux_cancel: CancellationToken,
    mux_ended: CancellationToken,
    in_use: Arc<watch::Sender<InUse>>,
) -> JoinHandle<Result<(), MuxError>>
where
    F: Future<Output = Result<(), MuxError>> + Send + 'static,
{
    let opened = tokio::time::Instant::now();
    // Cancelled before the end of the mux if this node closes the connection.
    let closing = mux_cancel.clone();
    // An aborted task's locals are dropped, its remaining code does not run. Built outside the
    // task so that an abort before its first poll drops it too.
    let on_end = (mux_cancel.drop_guard(), mux_ended.drop_guard());
    tokio::spawn(async move {
        let _on_end = on_end;
        let result = mux_run.await;
        let lived_secs = opened.elapsed().as_secs();
        let stranger = in_use.borrow().is_stranger();
        let ended_by_us = closing.is_cancelled() || end.close_was_asked_for();
        match (&result, end.of_bearer()) {
            // An error if the bearer ended within an SDU, or if there was more to write
            // after a failed write.
            (
                Ok(())
                | Err(MuxError::Bearer(BearerError::EndOfStream | BearerError::ConnectionReset)),
                Some(how),
            ) => {
                if ended_by_us {
                    debug!(%addr, %how, "mux ended after this node closed the connection");
                } else {
                    // Peers come and go; one that stops within an SDU is worth counting.
                    let counted = result.is_err();
                    log_for_peer!(INFO, stranger = stranger, counted = counted, %addr, %how, lived_secs, "connection ended, not by this node");
                }
            }
            (Ok(()), None) => debug!(%addr, "mux exited cleanly"),
            (Err(e), _) => {
                log_for_peer!(WARN, stranger = stranger, %addr, error = %e, lived_secs, "mux exited with error");
            }
        }
        result
    })
}

/// [`supervise_mux`] for the tests of the log, which need the binary's log helper and so cannot
/// be in this file: the library has it too. `dialled`: whether our governor has the connection.
#[cfg(test)]
pub fn supervise_mux_for_test(
    addr: SocketAddr,
    mux: Mux<TcpBearer>,
    mux_cancel: CancellationToken,
    dialled: bool,
) -> JoinHandle<Result<(), MuxError>> {
    let (mux_ended, in_use) = (CancellationToken::new(), InUse::new(dialled));
    supervise_mux(addr, mux.end(), mux.run(), mux_cancel, mux_ended, in_use)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAGIC: u64 = 764_824_073;

    /// Let every task that can run do so. The runtime has one thread.
    async fn settle() {
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
    }

    /// A responder that counts its starts and then waits.
    fn counting_responder(starts: &Arc<std::sync::atomic::AtomicUsize>) -> ServerProtocolTaskFn {
        let starts = Arc::clone(starts);
        Arc::new(move |_channel, cancel: CancellationToken| {
            starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                cancel.cancelled().await;
                ServerProtocolOutcome::Cancelled
            }) as Pin<Box<dyn Future<Output = ServerProtocolOutcome> + Send>>
        })
    }

    /// Responders start when the peer first uses them. KeepAlive is
    /// `StartOnDemandAny` (cardano-diffusion 1.4.1.0 `NodeToNode.hs` L320): it
    /// starts with the first of any of them, and its 97 s limit counts from
    /// there, so a connection on which the peer runs nothing does not run into
    /// it.
    #[tokio::test]
    async fn responders_start_when_the_peer_first_uses_the_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (peer, conn) = tokio::join!(
            PeerConnection::connect(addr, MAGIC, false, false, None, None),
            async {
                let (stream, peer) = listener.accept().await.unwrap();
                PeerConnection::accept(stream, peer, MAGIC, false, false).await
            }
        );
        let (peer, mut conn) = (peer.unwrap(), conn.unwrap());
        let counts: [Arc<std::sync::atomic::AtomicUsize>; 5] = Default::default();
        let [cs, bf, tx, ka, ps] = counts.each_ref().map(counting_responder);
        conn.start_server_protocols(cs, bf, tx, ka, ps, None)
            .unwrap();
        let starts = || {
            counts
                .each_ref()
                .map(|n| n.load(std::sync::atomic::Ordering::SeqCst))
        };

        settle().await;
        assert_eq!(starts(), [0; 5], "started before the peer sent anything");

        let chainsync = peer.chainsync_client_channel.as_ref().unwrap();
        chainsync.send(vec![0x81, 0x00]).await.unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            while starts()[0] == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("chainsync starts");
        settle().await;
        assert_eq!(
            starts(),
            [1, 0, 0, 1, 0],
            "chainsync, blockfetch, txsubmission, keepalive, peersharing"
        );
    }

    /// A true TCP simultaneous open: one connection, two initiators. Each side reads
    /// the other's proposal, chooses from it and sends nothing more, and the
    /// mini-protocols then run in both directions. Both ends run what `connect` runs
    /// once TCP is up.
    #[tokio::test]
    async fn two_initiators_on_one_connection_complete_the_handshake() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (a, b) = tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
        let open = |stream: tokio::net::TcpStream| {
            let (local, remote) = (stream.local_addr().unwrap(), stream.peer_addr().unwrap());
            let bearer = TcpBearer::new(stream).unwrap();
            PeerConnection::open(bearer, remote, local, MAGIC, false, true)
        };
        let (a, b) = tokio::join!(open(a.unwrap()), open(b.unwrap().0));
        let (mut a, mut b) = (a.expect("one side"), b.expect("the other side"));
        assert_eq!(a.version, b.version);
        assert!(
            a.peer_sharing && b.peer_sharing,
            "both offered peer sharing"
        );

        let msg = vec![0x81, 0x00];
        for (from, to) in [
            (&a.chainsync_client_channel, &mut b.chainsync_server_channel),
            (&b.chainsync_client_channel, &mut a.chainsync_server_channel),
        ] {
            from.as_ref().unwrap().send(msg.clone()).await.unwrap();
            let got = to.as_mut().unwrap().recv().await.unwrap();
            assert_eq!(got[..], msg[..]);
        }
        settle().await;
        assert!(!a.mux_ended.is_cancelled() && !b.mux_ended.is_cancelled());
    }

    /// The same through `connect`, with a simultaneous open that the kernel makes: two
    /// sockets dial each other's bound address, and nothing listens at either. A SYN that
    /// comes before the other side has dialled is refused, so both dial until they cross.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn connect_completes_the_handshake_of_a_simultaneous_open() {
        let [a, b] = {
            // Held together, so that the two ports differ. Closed before the first dial.
            let bind = || std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            [bind(), bind()].map(|listener| listener.local_addr().unwrap())
        };
        let dial = |from: SocketAddr, to: SocketAddr| {
            tokio::spawn(async move {
                loop {
                    match PeerConnection::connect(to, MAGIC, false, false, None, Some(from)).await {
                        Ok(conn) => break conn,
                        // No connection yet. Any later failure is one of the handshake.
                        Err(PeerConnectionError::Connect(..)) => tokio::task::yield_now().await,
                        Err(e) => panic!("{from} to {to}: {e}"),
                    }
                }
            })
        };
        let both = async { tokio::join!(dial(a, b), dial(b, a)) };
        let (at_a, at_b) = tokio::time::timeout(Duration::from_secs(30), both)
            .await
            .expect("the two dials cross");
        let (at_a, at_b) = (at_a.expect("one side"), at_b.expect("the other side"));
        // One connection: each side is bound to the address that the other one dialled.
        assert_eq!((at_a.local_addr, at_a.addr), (a, b));
        assert_eq!((at_b.local_addr, at_b.addr), (b, a));
        assert_eq!(at_a.version, at_b.version);
    }

    /// A panic in the task of a responder closes the connection, for the peer too.
    /// Its end does not.
    #[tokio::test]
    async fn a_responder_task_that_panics_closes_the_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (peer, conn) = tokio::join!(
            PeerConnection::connect(addr, MAGIC, false, false, None, None),
            async {
                let (stream, peer) = listener.accept().await.unwrap();
                PeerConnection::accept(stream, peer, MAGIC, false, false).await
            }
        );
        let (peer, mut conn) = (peer.unwrap(), conn.unwrap());
        let ends: ServerProtocolTaskFn = Arc::new(|mut channel: MuxChannel, _| {
            Box::pin(async move {
                channel.recv().await.unwrap();
                ServerProtocolOutcome::ClientDone
            })
        });
        let panics: ServerProtocolTaskFn = Arc::new(|_, _| panic!("test: a responder's task"));
        let waits = counting_responder(&Arc::default());
        conn.start_server_protocols(ends, panics, waits.clone(), waits.clone(), waits, None)
            .unwrap();

        let chainsync = peer.chainsync_client_channel.as_ref().unwrap();
        chainsync.send(vec![0x81, 0x00]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        settle().await;
        assert!(conn.is_alive() && !conn.cancel.is_cancelled());

        let blockfetch = peer.blockfetch_client_channel.as_ref().unwrap();
        blockfetch.send(vec![0x81, 0x00]).await.unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            while conn.is_alive() || peer.is_alive() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the connection stays open");
        assert!(conn.cancel.is_cancelled());
    }

    /// #924: a failed inbound handshake must CLOSE the socket.
    ///
    /// The mux task owns the `TcpBearer`. Dropping its `JoinHandle` on the
    /// handshake-failure early return detaches the task rather than aborting
    /// it, so the socket stayed open for the process lifetime — an
    /// unauthenticated peer could hold one connection per malformed handshake.
    /// cardano-node closes the connection on every refused handshake; before
    /// this fix dugite closed none of them.
    ///
    /// The test drives the real `accept()` path with a peer that sends garbage
    /// instead of a handshake, then asserts the client side observes EOF.
    #[tokio::test]
    async fn failed_inbound_handshake_closes_the_socket() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (stream, peer) = listener.accept().await.unwrap();
            // Garbage payload => handshake fails => early return.
            PeerConnection::accept(stream, peer, 42, false, false).await
        });

        let mut client = tokio::net::TcpStream::connect(server_addr).await.unwrap();
        // Mux frame (ts=0, proto=0, len=8) carrying non-CBOR garbage.
        let payload: [u8; 8] = [0xde, 0xad, 0xbe, 0xef, 0xca, 0xfe, 0xba, 0xbe];
        let mut frame = vec![0u8, 0, 0, 0, 0, 0, 0, payload.len() as u8];
        frame.extend_from_slice(&payload);
        client.write_all(&frame).await.unwrap();

        let accept_result = server.await.unwrap();
        assert!(
            accept_result.is_err(),
            "garbage handshake must fail the accept"
        );

        // The peer must see EOF (read returns 0), not a connection left open.
        let mut buf = [0u8; 64];
        let eof = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match client.read(&mut buf).await {
                    Ok(0) => return true,  // clean close
                    Ok(_) => continue,     // refusal bytes, keep reading
                    Err(_) => return true, // reset also counts as closed
                }
            }
        })
        .await;

        assert!(
            matches!(eof, Ok(true)),
            "socket still open 5s after a failed handshake — the mux task was \
             detached instead of aborted (#924)"
        );
    }

    /// Verify PeerConnectionError Display formatting.
    #[test]
    fn error_display() {
        let addr: SocketAddr = "127.0.0.1:3001".parse().unwrap();

        let err = PeerConnectionError::ConnectTimeout(addr);
        assert!(err.to_string().contains("timeout"));
        assert!(err.to_string().contains("127.0.0.1:3001"));

        let err = PeerConnectionError::Handshake(
            addr,
            dugite_network::error::HandshakeError::DecodeError("version mismatch".into()),
        );
        assert!(err.to_string().contains("handshake"));
        assert!(err.to_string().contains("version mismatch"));

        let err = PeerConnectionError::ChannelUnavailable("chainsync");
        assert!(err.to_string().contains("chainsync"));
        assert!(err.to_string().contains("unavailable"));
    }

    /// The bound on a cancelled task is dugite's own (Haskell's `spsDeactivateTimeout` is
    /// `DEACTIVATE_TIMEOUT`).
    #[test]
    fn shutdown_timeout_matches_haskell() {
        assert_eq!(PROTOCOL_SHUTDOWN_TIMEOUT, Duration::from_secs(5));
    }

    #[test]
    fn default_connect_timeout() {
        assert_eq!(DEFAULT_CONNECT_TIMEOUT, Duration::from_secs(10));
    }

    /// The numbers `Cardano/Network/NodeToNode.hs` (cardano-diffusion 1.4.1.0) comes to, worked
    /// out by hand, for both directions of each mini-protocol.
    const HASKELL_INGRESS_LIMITS: [(u16, Direction, usize); 10] = [
        (PROTOCOL_N2N_CHAINSYNC, Direction::InitiatorDir, 464_640),
        (PROTOCOL_N2N_CHAINSYNC, Direction::ResponderDir, 72_141),
        (PROTOCOL_N2N_BLOCKFETCH, Direction::InitiatorDir, 23_083_962),
        (PROTOCOL_N2N_BLOCKFETCH, Direction::ResponderDir, 78_586),
        (PROTOCOL_N2N_TXSUBMISSION, Direction::InitiatorDir, 101_926),
        (PROTOCOL_N2N_TXSUBMISSION, Direction::ResponderDir, 722_084),
        (PROTOCOL_N2N_KEEPALIVE, Direction::InitiatorDir, 1_416),
        (PROTOCOL_N2N_KEEPALIVE, Direction::ResponderDir, 1_416),
        (PROTOCOL_N2N_PEERSHARING, Direction::InitiatorDir, 5_760),
        (PROTOCOL_N2N_PEERSHARING, Direction::ResponderDir, 1_584),
    ];

    /// The replies to a deeper pipeline than Haskell's still fit.
    #[test]
    fn the_chainsync_limit_follows_the_pipeline_depth() {
        assert_eq!(chainsync_replies_limit(1), 464_640);
        assert_eq!(chainsync_replies_limit(300), 464_640);
        assert_eq!(chainsync_replies_limit(3_000), 4_646_400);
        assert_eq!(chainsync_replies_limit(usize::MAX), usize::MAX);
    }

    /// A peer that sends what nobody reads may fill the queue to the limit, and is disconnected
    /// with the next byte: on every mini-protocol, whichever side opened the connection.
    #[tokio::test]
    async fn a_peer_that_overruns_an_ingress_queue_is_disconnected() {
        use dugite_network::mux::segment::{encode_header, SduHeader, HEADER_SIZE};
        use tokio::io::AsyncWriteExt;

        for (protocol, direction, limit) in HASKELL_INGRESS_LIMITS {
            for over in [0, 1] {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let (peer, accepted) =
                    tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
                let mut peer = peer.unwrap();
                let bearer = TcpBearer::new(accepted.unwrap().0).unwrap();
                let mut mux = Mux::new(bearer, true);
                let _unread = subscribe_n2n(&mut mux, protocol, direction);
                let running = tokio::spawn(mux.run());

                let mut rest = limit + over;
                while rest > 0 {
                    // Never leaves a rest that is too small for a header and a byte.
                    let sdu = if rest > 12_000 { 10_000 } else { rest };
                    let header = SduHeader {
                        timestamp: 0,
                        protocol_id: protocol,
                        direction: direction.flip(),
                        payload_length: u16::try_from(sdu - HEADER_SIZE).unwrap(),
                    };
                    let mut frame = encode_header(&header).to_vec();
                    frame.resize(sdu, 0);
                    peer.write_all(&frame).await.unwrap();
                    rest -= sdu;
                }
                // Fails if the connection is gone already.
                let _ = peer.shutdown().await;

                let ended = tokio::time::timeout(Duration::from_secs(20), running).await;
                let ended = ended.expect("the mux ends").unwrap();
                let case = format!("protocol {protocol} {direction:?}, {over} over {limit}");
                match (over, ended) {
                    (0, Ok(())) => {}
                    (
                        1,
                        Err(MuxError::IngressQueueOverrun {
                            protocol_id,
                            bytes,
                            limit: l,
                        }),
                    ) => {
                        assert_eq!(
                            (protocol_id, bytes, l),
                            (protocol, limit + 1, limit),
                            "{case}"
                        );
                    }
                    (_, other) => panic!("{case}: {other:?}"),
                }
            }
        }
    }

    /// All that a peer may have sent at our own request fits, whatever number of SDUs it takes,
    /// while nothing of it is read: the connection stays, and all of it can be read then.
    #[tokio::test]
    async fn a_full_window_that_is_not_read_does_not_end_the_connection() {
        use dugite_network::mux::segment::{encode_header, SduHeader};
        use tokio::io::AsyncWriteExt;

        /// A CBOR byte string that takes `len` bytes with its header.
        fn message(len: usize) -> Vec<u8> {
            let mut message = vec![0x5a];
            message.extend(u32::try_from(len - 5).unwrap().to_be_bytes());
            message.resize(len, 0);
            message
        }
        let headers = vec![1_400; 300];
        // Five replies with two ids each, and five with two txs each.
        let txs: Vec<usize> = [100, 2 * 65_540].repeat(5);
        // Two ranges of 2,000 blocks, 200 in each of two SDUs, with `MsgStartBatch` and
        // `MsgBatchDone` as five bytes: 4,404 SDUs.
        let mut range = vec![5];
        range.extend((0..2_000).map(|i| if i % 10 == 0 { 13_000 } else { 1_000 }));
        range.push(5);
        for (protocol, direction, window) in [
            (PROTOCOL_N2N_CHAINSYNC, Direction::InitiatorDir, headers),
            (PROTOCOL_N2N_TXSUBMISSION, Direction::ResponderDir, txs),
            (
                PROTOCOL_N2N_BLOCKFETCH,
                Direction::InitiatorDir,
                range.repeat(2),
            ),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (peer, accepted) =
                tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
            let mut peer = peer.unwrap();
            let mut mux = Mux::new(TcpBearer::new(accepted.unwrap().0).unwrap(), true);
            let mut unread = subscribe_n2n(&mut mux, protocol, direction);
            let running = tokio::spawn(mux.run());

            for len in &window {
                for payload in message(*len).chunks(12_288) {
                    let header = SduHeader {
                        timestamp: 0,
                        protocol_id: protocol,
                        direction: direction.flip(),
                        payload_length: u16::try_from(payload.len()).unwrap(),
                    };
                    let frame = [&encode_header(&header)[..], payload].concat();
                    peer.write_all(&frame).await.unwrap();
                }
            }
            peer.shutdown().await.unwrap();
            // It ends because the peer has ended it, not with an error.
            let ended = tokio::time::timeout(Duration::from_secs(20), running).await;
            ended.expect("the mux ends").unwrap().unwrap();
            for len in window {
                assert_eq!(unread.recv_at_most(len).await.unwrap().len(), len);
            }
        }
    }

    // ── warm→hot promotion race regression tests (#516) ─────────────────────
    //
    // Root cause: `MuxChannel` is single-use.  Once `start_hot_protocols`
    // moves the three client channels into their tasks, the `Option` fields are
    // `None`.  Any subsequent `start_hot_protocols` call (e.g. after a
    // governor-initiated Hot→Warm demotion followed by a PromoteToHot action)
    // fails with `ChannelUnavailable("chainsync")`, producing the churn loop
    // observed in the soak logs (#516).
    //
    // The fix is to close the TCP connection entirely on Hot→Warm demotion so
    // that the next PromoteToWarm creates a fresh `PeerConnection` (and fresh
    // channels).  These tests pin the channel-lifecycle invariants so a
    // regression in the fix path is caught immediately.

    /// Fresh connection: all hot client channels are present.
    #[tokio::test]
    async fn hot_channels_available_on_fresh_connection() {
        let addr: SocketAddr = "10.0.0.1:3001".parse().unwrap();
        let conn = PeerConnection::fake_with_hot_channels(addr);
        assert!(
            conn.has_hot_client_channels(),
            "fresh connection must have all hot client channels available"
        );
    }

    /// After `start_hot_protocols`, channels are consumed: subsequent call fails.
    ///
    /// This is the exact precondition that caused the churn loop in #516.
    /// Without the `demote_to_warm` fix, a Hot→Warm demotion left channels
    /// consumed, making the next `PromoteToHot` fail with ChannelUnavailable.
    #[tokio::test]
    async fn start_hot_protocols_consumes_channels_second_call_fails() {
        let addr: SocketAddr = "10.0.0.2:3001".parse().unwrap();
        let mut conn = PeerConnection::fake_with_hot_channels(addr);

        assert!(
            conn.has_hot_client_channels(),
            "channels must be Some before first promotion"
        );

        // Protocol task factories that immediately return without reading/writing.
        fn noop_fn() -> ProtocolTaskFn {
            Box::new(move |_ch, _cancel| Box::pin(async { ClientProtocolOutcome::Ended }))
        }

        // First promotion succeeds and consumes the channels.
        conn.start_hot_protocols(noop_fn(), noop_fn(), noop_fn())
            .expect("first start_hot_protocols must succeed");

        assert!(
            !conn.has_hot_client_channels(),
            "channels must be None after start_hot_protocols (they were moved into tasks)"
        );

        // Second promotion — simulates PromoteToHot on a demoted-but-not-reconnected
        // connection — must fail with ChannelUnavailable.
        let err = conn
            .start_hot_protocols(noop_fn(), noop_fn(), noop_fn())
            .expect_err("second start_hot_protocols must fail (channels already consumed)");

        assert!(
            matches!(err, PeerConnectionError::ChannelUnavailable("chainsync")),
            "expected ChannelUnavailable(\"chainsync\"), got: {err}"
        );

        // The error message must contain the string observed in the soak logs (#516).
        assert!(
            err.to_string()
                .contains("chainsync channel unavailable (already taken)"),
            "error Display must match the log string from #516: {err}"
        );
    }

    /// After `stop_hot_protocols`, channels remain `None` — confirming that
    /// stopping tasks does NOT restore channels and that reconnection is required.
    ///
    /// This pins the invariant that motivates the `demote_to_warm` fix:
    /// closing the TCP connection on Hot→Warm is necessary because there
    /// is no way to recover channels after the tasks have consumed them.
    #[tokio::test]
    async fn stop_hot_protocols_does_not_restore_channels() {
        let addr: SocketAddr = "10.0.0.3:3001".parse().unwrap();
        let mut conn = PeerConnection::fake_with_hot_channels(addr);

        fn noop_fn() -> ProtocolTaskFn {
            Box::new(move |_ch, _cancel| Box::pin(async { ClientProtocolOutcome::Ended }))
        }

        conn.start_hot_protocols(noop_fn(), noop_fn(), noop_fn())
            .expect("start_hot_protocols must succeed");

        // Wait for the no-op tasks to exit naturally.
        conn.stop_hot_protocols().await;

        assert!(
            !conn.has_hot_client_channels(),
            "channels must remain None after stop_hot_protocols — \
             stopping tasks does not restore consumed channels; \
             reconnection is the only recovery path"
        );
    }
}
