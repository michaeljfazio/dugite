//! TCP bearer implementation for N2N connections.
//!
//! SDU payload size: 12,288 bytes (matching Haskell `makeSocketBearer`).
//! Batch size: 131,072 bytes.
//! TCP_NODELAY=true (Nagle disabled — matching Haskell `configureSocket`).
//! SO_KEEPALIVE=true with 60s interval.

use socket2::{SockRef, Socket, TcpKeepalive};
use std::sync::Once;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use super::Bearer;
use crate::accept::LogLimit;
use crate::error::BearerError;

/// TCP SDU payload size (bytes). Matches Haskell's `SDUSize 12_288`.
///
/// Haskell's `BL.splitAt (fromIntegral sduSize) d` splits payload at
/// exactly this many bytes.  The 8-byte mux header is added separately.
pub const TCP_SDU_SIZE: usize = 12_288;

/// TCP write batch size (bytes). Matches Haskell's batch of 131,072.
pub const TCP_BATCH_SIZE: usize = 131_072;

/// TCP read buffer size. Matches Haskell's `readBufferSize`.
pub const TCP_READ_BUFFER_SIZE: usize = 131_072;

/// TCP keepalive interval — sends probes after this idle duration.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(60);

/// The binds of our dials that have failed since the last one that worked, for the log.
struct BindFailures(Option<LogLimit>);

impl BindFailures {
    /// The number of lines left out, if one is due: at the first failure, then once a minute.
    fn failed(&mut self) -> Option<u64> {
        self.0.get_or_insert_default().due()
    }

    /// A bind has worked. Whether the one before it failed.
    fn over(&mut self) -> bool {
        self.0.take().is_some()
    }
}

/// TCP bearer wrapping a tokio `TcpStream` with Cardano-specific socket options.
pub struct TcpBearer {
    stream: TcpStream,
}

