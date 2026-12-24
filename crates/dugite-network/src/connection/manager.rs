//! ConnectionManager — core lifecycle manager for all peer connections.
//!
//! Manages:
//! - The limit of new inbound connections of one address in a minute
//! - Outbound TCP connection establishment
//! - N2C Unix socket listener
//! - Connection deduplication and simultaneous open detection
//! - The limit of outbound connections

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tracing::warn;

use super::handler::ConnectionHandler;
use super::state::{ConnectionState, DataFlow, Provenance};

/// Duration of the per-IP rate-limit sliding window.
///
/// Connections from the same IP address are counted within this window.
/// Connections accepted more than `PER_IP_WINDOW` ago are not counted.
const PER_IP_WINDOW: Duration = Duration::from_secs(60);

/// Per-IP connection window entry.
struct IpWindowEntry {
    /// Timestamps of accepted connections from this IP within the window.
    timestamps: Vec<Instant>,
}

/// Connection manager configuration.
#[derive(Debug, Clone)]
pub struct ConnectionManagerConfig {
    /// Maximum outbound connections.
    pub max_outbound: usize,
    /// Maximum connection attempts per IP per minute.
    pub per_ip_rate_limit: usize,
    /// Network magic for handshake validation.
    pub network_magic: u64,
    /// Whether to enable peer sharing.
    pub peer_sharing: bool,
}

impl Default for ConnectionManagerConfig {
    fn default() -> Self {
        Self {
            max_outbound: 20,
            per_ip_rate_limit: 5,
            network_magic: 2, // Preview testnet
            peer_sharing: true,
        }
    }
}

/// Tracks a single connection's state and handler.
struct ConnectionEntry {
    /// Current connection state.
    state: ConnectionState,
    /// Protocol handler for this connection (used by connection orchestration).
    #[allow(dead_code)]
    handler: ConnectionHandler,
}

/// ConnectionManager — central lifecycle manager for all connections.
pub struct ConnectionManager {
    /// Configuration.
    config: ConnectionManagerConfig,
    /// Active connections, keyed by peer address.
    connections: Arc<Mutex<HashMap<SocketAddr, ConnectionEntry>>>,
    /// Per-IP sliding-window counters for inbound rate limiting (G1, #547).
    ///
    /// Keyed by the remote IP address.  Each entry holds a `Vec<Instant>` of
    /// recent connection timestamps; entries older than `PER_IP_WINDOW` are
    /// pruned on access so the Vec stays bounded to `per_ip_rate_limit` entries.
    ip_window: Arc<Mutex<HashMap<IpAddr, IpWindowEntry>>>,
}

impl ConnectionManager {
    /// Create a new connection manager.
    pub fn new(config: ConnectionManagerConfig) -> Self {
        Self {
            config,
            connections: Arc::new(Mutex::new(HashMap::new())),
            ip_window: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Check whether a new inbound connection from `ip` is permitted under the
    /// per-IP rate limit.
    ///
    /// Returns `true` if the connection is within the rate limit and the new
    /// connection timestamp has been recorded.  Returns `false` if the IP has
    /// exceeded `per_ip_rate_limit` connections within `PER_IP_WINDOW` — the
    /// caller should drop the stream without spawning any task.
    ///
    /// This is the G1 per-IP gate that was previously defined in config but
    /// never enforced.  The accept loop in `dugite-node` calls this method
    /// immediately after TCP accept, before spawning any task.
    pub async fn check_and_record_inbound_ip(&self, ip: IpAddr) -> bool {
        let limit = self.config.per_ip_rate_limit;
        if limit == 0 {
            // Rate limiting disabled.
            return true;
        }

        let mut table = self.ip_window.lock().await;
        let now = Instant::now();
        let entry = table.entry(ip).or_insert_with(|| IpWindowEntry {
            timestamps: Vec::new(),
        });

        // Prune timestamps older than the window.
        entry
            .timestamps
            .retain(|t| now.duration_since(*t) < PER_IP_WINDOW);

        if entry.timestamps.len() >= limit {
            warn!(
                %ip,
                count = entry.timestamps.len(),
                limit,
                window_secs = PER_IP_WINDOW.as_secs(),
                "G1: per-IP inbound rate limit exceeded, dropping connection"
            );
            return false;
        }

        entry.timestamps.push(now);
        true
    }

    /// Reserve an outbound connection slot.
    ///
    /// Returns `Ok(())` if a slot is available, `Err` if max_outbound reached
    /// or a connection to this peer already exists.
    pub async fn reserve_outbound(
        &self,
        addr: SocketAddr,
    ) -> Result<(), crate::error::ConnectionError> {
        let mut conns = self.connections.lock().await;

        // Check for existing connection
        if conns.contains_key(&addr) {
            return Err(crate::error::ConnectionError::SimultaneousOpenConflict);
        }

        // Check outbound limit
        let outbound_count = conns
            .values()
            .filter(|e| {
                matches!(
                    e.state,
                    ConnectionState::ReservedOutbound
                        | ConnectionState::OutboundIdle(_)
                        | ConnectionState::OutboundUni
                        | ConnectionState::OutboundDup
                        | ConnectionState::UnnegotiatedConn(Provenance::Outbound)
                        | ConnectionState::DuplexConn
                )
            })
            .count();

        if outbound_count >= self.config.max_outbound {
            return Err(crate::error::ConnectionError::MaxConnectionsReached);
        }

        conns.insert(
            addr,
            ConnectionEntry {
                state: ConnectionState::ReservedOutbound,
                handler: ConnectionHandler::new(),
            },
        );

        Ok(())
    }

    /// Record that an outbound connection completed handshake.
    pub async fn outbound_connected(&self, addr: SocketAddr, duplex: bool) {
        let mut conns = self.connections.lock().await;
        if let Some(entry) = conns.get_mut(&addr) {
            entry.state = ConnectionState::OutboundIdle(if duplex {
                DataFlow::Duplex
            } else {
                DataFlow::Unidirectional
            });
        }
    }

    /// Get current connection count.
    pub async fn connection_count(&self) -> usize {
        self.connections.lock().await.len()
    }

    /// Get all connected peer addresses.
    pub async fn connected_peers(&self) -> Vec<SocketAddr> {
        self.connections.lock().await.keys().copied().collect()
    }

    /// Get the configuration.
    pub fn config(&self) -> &ConnectionManagerConfig {
        &self.config
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    fn test_addr(port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4)), port)
    }

