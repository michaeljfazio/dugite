//! The `DiffusionMode` setting. In a file of its own without `crate::` references: the fuzz
//! target of the topology compiles it beside `topology.rs`.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Diffusion mode — controls whether the node accepts inbound N2N connections.
///
/// Matches cardano-node's `DiffusionMode` config field:
/// - `InitiatorAndResponder` (default): full P2P mode — opens listening port
///   and accepts inbound connections.
/// - `InitiatorOnly`: node only makes outbound connections, never listens for
///   inbound.  Advertises `initiator_only = true` in the N2N handshake so
///   remote peers do not attempt reverse connections.  For a node that only
///   follows the chain, never for a block producer: relays cannot fetch its
///   blocks (see `node::forging_control::warn_if_initiator_only`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiffusionMode {
    /// Only initiate outbound connections (a node that only follows the chain).
    InitiatorOnly,
    /// Both initiate outbound and accept inbound connections (relay, block producer).
    #[default]
    InitiatorAndResponder,
}

impl fmt::Display for DiffusionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InitiatorOnly => write!(f, "InitiatorOnly"),
            Self::InitiatorAndResponder => write!(f, "InitiatorAndResponder"),
        }
    }
}