impl TcpBearer {
    /// Create a new TCP bearer from an existing stream.
    ///
    /// Configures:
    /// - `TCP_NODELAY=true` (Nagle disabled — matching Haskell `configureSocket`)
    /// - `SO_KEEPALIVE=true` with 60s interval
    ///
    /// TCP_NODELAY is critical for Ouroboros mux correctness. The mux sends
    /// small SDUs (e.g., KeepAlive pings = 11 bytes) that must be delivered
    /// immediately. With Nagle's algorithm enabled, small packets are buffered
    /// waiting for ACKs, causing multi-second delays or deadlocks — especially
    /// on duplex connections where both sides send small packets simultaneously
    /// (Nagle + delayed ACK interaction).
    ///
    /// Haskell's `configureSocket` (ouroboros-network Snocket.hs) and
    /// `configureOutboundSocket` (ConnectionHandler.hs) both set NoDelay=1.
    pub fn new(stream: TcpStream) -> Result<Self, BearerError> {
        // Match Haskell cardano-node bearer configuration:
        // TCP_NODELAY=true (Nagle disabled — required for mux SDU delivery)
        // SO_KEEPALIVE with 60s interval
        //
        // Use socket2 for TCP option configuration, then convert back to tokio.
        let std_stream = stream.into_std().map_err(BearerError::Io)?;
        let socket = Socket::from(std_stream);

        socket.set_tcp_nodelay(true).map_err(BearerError::Io)?;

        // SO_RCVBUF / SO_SNDBUF — lift the single-stream BDP ceiling.
        //
        // A single TCP stream's throughput is bounded by `window / RTT`. Public
        // Cardano relays sit at 250–500 ms RTT, where the OS default receive
        // window (macOS `net.inet.tcp.recvspace` = 128 KiB, auto-tuning to
        // `autorcvbufmax` = 4 MiB but in practice settling near ~1 MiB) caps a
        // BlockFetch stream at ~1–3 MB/s. Once apply is no longer the bottleneck
        // (registry cache + Plutus pooling), this single-peer BDP cap — not CPU
        // — is the bulk-sync ceiling, and the bfcMaxConcurrencyBulkSync=1
        // single-fetcher means the other hot peers can't pick up the slack.
        //
        // Setting SO_RCVBUF explicitly bypasses conservative auto-tuning and
        // takes the window up to the OS hard cap (`kern.ipc.maxsockbuf`, 8 MiB
        // default on macOS) → ~20 MB/s at 400 ms RTT. Best-effort: the kernel
        // silently clamps to its max, and some platforms ignore it — never fatal.
        // Tunable via `DUGITE_TCP_BUFFER_BYTES`; for windows beyond the OS cap,
        // raise `kern.ipc.maxsockbuf` / `net.core.rmem_max` first.
        let buf_bytes: usize = std::env::var("DUGITE_TCP_BUFFER_BYTES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8 * 1024 * 1024);
        if buf_bytes > 0 {
            let _ = socket.set_recv_buffer_size(buf_bytes);
            let _ = socket.set_send_buffer_size(buf_bytes);
        }

        let keepalive = TcpKeepalive::new().with_time(KEEPALIVE_INTERVAL);
        socket
            .set_tcp_keepalive(&keepalive)
            .map_err(BearerError::Io)?;

        let std_stream: std::net::TcpStream = socket.into();
        std_stream.set_nonblocking(true).map_err(BearerError::Io)?;
        let stream = TcpStream::from_std(std_stream).map_err(BearerError::Io)?;

        Ok(Self { stream })
    }

    /// Connect to a remote address and return a configured bearer.
    pub async fn connect(addr: std::net::SocketAddr) -> Result<Self, BearerError> {
        let stream = TcpStream::connect(addr).await.map_err(BearerError::Io)?;
        Self::new(stream)
    }

    /// Local socket address (`(local_ip, local_port)`) of this bearer's stream.
    ///
    /// This is the source endpoint chosen by the OS (or by an explicit `bind`
    /// in `connect_from`). Together with the peer address it forms the
    /// `ConnectionId` used by the lifecycle manager to distinguish concurrent
    /// connections to the same remote — matching Haskell ouroboros-network's
    /// `ConnectionId { localAddress, remoteAddress }` keying.
    pub fn local_addr(&self) -> std::io::Result<std::net::SocketAddr> {
        self.stream.local_addr()
    }

    /// Set `SO_LINGER` 0, as cardano-node does on every N2N socket
    /// (ouroboros-network 2.1.1.0 `Socket.hs` L160-167).
    ///
    /// Both ends of an N2N connection are bound to listen addresses, so a
    /// socket left in TIME_WAIT would block the next connection between the
    /// same two nodes. The node sets it on accepted sockets itself.
    pub fn reset_on_close(&self) -> Result<(), BearerError> {
        SockRef::from(&self.stream)
            .set_linger(Some(Duration::ZERO))
            .map_err(BearerError::Io)
    }

    /// The source of a dial to `addr` by a node that listens on `listen`; `None` if the OS
    /// has to pick one, see [`Self::connect_from`].
    pub fn source_for(
        addr: std::net::SocketAddr,
        listen: std::net::SocketAddr,
    ) -> Option<std::net::SocketAddr> {
        let same_family = listen.is_ipv4() == addr.is_ipv4();
        let unreachable = listen.ip().is_loopback() && !addr.ip().is_loopback();
        (same_family && !unreachable).then_some(listen)
    }

    /// Connect to a remote address with the source port bound to `local_addr`.
    ///
    /// This is the duplex-pairing convention used by Haskell ouroboros-network
    /// (`Ouroboros.Network.Server2.Sock` `configureOutboundSocket`): outbound
    /// sockets bind their local port to the node's listen port using
    /// SO_REUSEADDR + SO_REUSEPORT, so a remote peer accepting our connection
    /// sees the source address `(our_ip, our_listen_port)`. When both peers
    /// already exchange a duplex connection in this form, neither needs to
    /// open a second outbound — preventing the "two TCP connections to one
    /// logical peer" race that breaks ChainSync ServerHasAgency timeouts.
    ///
    /// No failure of the bind or of the connect is a reason to dial again from an
    /// ephemeral port, be it that the remote does not listen yet or that it has just
    /// dialled us: the remote would take us for an unknown peer, whose blocks it does
    /// not fetch. The attempt fails, and the governor tries again, as in cardano-node
    /// (ouroboros-network 2.1.1.0 `ConnectionManager/Core.hs` L1451-1507, `Snocket.hs`
    /// L385).
    ///
    /// The source is left to the OS from the start, and that is logged, for:
    /// - an address of the other family than `local_addr`. cardano-node does not bind
    ///   either when it has no address of the family (`Core.hs` L1481-1489).
    /// - another host, when `local_addr` is a loopback address. cardano-node binds, and
    ///   can dial nobody. Ours is a deviation, for a node with `--host-addr 127.0.0.1`,
    ///   which would never sync otherwise (issue #608).
    pub async fn connect_from(
        addr: std::net::SocketAddr,
        local_addr: std::net::SocketAddr,
    ) -> Result<Self, BearerError> {
        let Some(local_addr) = Self::source_for(addr, local_addr) else {
            // Once each: the listen address stays the same as long as the node runs.
            static LOOPBACK: Once = Once::new();
            static OTHER_FAMILY: Once = Once::new();
            if local_addr.ip().is_loopback() {
                LOOPBACK.call_once(|| {
                    tracing::warn!(
                        listen = %local_addr,
                        %addr,
                        "The node listens on a loopback address, so it dials other hosts from a \
                         port that the system picks, and they take it for an unknown peer. To be \
                         known to them, it has to listen on an address that they reach (--host-addr)"
                    );
                });
            } else {
                OTHER_FAMILY.call_once(|| {
                    tracing::info!(
                        listen = %local_addr,
                        %addr,
                        "Peers of the other IP version than the listen address are dialled from a \
                         port that the system picks, and take this node for an unknown peer"
                    );
                });
            }
            return Self::connect(addr).await;
        };

        let socket = match local_addr {
            std::net::SocketAddr::V4(_) => tokio::net::TcpSocket::new_v4(),
            std::net::SocketAddr::V6(_) => tokio::net::TcpSocket::new_v6(),
        }
        .map_err(BearerError::Io)?;

        // SO_REUSEADDR allows binding to a port that already has a listener
        // on it; SO_REUSEPORT additionally allows two sockets on the same
        // (addr, port) — required when our N2N listener and our outbound
        // both bind to the same local port. Failure on either is non-fatal.
        let _ = socket.set_reuseaddr(true);
        #[cfg(unix)]
        let _ = socket.set_reuseport(true);

        // Before `bind`, so that no failure can leave the address pair in
        // TIME_WAIT: a remote that accepts and never answers the handshake
        // would otherwise block our redial for about 60 s. cardano-node's
        // `configureSocket` sets it here too (`ConnectionManager/Core.hs`
        // L1477).
        SockRef::from(&socket)
            .set_linger(Some(Duration::ZERO))
            .map_err(BearerError::Io)?;

        // Size the receive/send buffers BEFORE connect so the TCP window scale
        // factor is negotiated for the large window (see `new()` for the BDP
        // rationale). `new()` also sets them post-connect as a backstop for the
        // ephemeral-port fallback and the inbound-accept path.
        let buf_bytes: u32 = std::env::var("DUGITE_TCP_BUFFER_BYTES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8 * 1024 * 1024);
        if buf_bytes > 0 {
            let _ = socket.set_recv_buffer_size(buf_bytes);
            let _ = socket.set_send_buffer_size(buf_bytes);
        }

        // A bind that fails stops all our dials, and is not the fault of the peer that
        // each of them is counted against.
        static FAILURES: parking_lot::Mutex<BindFailures> =
            parking_lot::Mutex::new(BindFailures(None));
        if let Err(error) = socket.bind(local_addr) {
            if let Some(left_out) = FAILURES.lock().failed() {
                tracing::warn!(
                    source = %local_addr,
                    %error,
                    left_out,
                    "The node cannot dial its peers: the listen address cannot be the source of \
                     a connection. Does this host still have that address?"
                );
            }
            return Err(BearerError::Io(error));
        }
        if FAILURES.lock().over() {
            tracing::info!(source = %local_addr, "The node can dial from its listen address again");
        }
        Self::new(socket.connect(addr).await.map_err(BearerError::Io)?)
    }

    /// Consume this bearer and return the underlying `TcpStream`.
    pub fn into_stream(self) -> TcpStream {
        self.stream
    }
}

#[async_trait::async_trait]
impl Bearer for TcpBearer {
    async fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), BearerError> {
        self.stream
            .read_exact(buf)
            .await
            .map_err(BearerError::from)?;
        Ok(())
    }

    async fn write_all(&mut self, buf: &[u8]) -> Result<(), BearerError> {
        self.stream.write_all(buf).await.map_err(BearerError::from)
    }

    async fn flush(&mut self) -> Result<(), BearerError> {
        self.stream.flush().await.map_err(BearerError::from)
    }

    async fn close(&mut self) -> Result<(), BearerError> {
        self.stream.shutdown().await.map_err(BearerError::from)
    }

    fn sdu_size(&self) -> usize {
        TCP_SDU_SIZE
    }

    fn batch_size(&self) -> usize {
        TCP_BATCH_SIZE
    }

    fn split(
        self,
    ) -> (
        Box<dyn super::BearerReader + Send>,
        Box<dyn super::BearerWriter + Send>,
    ) {
        let (read_half, write_half) = self.stream.into_split();
        (
            Box::new(TcpBearerReader(BufReader::with_capacity(
                TCP_READ_BUFFER_SIZE,
                read_half,
            ))),
            Box::new(TcpBearerWriter(write_half)),
        )
    }
}

/// Read half of a split TCP bearer. Buffered: the mux reads a frame in three
/// parts, the first of one byte.
struct TcpBearerReader(BufReader<tokio::net::tcp::OwnedReadHalf>);

#[async_trait::async_trait]
impl super::BearerReader for TcpBearerReader {
    async fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), BearerError> {
        self.0.read_exact(buf).await.map_err(BearerError::from)?;
        Ok(())
    }
}

