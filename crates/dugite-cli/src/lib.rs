//! Library surface of `dugite-cli`, exposed for fuzzing (issue #975).
//!
//! `dugite-cli` was a binary-only crate, so nothing outside it could reach the
//! key-material parsers, and those parse untrusted, user-supplied text with a
//! defect history: until #935 a heuristic ate the first byte of every raw key
//! that starts with `0x40..=0x5f`, without an error.
//!
//! The binary owns the full `mod commands;` tree and compiles it as a separate
//! unit, matching the pattern `dugite-node`'s lib target already uses.

// The binary uses the rest of the module.
#[allow(dead_code)]
#[path = "commands/key_file.rs"]
mod key_file;

/// The parsers that `fuzz_cli_envelope` runs.
pub mod fuzzing {
    use super::key_file;
    use anyhow::Result;

    /// The text of a key file: its type, one of `accepted`, and the key.
    pub fn parse_key_file(text: &str, accepted: &[&str]) -> Result<(String, Vec<u8>)> {
        key_file::parse_key(text, accepted)
    }

    /// A `STRING` option that takes a stake verification key.
    pub fn parse_stake_key(text: &str) -> Result<[u8; 32]> {
        key_file::STAKE.parse(text)
    }

    /// A `STRING` option that takes a pool id.
    pub fn parse_pool_id(text: &str) -> Result<Vec<u8>> {
        key_file::parse_hash28(text, Some("pool"), "--stake-pool-id")
    }
}
