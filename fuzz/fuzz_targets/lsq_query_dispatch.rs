//! Fuzz target for the LocalStateQuery server once a state is acquired: the input follows
//! `MsgAcquire`, so that queries, releases and new acquisitions are reached at once.
//!
//! The node's own decoder of the queries (`dugite-node`, `node/n2c_query/mod.rs`) is NOT
//! reached: it needs the node's state and storage, and `dugite-node` cannot be a dependency
//! here (see `fuzz/Cargo.toml`). Its filter arguments have `fuzz_lsq_filter_arg`.
//!
//! Run with:
//!   cargo +nightly fuzz run fuzz_lsq_query_dispatch -- -max_total_time=300

#![no_main]

use libfuzzer_sys::fuzz_target;

/// `MsgAcquire` of the volatile tip, `[8]`.
const ACQUIRE_VOLATILE: [u8; 2] = [0x81, 0x08];

fuzz_target!(|data: &[u8]| {
    let messages = [&ACQUIRE_VOLATILE[..], data].concat();
    dugite_fuzz::local_protocols::check_state_query(&messages);
});
