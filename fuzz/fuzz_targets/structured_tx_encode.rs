//! Encode-first whole-transaction round-trip (issue #974).
//!
//! ## Why this target exists
//!
//! `fuzz_encode_roundtrip` is decode-first: it can only audit the encoder on
//! transactions the fuzzer first synthesised as valid CBOR. That bounds it to
//! the shapes a byte mutator can invent from the corpus, and the corpus is
//! real on-chain blocks — which contain no DRep delegation certificate, no
//! governance proposal, no bootstrap witness, and no `ProtocolParamUpdate`.
//!
//! Every one of those is where a v2.4.1-v2.4.5 encoder defect lived.
//!
//! This target generates the transaction instead, so the deep optional fields
//! are directly addressable rather than something the fuzzer has to discover.
//! It asserts the same properties as `fuzz_encode_roundtrip` — the two are
//! complementary, not redundant: this one reaches shapes no corpus contains,
//! that one reaches real-world encodings no generator would think to produce
//! (indefinite-length maps, legacy output arrays, era quirks).
//!
//! ## Properties
//!
//! - **P1 (self-decodability)** `decode(encode(tx))` must succeed. An encoder
//!   emitting bytes its own decoder rejects is always a bug — the #948 shape.
//! - **P2 (structural fixpoint)** the decoded transaction equals the generated
//!   one. A field that comes back holding a DIFFERENT field's value is the
//!   #951 shape; a field that comes back `None` is the tx-body key 6 shape
//!   (decoded, then dropped by an encoder with no arm for it).
//! - **P3 (idempotence)** re-encoding the decoded transaction reproduces the
//!   bytes exactly.
//!
//! ## Caveat
//!
//! A same-process round-trip cannot catch a wrong shape shared by BOTH halves.
//! Haskell-derived fixtures remain the oracle; this raises reachability.
//!
//! Run with: cargo +nightly fuzz run fuzz_structured_tx_encode -- -max_total_time=300

#![no_main]

use dugite_fuzz::check_structured_tx;
use libfuzzer_sys::fuzz_target;

// The body lives in `dugite_fuzz::check_structured_tx` so the regression tests run this exact
// prologue (era byte, generation, P1 -> P3 -> P2) rather than a copy of it.
fuzz_target!(|data: &[u8]| {
    if let Err(message) = check_structured_tx(data) {
        panic!("{message}");
    }
});
