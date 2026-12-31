//! Fuzz target for the decoder of LeiosNotify, protocol ID 18 from NodeToNodeV_16, and for the
//! header in an announcement. See `dugite_fuzz::leios`.
//!
//! Run with:
//!   cargo +nightly fuzz run fuzz_leios_notify_msg -- -max_total_time=300

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    dugite_fuzz::leios::check_notify(data);
});
