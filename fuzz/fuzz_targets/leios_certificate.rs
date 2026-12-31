//! Fuzz target for the certificates at the end of a Dijkstra block: their decoder, and the check of
//! the Leios one against a committee. See `dugite_fuzz::leios`.
//!
//! Run with:
//!   cargo +nightly fuzz run fuzz_leios_certificate -- -max_total_time=300

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    dugite_fuzz::leios::check_certificate(data);
});
