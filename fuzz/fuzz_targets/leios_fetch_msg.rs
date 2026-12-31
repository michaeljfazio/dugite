//! Fuzz target for the decoder of LeiosFetch, protocol ID 19 from NodeToNodeV_16. See
//! `dugite_fuzz::leios`.
//!
//! Run with:
//!   cargo +nightly fuzz run fuzz_leios_fetch_msg -- -max_total_time=300

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    dugite_fuzz::leios::check_fetch(data);
});
