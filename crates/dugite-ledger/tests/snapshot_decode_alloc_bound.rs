//! Regression: a snapshot payload whose collection length prefix is far larger
//! than the bytes that follow must be refused with a decode error, never turned
//! into a multi-petabyte allocation (which aborts the process).
//!
//! `fixtures/snapshot_alloc_bound/crash-*` are the `fuzz_ledger_snapshot`
//! crashes from the nightly fuzz job. `scripts/dev/regen-fuzz-seeds.sh` copies
//! them (and `valid-minimal`) into `fuzz/seeds/ledger_snapshot/`, so they stay
//! the fuzzer's starting corpus.

use dugite_ledger::state::snapshot_format::{decode_snapshot_payload, LedgerStateSnapshot};
use dugite_ledger::LedgerState;
use dugite_primitives::protocol_params::ProtocolParameters;
use std::path::PathBuf;

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/snapshot_alloc_bound")
}

/// The known crash inputs only (never the valid seed).
fn crash_fixtures() -> Vec<(String, Vec<u8>)> {
    let mut out: Vec<_> = std::fs::read_dir(fixture_dir())
        .expect("fixture dir")
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("crash-"))
        })
        .map(|p| {
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read(&p).unwrap(),
            )
        })
        .collect();
    out.sort();
    assert_eq!(out.len(), 5, "expected the 5 nightly crash fixtures");
    out
}

#[test]
fn crash_inputs_decode_to_an_error_not_an_abort() {
    for (name, data) in crash_fixtures() {
        let r = decode_snapshot_payload(&data);
        assert!(r.is_err(), "{name}: garbage must not decode");
    }
}

/// The real consumer: frame a crash input as a genuine snapshot file (DUGT,
/// current version, valid checksum) so it passes every check before the
/// decoder, then call `LedgerState::load_snapshot`.
#[test]
fn load_snapshot_refuses_crash_inputs() {
    let dir = tempfile::tempdir().unwrap();
    for (name, payload) in crash_fixtures() {
        let mut file = b"DUGT".to_vec();
        file.push(LedgerState::snapshot_version());
        file.extend_from_slice(dugite_primitives::hash::blake2b_256(&payload).as_bytes());
        file.extend_from_slice(&payload);
        let path = dir.path().join(format!("{name}.snap"));
        std::fs::write(&path, &file).unwrap();
        let err = LedgerState::load_snapshot(&path)
            .err()
            .unwrap_or_else(|| panic!("{name}: load_snapshot accepted garbage"));
        assert!(
            err.to_string()
                .contains("Failed to deserialize ledger state"),
            "{name}: expected a decode error, got: {err}"
        );
    }
}

/// A minimal VALID payload (about 2.8 KB, under the fuzz `-max_len=4096`) is
/// kept as a seed so the fuzzer mutates from something that decodes. If the
/// snapshot layout changes this fails: regenerate with
/// `DUGITE_REGEN_SNAPSHOT_FIXTURE=1 cargo test -p dugite-ledger --test
/// snapshot_decode_alloc_bound regenerate_valid_fixture -- --ignored`
/// together with the `SNAPSHOT_VERSION` bump.
#[test]
fn valid_minimal_seed_decodes_ok() {
    let bytes = std::fs::read(fixture_dir().join("valid-minimal")).expect("valid-minimal");
    assert!(bytes.len() < 4096, "must fit under the fuzz max_len");
    decode_snapshot_payload(&bytes).expect("valid minimal payload must decode");
}

/// Positive control for the test above: the same framing around the valid
/// minimal payload must load, so a green `load_snapshot_refuses_crash_inputs`
/// cannot come from the framing being wrong.
#[test]
fn load_snapshot_accepts_valid_minimal_seed() {
    let payload = std::fs::read(fixture_dir().join("valid-minimal")).expect("valid-minimal");
    let mut file = b"DUGT".to_vec();
    file.push(LedgerState::snapshot_version());
    file.extend_from_slice(dugite_primitives::hash::blake2b_256(&payload).as_bytes());
    file.extend_from_slice(&payload);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("valid-minimal.snap");
    std::fs::write(&path, &file).unwrap();
    if let Err(e) = LedgerState::load_snapshot(&path) {
        panic!("valid snapshot refused: {e}");
    }
}

#[test]
#[ignore = "fixture generator; run explicitly"]
fn regenerate_valid_fixture() {
    if std::env::var_os("DUGITE_REGEN_SNAPSHOT_FIXTURE").is_none() {
        return;
    }
    let state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    let bytes = bincode::serialize(&LedgerStateSnapshot::from(&state)).unwrap();
    std::fs::write(fixture_dir().join("valid-minimal"), bytes).unwrap();
}