/// Write half of a split TCP bearer.
struct TcpBearerWriter(tokio::net::tcp::OwnedWriteHalf);

#[async_trait::async_trait]
impl super::BearerWriter for TcpBearerWriter {
    async fn write_all(&mut self, buf: &[u8]) -> Result<(), BearerError> {
        self.0.write_all(buf).await.map_err(BearerError::from)
    }
    async fn flush(&mut self) -> Result<(), BearerError> {
        self.0.flush().await.map_err(BearerError::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bearer::Bearer;

    // ─── Constant verification ───────────────────────────────────────────────

    #[test]
    fn sdu_size_matches_haskell() {
        // Haskell cardano-node uses SDUSize 12288 for TCP bearers.
        assert_eq!(TCP_SDU_SIZE, 12_288);
    }

    #[test]
    fn batch_size_matches_haskell() {
        // Haskell cardano-node uses a batch size of 131072 for TCP write coalescing.
        assert_eq!(TCP_BATCH_SIZE, 131_072);
    }

    #[test]
    fn read_buffer_size_matches_haskell() {
        // Haskell's readBufferSize = 131072.
        assert_eq!(TCP_READ_BUFFER_SIZE, 131_072);
    }

    // ─── Connection lifecycle tests ──────────────────────────────────────────

    #[tokio::test]
    async fn connect_and_read_write() {
        // Create a TCP listener, connect a bearer, and verify data exchange.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            // Echo back whatever we read.
            let mut buf = [0u8; 5];
            tokio::io::AsyncReadExt::read_exact(&mut stream, &mut buf)
                .await
                .unwrap();
            tokio::io::AsyncWriteExt::write_all(&mut stream, &buf)
                .await
                .unwrap();
        });

        let mut bearer = TcpBearer::connect(addr).await.unwrap();

        // Verify SDU/batch sizes.
        assert_eq!(bearer.sdu_size(), TCP_SDU_SIZE);
        assert_eq!(bearer.batch_size(), TCP_BATCH_SIZE);

        // Write and read back.
        bearer.write_all(b"hello").await.unwrap();
        bearer.flush().await.unwrap();

        let mut buf = [0u8; 5];
        bearer.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello");

        bearer.close().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn bearer_split_concurrent_io() {
        // Verify that split() produces independent read and write halves
        // that can operate concurrently.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4];
            tokio::io::AsyncReadExt::read_exact(&mut stream, &mut buf)
                .await
                .unwrap();
            tokio::io::AsyncWriteExt::write_all(&mut stream, &buf)
                .await
                .unwrap();
        });

