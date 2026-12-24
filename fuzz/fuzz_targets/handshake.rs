//! Fuzz target for the node-to-node and node-to-client handshake.
//!
//! The handshake is the first protocol on every connection, before the peer has said who it
//! is. The input is the message of the peer. It goes to the functions the node runs: both
//! servers (`MsgProposeVersions`), both clients and both version queries
//! (`MsgAcceptVersion`, `MsgRefuse`, `MsgQueryReply`). See `dugite_fuzz::handshake`.
//!
//! `fuzz_propose_versions` runs the decoder of the servers alone. It gets to terms that nest
//! deeper than the 64 levels the mux channel lets through.
//!
//! Run with: cargo +nightly fuzz run fuzz_handshake -- -max_total_time=300

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    dugite_fuzz::handshake::check_handshake(data);
});
