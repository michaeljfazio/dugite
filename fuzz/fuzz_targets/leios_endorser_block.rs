//! Fuzz target for an endorser block and its transactions, as LeiosFetch brings them. See
//! `dugite_fuzz::leios`.
//!
//! Run with:
//!   cargo +nightly fuzz run fuzz_leios_endorser_block -- -max_total_time=300

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    dugite_fuzz::leios::check_endorser_block(data);
});
