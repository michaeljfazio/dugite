//! Fuzz target for a vote on an endorser block: its decoder, and the check of its signature
//! against a committee. See `dugite_fuzz::leios`.
//!
//! Run with:
//!   cargo +nightly fuzz run fuzz_leios_vote -- -max_total_time=300

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    dugite_fuzz::leios::check_vote(data);
});