    #[tokio::test]
    async fn reserve_and_connect_outbound() {
        let cm = ConnectionManager::new(ConnectionManagerConfig::default());

        cm.reserve_outbound(test_addr(3001)).await.unwrap();
        assert_eq!(cm.connection_count().await, 1);

        cm.outbound_connected(test_addr(3001), true).await;
        assert_eq!(cm.connection_count().await, 1);
    }

    #[tokio::test]
    async fn rejects_duplicate_outbound() {
        let cm = ConnectionManager::new(ConnectionManagerConfig::default());

        cm.reserve_outbound(test_addr(3001)).await.unwrap();
        let result = cm.reserve_outbound(test_addr(3001)).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn respects_outbound_limit() {
        let config = ConnectionManagerConfig {
            max_outbound: 2,
            ..Default::default()
        };
        let cm = ConnectionManager::new(config);

        cm.reserve_outbound(test_addr(3001)).await.unwrap();
        cm.reserve_outbound(test_addr(3002)).await.unwrap();

        let result = cm.reserve_outbound(test_addr(3003)).await;
        assert!(result.is_err());
    }

    // ── G1: per-IP rate limit tests ─────────────────────────────────────────

    fn test_ip(last_octet: u8) -> IpAddr {
        use std::net::Ipv4Addr;
        IpAddr::V4(Ipv4Addr::new(1, 2, 3, last_octet))
    }

    /// The first `per_ip_rate_limit` connections from one IP are accepted;
    /// the next is rejected.
    #[tokio::test]
    async fn per_ip_rate_limit_enforced() {
        let config = ConnectionManagerConfig {
            per_ip_rate_limit: 3,
            ..Default::default()
        };
        let cm = ConnectionManager::new(config);
        let ip = test_ip(10);

        // First 3 connections: accepted
        for _ in 0..3 {
            assert!(
                cm.check_and_record_inbound_ip(ip).await,
                "connection within limit should be accepted"
            );
        }

        // 4th connection: rejected
        assert!(
            !cm.check_and_record_inbound_ip(ip).await,
            "connection exceeding limit should be rejected"
        );
    }

    /// A different IP is not affected by another IP's rate limit.
    #[tokio::test]
    async fn per_ip_rate_limit_per_source_independent() {
        let config = ConnectionManagerConfig {
            per_ip_rate_limit: 2,
            ..Default::default()
        };
        let cm = ConnectionManager::new(config);
        let ip_a = test_ip(1);
        let ip_b = test_ip(2);

        // Exhaust ip_a's limit
        cm.check_and_record_inbound_ip(ip_a).await;
        cm.check_and_record_inbound_ip(ip_a).await;
        assert!(
            !cm.check_and_record_inbound_ip(ip_a).await,
            "ip_a exhausted"
        );

        // ip_b is still within its own limit
        assert!(
            cm.check_and_record_inbound_ip(ip_b).await,
            "ip_b should not be affected by ip_a's limit"
        );
    }

    /// When per_ip_rate_limit = 0, rate limiting is disabled and every
    /// connection is accepted regardless of source IP.
    #[tokio::test]
    async fn per_ip_rate_limit_zero_disables() {
        let config = ConnectionManagerConfig {
            per_ip_rate_limit: 0,
            ..Default::default()
        };
        let cm = ConnectionManager::new(config);
        let ip = test_ip(42);

        for _ in 0..100 {
            assert!(
                cm.check_and_record_inbound_ip(ip).await,
                "all connections should be accepted when rate limit is disabled"
            );
        }
    }
}
