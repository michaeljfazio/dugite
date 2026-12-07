//! Fuzz target for ledger snapshot bincode deserialization.
//!
//! Ledger snapshots use bincode serialization with a header format:
//!   [4 bytes]  magic  "DUGT"
//!   [1 byte]   version
//!   [32 bytes] blake2b-256 checksum
//!   [N bytes]  bincode payload (LedgerState)
//!
//! The `load_snapshot` function must handle corrupt/malicious data without
//! panicking: it validates the checksum before deserializing, and bincode
//! deserialization itself must not panic on arbitrary input.
//!
//! This target tests both:
//! 1. The snapshot header parsing and checksum validation path
//! 2. Direct decode of raw bytes as the snapshot wire view (`decode_snapshot_payload`)
//!
//! Run with: cargo +nightly fuzz run fuzz_ledger_snapshot -- -max_total_time=300

#![no_main]

use dugite_ledger::state::snapshot_format::{decode_snapshot_payload, LedgerStateSnapshot};
use dugite_ledger::LedgerState;
use libfuzzer_sys::fuzz_target;

/// Frame `payload` as a snapshot file at the CURRENT snapshot version and run
/// `load_snapshot` on it. A stale version byte would be rejected (and the file
/// quarantined by rename) before the decoder ever ran, so the version comes
/// from the ledger crate. Each call uses its own directory, removed afterwards
/// together with anything `load_snapshot` renamed next to the file.
fn load_framed(checksum: &[u8], payload: &[u8]) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);

    let mut buf = Vec::with_capacity(4 + 1 + 32 + payload.len());
    buf.extend_from_slice(b"DUGT");
    buf.push(LedgerState::snapshot_version());
    buf.extend_from_slice(checksum);
    buf.extend_from_slice(payload);

    let dir = std::env::temp_dir().join(format!(
        "dugite-fuzz-snapshot-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("fuzz.snap");
    if std::fs::write(&path, &buf).is_ok() {
        // Must return Err for corrupt data, never panic or abort.
        let _ = LedgerState::load_snapshot(&path);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fuzz_target!(|data: &[u8]| {
    // --- Test 1: Direct payload decode ---
    // This bypasses the snapshot header and drives the production payload
    // decoder (the one `load_snapshot` calls) directly against arbitrary
    // input. It must return Err, never panic or abort on a lying length.
    // LedgerState is serialized via LedgerStateSnapshot (flat wire format).
    let _: Result<LedgerStateSnapshot, _> = decode_snapshot_payload(data);

    // --- Test 2: Snapshot with valid-looking header but corrupt payload ---
    // First 32 bytes are a fake checksum, the rest the payload. Exercises the
    // checksum rejection path.
    if data.len() >= 33 {
        load_framed(&data[..32], &data[32..]);
    }

    // --- Test 3: Valid checksum, random bincode payload ---
    // The checksum passes, so the payload reaches the bincode decoder.
    if !data.is_empty() {
        let checksum = dugite_primitives::hash::blake2b_256(data);
        load_framed(checksum.as_bytes(), data);
    }
});
