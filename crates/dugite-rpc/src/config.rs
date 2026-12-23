//! Static configuration for the RPC server.
//!
//! Constructed by `dugite-node` from `NodeConfig.Rpc` (JSON) + CLI flags and
//! passed to [`RpcServer::start`](crate::server::RpcServer::start). This crate
//! never reads files directly — the host owns config parsing.

use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

/// Default gRPC listen port — matches the de-facto utxorpc convention
/// used by Dolos, Demeter, and others. Override per-deployment via JSON
/// `Rpc.Port` or `--rpc-port`.
pub const DEFAULT_RPC_PORT: u16 = 50051;

/// Default per-stream buffer size (events). A slow client whose receiver
/// falls behind by more than this drops with `RESOURCE_EXHAUSTED`.
pub const DEFAULT_STREAM_BUFFER: usize = 256;

/// Default cap on the number of concurrent streams a single connection
/// can drive. Mirrors tonic's HTTP/2 default safety floor.
pub const DEFAULT_MAX_CONCURRENT_STREAMS: u32 = 64;

/// Default cap on the open connections. Each is a file descriptor, which the node
/// also needs for its own files.
pub const DEFAULT_MAX_CONNECTIONS: u32 = 64;

/// Default cap on the open connections from one address, so that one host does not
/// take all of them.
pub const DEFAULT_MAX_CONNECTIONS_PER_ADDRESS: u32 = 16;

/// Top-level RPC server configuration.
///
/// All fields have explicit defaults via [`Default`] so callers only set
/// what they care about. `bind` + `port` are mandatory in practice but
/// [`Default`] supplies `127.0.0.1:50051` for tests / dev.
#[derive(Debug, Clone)]
pub struct RpcConfig {
    /// IP address to bind. `127.0.0.1` for loopback-only (the safe default
    /// for an unauthenticated TCP gRPC endpoint).
    pub bind: IpAddr,
    /// TCP port to listen on.
    pub port: u16,
    /// Per-stream buffer size (events). Slow consumers exceeding this are
    /// dropped with `RESOURCE_EXHAUSTED`. See [`DEFAULT_STREAM_BUFFER`].
    pub stream_buffer: usize,
    /// Maximum concurrent HTTP/2 streams per connection. See
    /// [`DEFAULT_MAX_CONCURRENT_STREAMS`].
    pub max_concurrent_streams: u32,
    /// Open connections, all together. One more is closed at once.
    pub max_connections: u32,
    /// Open connections from one address. One more is closed at once.
    pub max_connections_per_address: u32,
    /// Not in the node's configuration file.
    pub timeouts: ConnectionTimeouts,
    /// Expose the gRPC reflection service (`grpc.reflection.v1.ServerReflection`)
    /// so `grpcurl -plaintext :port list` works without a schema bundle.
    pub reflection_enabled: bool,
    /// Accept gRPC-Web traffic (HTTP/1.1). Off by default — opt in for
    /// browser dApps; the HTTP/1.1 accept loop costs a small amount of
    /// per-connection bookkeeping when enabled.
    pub web_enabled: bool,
    /// Expose the `v1alpha` services in addition to `v1beta`. Enabled by
    /// default during the upstream-stabilisation cycle; operators can
    /// pre-disable to test that their clients have migrated.
    pub alpha_enabled: bool,
    /// Optional TLS termination — if `None`, plaintext gRPC. For mTLS or
    /// production deployments, prefer Envoy / a sidecar.
    pub tls: Option<RpcTlsConfig>,
}

impl Default for RpcConfig {
    fn default() -> Self {
        Self {
            bind: IpAddr::from([127, 0, 0, 1]),
            port: DEFAULT_RPC_PORT,
            stream_buffer: DEFAULT_STREAM_BUFFER,
            max_concurrent_streams: DEFAULT_MAX_CONCURRENT_STREAMS,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            max_connections_per_address: DEFAULT_MAX_CONNECTIONS_PER_ADDRESS,
            timeouts: ConnectionTimeouts::default(),
            reflection_enabled: true,
            web_enabled: false,
            alpha_enabled: true,
            tls: None,
        }
    }
}

/// After what time a connection whose client does nothing loses its place.
#[derive(Debug, Clone, Copy)]
pub struct ConnectionTimeouts {
    /// From the accept to the end of the TLS handshake and of the client's HTTP/2
    /// preface, or the first 24 bytes with HTTP/1.1. For the rest of an HTTP/1.1
    /// request's headers, and for the next request, hyper gives 30 seconds.
    pub handshake: Duration,
    /// After nothing was received for this long, an HTTP/2 client gets a ping, and an HTTP/1.1
    /// client a TCP keep-alive probe.
    pub keep_alive_interval: Duration,
    /// The time an HTTP/2 client has to answer the ping.
    pub keep_alive_timeout: Duration,
}

impl Default for ConnectionTimeouts {
    fn default() -> Self {
        Self {
            handshake: Duration::from_secs(10),
            keep_alive_interval: Duration::from_secs(60),
            keep_alive_timeout: Duration::from_secs(20),
        }
    }
}

/// Optional TLS configuration. Plain PEM-encoded cert/key on disk; no
/// hot-reload in v1 — config changes require a node restart.
#[derive(Debug, Clone)]
pub struct RpcTlsConfig {
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    /// The default MUST bind loopback only — an unauthenticated TCP gRPC
    /// endpoint silently defaulting to `0.0.0.0` would be a security
    /// regression for every deployment that omits `Rpc.Bind`.
    #[test]
    fn default_binds_loopback_only() {
        let c = RpcConfig::default();
        assert_eq!(c.bind, IpAddr::V4(Ipv4Addr::LOCALHOST));
    }

    /// Defaults must track the documented constants — a drift here changes
    /// behaviour for every host that relies on `..Default::default()`.
    #[test]
    fn defaults_match_documented_constants() {
        let c = RpcConfig::default();
        assert_eq!(c.port, DEFAULT_RPC_PORT);
        assert_eq!(c.stream_buffer, DEFAULT_STREAM_BUFFER);
        assert_eq!(c.max_concurrent_streams, DEFAULT_MAX_CONCURRENT_STREAMS);
        assert_eq!(c.max_connections, 64);
        assert_eq!(c.max_connections_per_address, 16);
        assert!(c.reflection_enabled, "reflection is on by default");
        assert!(!c.web_enabled, "gRPC-Web is opt-in");
        assert!(c.alpha_enabled, "v1alpha exposed during stabilisation");
        assert!(c.tls.is_none(), "plaintext unless explicitly configured");
    }
}
