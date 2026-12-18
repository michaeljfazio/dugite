//! Upgrade path for `SNAPSHOT_VERSION` 48 (the active slot coefficient stored as the exact
//! genesis ratio instead of an `f64`).
//!
//! `fixtures/snapshot_v47/valid-minimal-v47` is a REAL version-47 payload: the `valid-minimal`
//! decode fixture exactly as main wrote it at version 47 (git blob ab4258169bd6, committed with
//! the version-47 bump), so `ProtocolParameters.active_slots_coeff` is in it as the old 8-byte
//! `f64`. A node upgraded to version 48 must refuse that file on its version byte, before any
//! decode, quarantine it so it is not retried, and rebuild the ledger by replaying the
//! ImmutableDB chunks. It must never read the old layout as the new one.

use dugite_ledger::LedgerState;
use std::path::{Path, PathBuf};

fn v47_payload() -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/snapshot_v47/valid-minimal-v47");
    std::fs::read(path).expect("valid-minimal-v47")
}

/// `DUGT(4) + version(1) + blake2b-256(payload)(32) + payload`, as the node writes a snapshot.
fn framed(version: u8, payload: &[u8]) -> Vec<u8> {
    let mut file = b"DUGT".to_vec();
    file.push(version);
    file.extend_from_slice(dugite_primitives::hash::blake2b_256(payload).as_bytes());
    file.extend_from_slice(payload);
    file
}

fn quarantined(path: &Path, version: u8) -> PathBuf {
    let mut target = path.as_os_str().to_owned();
    target.push(format!(".v{version}-unreadable"));
    PathBuf::from(target)
}

#[test]
fn a_version_47_snapshot_is_refused_quarantined_and_replayed() {
    assert_eq!(
        LedgerState::snapshot_version(),
        48,
        "this test pins the 47 -> 48 upgrade"
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger-snapshot-epoch500-slot123.bin");
    std::fs::write(&path, framed(47, &v47_payload())).unwrap();

    let err = LedgerState::load_snapshot(&path)
        .expect_err("a version-47 snapshot must not load under version 48")
        .to_string();
    assert!(
        err.contains("Snapshot version 47")
            && err.contains("SNAPSHOT_VERSION 48")
            && err.contains("replaying ImmutableDB chunks"),
        "the refusal names both versions and the replay: {err}"
    );
    assert!(!path.exists(), "the v47 file is moved aside, not retried");
    let moved = quarantined(&path, 47);
    assert!(moved.exists(), "quarantined as {}", moved.display());
    assert_eq!(
        std::fs::read(&moved).unwrap(),
        framed(47, &v47_payload()),
        "quarantine keeps the original bytes for inspection"
    );

    // A second start finds no snapshot at all (nothing to misread), so the ledger replays.
    assert!(LedgerState::load_snapshot(&path).is_err());
    assert!(moved.exists());
}

/// Defence in depth for this fixture: even with the version byte forged to 48, the version-48
/// decoder does not read the v47 payload as a ledger (the coefficient grew from 8 to 16 bytes,
/// so the positional decode runs off the end). The version byte above is the guarantee; this
/// only shows that this real v47 file is not silently misread either way.
#[test]
fn the_version_48_decoder_does_not_read_a_v47_payload() {
    use dugite_ledger::state::snapshot_format::decode_snapshot_payload;
    assert!(decode_snapshot_payload(&v47_payload()).is_err());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("forged.bin");
    std::fs::write(&path, framed(48, &v47_payload())).unwrap();
    assert!(LedgerState::load_snapshot(&path).is_err());
}

/// Positive control: the same framing around a payload of the CURRENT layout loads, so the
/// refusal above comes from the version byte and not from the framing.
#[test]
fn the_same_framing_at_the_current_version_loads() {
    use dugite_ledger::state::snapshot_format::LedgerStateSnapshot;
    use dugite_primitives::protocol_params::ProtocolParameters;
    let state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    let payload = bincode::serialize(&LedgerStateSnapshot::from(&state)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("now.bin");
    std::fs::write(&path, framed(LedgerState::snapshot_version(), &payload)).unwrap();
    let loaded = LedgerState::load_snapshot(&path).expect("current version loads");
    assert_eq!(
        loaded.epochs.protocol_params.active_slots_coeff,
        state.epochs.protocol_params.active_slots_coeff
    );
}
