//! Fuzz target for handshake `MsgProposeVersions` decoding.
//!
//! Runs the node-to-node and the node-to-client decoder of the handshake server
//! over the bytes of an unauthenticated peer.
//!
//! A-003 (security audit 2026-05-19): the version map can claim 2^63 entries. The
//! decoder must end with the message, whose length the server limits to 5760
//! bytes. A loop over the claimed length is a timeout here.
//!
//! Version data that does not decode is quoted in the refusal as Haskell shows the CBOR
//! term (`handshake/term.rs`). The seeds reach that code: each of the kinds of term, the
//! deepest and the widest one. The text is checked to stay within its bound.
//!
//! Run with: cargo +nightly fuzz run fuzz_propose_versions -- -max_total_time=300
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    dugite_network::handshake::fuzz_propose_versions(data);
});
