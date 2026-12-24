//! Fuzz target for the LocalTxSubmission server: the input is what a local client sends.
//! See `dugite_fuzz::local_protocols`.
//!
//! Run with:
//!   cargo +nightly fuzz run fuzz_n2c_tx_submission -- -max_total_time=300

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    dugite_fuzz::local_protocols::check_tx_submission(data);
});
