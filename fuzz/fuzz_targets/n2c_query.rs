//! Fuzz target for the LocalStateQuery server: the input is what a local client sends,
//! from its first message on. See `dugite_fuzz::local_protocols`.
//!
//! `fuzz_lsq_query_dispatch` starts with an acquired state.
//!
//! Run with:
//!   cargo +nightly fuzz run fuzz_n2c_query -- -max_total_time=300

#![no_main]

use dugite_network::protocol::local_state_query::encoding::{encode_cbor_tag24, wrap_hfc_success};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    dugite_fuzz::local_protocols::check_state_query(data);

    // The wrappers of the replies.
    let _ = wrap_hfc_success(data);
    let _ = encode_cbor_tag24(data);
});
