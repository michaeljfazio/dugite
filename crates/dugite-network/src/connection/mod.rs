//! The states of a connection, and the limit on how many one address may open in a minute.
//!
//! The connections themselves are managed in dugite-node (`node/connection_lifecycle.rs`).

pub mod state;
mod window;

pub use state::{ConnectionManagerCounters, ConnectionState, DataFlow, Provenance};
pub use window::NewConnectionLimit;
