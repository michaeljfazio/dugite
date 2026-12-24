//! Fuzz target for the ChainSync message decoders, those of node-to-node and node-to-client.
//!
//! Run with: cargo +nightly fuzz run fuzz_chainsync_msg -- -max_total_time=300

#![no_main]

use dugite_network::protocol::chainsync::{decode_message, decode_message_n2c};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = decode_message(data);
    let _ = decode_message_n2c(data);
});
