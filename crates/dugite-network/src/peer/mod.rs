//! Peer management — lifecycle, reputation, discovery, and selection.
//!
//! ## Architecture
//! - [`manager`] — PeerManager: peer state, EWMA latency, failures
//! - [`governor`] — Governor: target-driven promotion/demotion decisions
//! - [`discovery`] — DNS, ledger-based, and peer sharing discovery
//! - [`metrics`] — who delivers headers and blocks first
//! - [`selection`] — which peers a decision takes: cardano-node's pick policies

pub mod discovery;
pub mod governor;
pub mod manager;
pub mod metrics;
pub mod selection;

pub use governor::{Governor, GovernorConfig, PeerTargets};
pub use manager::{PeerInfo, PeerManager, PeerState};
pub use metrics::PeerMetrics;
