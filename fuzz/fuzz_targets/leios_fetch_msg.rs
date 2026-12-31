//! Fuzz target for the decoder of LeiosFetch, protocol ID 19 from NodeToNodeV_16.
//!
//! In no state may the decoder panic, and what it takes has an encoding that means the same.
//!
//! Run with:
//!   cargo +nightly fuzz run fuzz_leios_fetch_msg -- -max_total_time=300

#![no_main]

use dugite_network::protocol::leios_fetch::{decode_message, encode_message, LeiosFetchState};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    for state in [
        LeiosFetchState::Idle,
        LeiosFetchState::Block,
        LeiosFetchState::Transactions,
    ] {
        if let Ok(message) = decode_message(state, data) {
            assert_eq!(
                decode_message(state, &encode_message(&message)),
                Ok(message)
            );
        }
    }
});