        let bearer = TcpBearer::connect(addr).await.unwrap();
        let (mut reader, mut writer) = bearer.split();

        // Write from one half, read from the other.
        writer.write_all(b"test").await.unwrap();
        writer.flush().await.unwrap();

        let mut buf = [0u8; 4];
        reader.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"test");

        server.await.unwrap();
    }

    #[tokio::test]
    async fn read_on_closed_connection_returns_error() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            // Close immediately.
            drop(stream);
        });

        let mut bearer = TcpBearer::connect(addr).await.unwrap();
        // Give the server time to close.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let mut buf = [0u8; 1];
        let result = bearer.read_exact(&mut buf).await;
        assert!(result.is_err(), "read on closed connection should fail");

        server.await.unwrap();
    }

    #[tokio::test]
    async fn new_configures_socket_options() {
        // Verify TcpBearer::new succeeds and configures the stream properly.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let _server = tokio::spawn(async move {
            let _ = listener.accept().await;
        });

        let stream = TcpStream::connect(addr).await.unwrap();
        let bearer = TcpBearer::new(stream);
        assert!(bearer.is_ok(), "TcpBearer::new should succeed");
    }

    /// `connect_from` with a same-family loopback source must succeed and
    /// produce a connected bearer.  This is the happy-path duplex-pairing
    /// scenario when both ends are on the same host.
    #[tokio::test]
    async fn connect_from_same_loopback_succeeds() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let _server = tokio::spawn(async move {
            let _ = listener.accept().await;
        });

        // Bind source to ephemeral on the loopback interface (port 0).
        let local: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
        let bearer = TcpBearer::connect_from(addr, local).await;
        assert!(
            bearer.is_ok(),
            "connect_from(127.0.0.1→127.0.0.1) must succeed: {:?}",
            bearer.err()
        );
    }

    /// A bound socket resets on close from the start, as cardano-node's
    /// `configureSocket` runs before `bind` (`ConnectionManager/Core.hs`
    /// L1477). Asserted on the option itself: a default Linux redials over a
    /// TIME_WAIT pair, so there only this catches a missing option.
    #[tokio::test]
    async fn connect_from_resets_on_close_before_any_handshake() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let bearer = TcpBearer::connect_from(addr, "127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        assert_eq!(
            SockRef::from(&bearer.stream).linger().unwrap(),
            Some(Duration::ZERO)
        );
    }

    /// A remote that refuses us and begins to listen at that moment is not dialled again from
    /// an ephemeral port: it would take us for an unknown peer.
    ///
    /// Somebody else on this host can take the port meanwhile. Such a try says nothing, and
    /// another port is tried.
    #[tokio::test]
    async fn a_refused_connect_is_not_repeated_from_an_ephemeral_port() {
        for _ in 0..10 {
            // Nobody has the port, so connections to it are refused. If a socket were bound to
            // it that does not listen, macOS would not answer, and send the SYN again later.
            let remote = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = remote.local_addr().unwrap();
            drop(remote);

            let dial = TcpBearer::connect_from(addr, "127.0.0.1:0".parse().unwrap());
            tokio::pin!(dial);
            // Sent in here; the dial sees the answer when it is polled again.
            let first = futures::poll!(dial.as_mut());
            assert!(first.is_pending(), "the answer is not seen yet");
            // A connect that is sent after it and has been refused shows that it was answered too.
            match std::net::TcpStream::connect(addr) {
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {}
                other => {
                    eprintln!("{addr} was taken by somebody else before the dial: {other:?}");
                    continue;
                }
            }
            let listener = match std::net::TcpListener::bind(addr) {
                Ok(listener) => listener,
                Err(e) => {
                    eprintln!("{addr} was taken by somebody else after the dial: {e}");
                    continue;
                }
            };

            let bearer = match dial.await {
                Err(BearerError::Io(e)) => {
                    assert_eq!(e.kind(), std::io::ErrorKind::ConnectionRefused);
                    return;
                }
                Err(e) => panic!("{e}"),
                Ok(bearer) => bearer,
            };
            // Connected, but to whom? Only a connection to our listener is a second dial.
            let from = bearer.local_addr().unwrap();
            listener.set_nonblocking(true).unwrap();
            // The listener may see it a moment later than the dial.
            for _ in 0..100 {
                while let Ok((_, peer)) = listener.accept() {
                    assert_ne!(peer, from, "dialled again, after the refusal");
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            eprintln!("{addr} was taken by somebody else during the dial from {from}");
        }
        panic!("somebody else took each of the ports: nothing has been tested");
    }

    /// A second connection between the same two addresses is refused, not
    /// opened from an ephemeral port.
    #[tokio::test]
    async fn connect_from_does_not_duplicate_an_existing_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let first = TcpBearer::connect_from(addr, "127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let _accepted = listener.accept().await.unwrap();
        // The first socket allows its port to be shared, as every bound one does.
        let local = first.local_addr().unwrap();
        assert!(TcpBearer::connect_from(addr, local).await.is_err());
    }

    #[test]
    fn a_dial_has_the_listen_address_as_its_source_where_that_can_be() {
        for (listen, to, bound) in [
            ("0.0.0.0:3001", "192.0.2.1:3001", true),
            ("198.51.100.7:3001", "192.0.2.1:3001", true),
            ("127.0.0.1:3001", "127.0.0.1:3002", true),
            ("[::]:3001", "[2001:db8::1]:3001", true),
            ("127.0.0.1:3001", "192.0.2.1:3001", false),
            ("[::1]:3001", "[2001:db8::1]:3001", false),
            ("0.0.0.0:3001", "[2001:db8::1]:3001", false),
            ("[::]:3001", "192.0.2.1:3001", false),
        ] {
            let listen = listen.parse().unwrap();
            let source = TcpBearer::source_for(to.parse().unwrap(), listen);
            assert_eq!(source, bound.then_some(listen), "{listen} to {to}");
        }
    }

    #[test]
    fn a_bind_that_fails_is_logged_at_first_and_then_once_a_minute_until_it_works() {
        let mut failures = BindFailures(None);
        assert!(!failures.over(), "nothing had failed");
        assert_eq!(failures.failed(), Some(0), "the first failure");
        assert_eq!(failures.failed(), None, "within the minute");
        failures.0.as_mut().unwrap().a_minute_passes();
        assert_eq!(failures.failed(), Some(1), "a minute later");
        assert!(failures.over(), "it works again");
        assert!(!failures.over(), "said already");
        assert_eq!(
            failures.failed(),
            Some(0),
            "the next failure is a first one"
        );
    }

    /// A listen address that the host does not have (any more) is no reason for an ephemeral
    /// port either.
    #[tokio::test]
    async fn a_failed_bind_fails_the_dial() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // 240.0.0.1 is reserved, and no host has it.
        let not_ours = "240.0.0.1:0".parse().unwrap();
        match TcpBearer::connect_from(addr, not_ours).await {
            Err(BearerError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::AddrNotAvailable),
            Err(e) => panic!("{e}"),
            Ok(bearer) => panic!("connected from {}", bearer.local_addr().unwrap()),
        }
    }

    /// A listen address of the other family is no source for the destination.
    #[tokio::test]
    async fn connect_from_the_other_family_falls_back_to_ephemeral() {
        // Listener on the default loopback (127.0.0.1).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let _server = tokio::spawn(async move {
            let _ = listener.accept().await;
        });

        let v6_local: std::net::SocketAddr = "[::]:0".parse().unwrap();
        let bearer = TcpBearer::connect_from(addr, v6_local).await;
        assert!(
            bearer.is_ok(),
            "connect_from must fall back to ephemeral source: {:?}",
            bearer.err()
        );
    }

    #[tokio::test]
    async fn into_stream_returns_underlying_stream() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let _server = tokio::spawn(async move {
            let _ = listener.accept().await;
        });

        let bearer = TcpBearer::connect(addr).await.unwrap();
        let stream = bearer.into_stream();
        // Verify the stream is valid by checking peer addr.
        assert_eq!(stream.peer_addr().unwrap(), addr);
    }
}
