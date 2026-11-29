//! Fuzz target for `skip_cbor_value` (snapshot utils): stack safety at any depth (D10/D15,
//! audit #544).
//!
//! Background: `skip_cbor_value` in `haskell_snapshot/cbor_utils.rs` used to be recursive
//! with a depth cap (64, then 1024). An adversarial snapshot with deeply-nested
//! indefinite-length arrays would exhaust the stack without the cap. The cap rejected
//! chain data Haskell accepts (a valid transaction's metadata nests about 16,000
//! levels; Haskell's decoders have no depth limit), so the walk now keeps an explicit
//! heap stack and has NO depth limit. This fuzz target verifies:
//!
//!   1. No panic on any input — the function must always return Ok or Err.
//!   2. A successful skip never claims more bytes than the input holds.
//!   3. Deep structures (20,000 levels, far past the old caps) are skipped without
//!      overflowing the stack, and the skipped span equals the whole input.
//!   4. D15 fix: indefinite-length byte/text strings (0x5f, 0x7f prefix) are
//!      handled without panicking or returning a spurious error.
//!
//! Byte layout: the raw fuzz bytes are passed directly as CBOR.
//!
//! Run with: cargo +nightly fuzz run fuzz_cbor_skip_value_depth -- -max_total_time=60

#![no_main]

use dugite_serialization::haskell_snapshot::cbor_utils::skip_cbor_value;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Must not panic; a successful skip stays inside the input.
    if let Ok(consumed) = skip_cbor_value(data) {
        assert!(
            consumed <= data.len(),
            "skip claimed {consumed} of {} bytes",
            data.len()
        );
    }

    // A hand-crafted deeply-nested indefinite array is skipped in full: there is no
    // depth limit, and the walk is iterative so the stack does not overflow.
    if !data.is_empty() && data[0] == 0x01 {
        let levels = 20_000usize;
        let mut nested = vec![0x9fu8; levels];
        nested.extend(vec![0xffu8; levels]);
        let result = skip_cbor_value(&nested);
        assert_eq!(
            result.ok(),
            Some(nested.len()),
            "{levels}-nested indefinite arrays must be skipped whole"
        );
        // Truncated by one break: an error, never a panic.
        assert!(skip_cbor_value(&nested[..nested.len() - 1]).is_err());
    }

    // Verify D15: indefinite-length byte string is handled (0x5f ... chunks ... 0xff)
    if data.len() >= 1 && data[0] == 0x02 {
        // 0x5f = indefinite-length byte string; 0x41 0xAB = one-byte chunk; 0xff = break
        let indef_bstr: &[u8] = &[0x5f, 0x41, 0xAB, 0xff];
        let result = skip_cbor_value(indef_bstr);
        assert!(
            result.is_ok(),
            "indefinite-length byte string must be handled (D15): {result:?}"
        );
        // And a chunked text string: 0x7f = indefinite text, 0x61 0x41 = "A", 0xff = break
        let indef_tstr: &[u8] = &[0x7f, 0x61, 0x41, 0xff];
        let result2 = skip_cbor_value(indef_tstr);
        assert!(
            result2.is_ok(),
            "indefinite-length text string must be handled (D15): {result2:?}"
        );
    }
});
