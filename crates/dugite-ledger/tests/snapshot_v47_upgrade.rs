//! Upgrade path for `SNAPSHOT_VERSION` 48 (the active slot coefficient stored as the exact
//! genesis ratio instead of an `f64`).
//!
//! `fixtures/snapshot_v47/valid-minimal-v47` is a REAL version-47 payload: the `valid-minimal`
//! decode fixture exactly as main wrote it at version 47 (git blob ab4258169bd6, committed with
//! the version-47 bump), so `ProtocolParameters.active_slots_coeff` is in it as the old 8-byte
//! `f64`. A node upgraded to version 48 must refuse that file on its version byte, before any
//! decode, quarantine it so it is not retried, and rebuild the ledger by replaying the
//! ImmutableDB chunks. It must never read the old layout as the new one.
//!
//! The same holds for version 48 -> 49 (`PulsingSnapshot.pool_distr`, the SPO voting stake
//! with proposal deposits). A version-48 pulser holds a ratification plan decided without the
//! deposits, which the next boundary would apply, so replaying is also the only correct way
//! to repair it.
//!
//! And for version 49 -> 50 (`PulsingSnapshot.drep_state`, the DRep registrations as of the
//! freeze, in place of their expiries alone).
//!
//! And for version 50 -> 51 (`PoolRegistration.metadata_hash`, the registered bytes in place
//! of 32 bytes padded with zeros).
//!
//! And for version 51 -> 52 (`LedgerStateSnapshot.blocks_after_voting`, how many blocks the
//! epoch has after its voting deadline).
//!
//! And for version 52 -> 53, whose layouts are the same: the era record of an imported ledger
//! lacked the hard forks before the import.
//!
//! And for version 53 -> 54, with that layout too: the stake snapshots of an imported ledger had
//! the pool owners registered at the import in place of their own.
//!
//! And for version 54 -> 55 (the Dijkstra parameters of cardano-node 12.0.1 in place of the four
//! of an old draft).
//!
//! And for version 55 -> 56 (the BLS keys of the pools, the terms of the Leios committee and the
//! last EB announcement).
//!
//! And for version 57 -> 58 (what an endorser block with invalid transactions leaves behind, and
//! sums without a bound).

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
fn a_version_47_snapshot_is_refused_and_quarantined() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger-snapshot-epoch500-slot123.bin");
    std::fs::write(&path, framed(47, &v47_payload())).unwrap();

    let err = LedgerState::load_snapshot(&path)
        .expect_err("a version-47 snapshot must not load under version 48")
        .to_string();
    assert!(
        err.contains("Snapshot version 47")
            && err.contains(&format!(
                "SNAPSHOT_VERSION {}",
                LedgerState::snapshot_version()
            ))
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

/// Defence in depth for this fixture: even with the version byte forged to the current
/// version, the decoder does not read the v47 payload as a ledger (the coefficient grew from 8 to 16 bytes,
/// so the positional decode runs off the end). The version byte above is the guarantee; this
/// only shows that this real v47 file is not silently misread either way.
#[test]
fn the_current_decoder_does_not_read_a_v47_payload() {
    use dugite_ledger::state::snapshot_format::decode_snapshot_payload;
    assert!(decode_snapshot_payload(&v47_payload()).is_err());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("forged.bin");
    std::fs::write(
        &path,
        framed(LedgerState::snapshot_version(), &v47_payload()),
    )
    .unwrap();
    assert!(LedgerState::load_snapshot(&path).is_err());
}

/// `payload` with the only occurrence of `field` replaced by `with`.
fn replaced(payload: &[u8], field: &[u8], with: &[u8]) -> Vec<u8> {
    let at: Vec<usize> = (0..=payload.len() - field.len())
        .filter(|&i| payload[i..].starts_with(field))
        .collect();
    assert_eq!(at.len(), 1, "the field is written exactly once");
    let mut old = payload.to_vec();
    old.splice(at[0]..at[0] + field.len(), with.iter().copied());
    old
}

/// [`replaced`], checked against the hash published for the resulting version, so this is that
/// version's own layout and not a guess at it.
fn older_payload(payload: &[u8], field: &[u8], with: &[u8], published_hash: &str) -> Vec<u8> {
    let old = replaced(payload, field, with);
    assert_published(&old, published_hash);
    old
}

fn assert_published(payload: &[u8], published_hash: &str) {
    let hash: String = dugite_primitives::hash::blake2b_256(payload)
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(hash, published_hash, "the published layout hash");
}

/// The Dijkstra end of every set of parameters and every update of the canonical fixture, which
/// is at the end of both, written as version 54 did (`to_old`) or as now. The fixture has none
/// set: that is 4 zero bytes in 54, and now 1 for the parameters and 23 for an update.
fn swap_params(payload: &[u8], to_old: bool) -> Vec<u8> {
    let state = dugite_ledger::state::test_fixtures::populated_ledger_state();
    let params = [
        &state.epochs.protocol_params,
        &state.epochs.prev_protocol_params,
        &dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
    ]
    .map(|p| (bincode::serialize(p).unwrap(), 1));
    let updates = [
        &state.epochs.pending_pp_updates,
        &state.epochs.future_pp_updates,
    ]
    .into_iter()
    .flat_map(|m| m.values().flatten())
    .map(|(_, u)| (bincode::serialize(u).unwrap(), 23));
    let pairs: Vec<_> = params
        .into_iter()
        .chain(updates)
        .map(|(now, unset)| {
            let (rest, end) = now.split_at(now.len() - unset);
            assert!(end.iter().all(|b| *b == 0));
            let then = [rest, &[0; 4]].concat();
            if to_old {
                (now, then)
            } else {
                (then, now)
            }
        })
        .collect();
    each_replaced(payload, &pairs)
}

/// `payload` with every occurrence of the first of a pair replaced by the second.
fn each_replaced(payload: &[u8], pairs: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < payload.len() {
        match pairs.iter().find(|(a, _)| payload[at..].starts_with(a)) {
            Some((a, b)) => {
                out.extend_from_slice(b);
                at += a.len();
            }
            None => {
                out.push(payload[at]);
                at += 1;
            }
        }
    }
    out
}

/// What version 56 added, in pairs of the bytes it writes and those version 55 wrote.
fn added_in_56() -> Vec<(Vec<u8>, Vec<u8>)> {
    use dugite_ledger::state::snapshot_format::StakeSnapshotWire;
    use std::collections::{BTreeMap, BTreeSet};
    let state = dugite_ledger::state::test_fixtures::populated_ledger_state();
    let mut pairs = Vec::new();
    // The key is the last field of a pool.
    for pool in state.certs.pool_params.values() {
        assert!(pool.bls_key.is_some());
        let now = bincode::serialize(pool).unwrap();
        let key = bincode::serialize(&pool.bls_key).unwrap();
        let then = now.strip_suffix(&key[..]).unwrap().to_vec();
        pairs.push((now, then));
    }
    // The committee size and the age limit are the last two of a stake snapshot, after the
    // owners. The three snapshots are the same.
    let mark = StakeSnapshotWire::from(state.epochs.snapshots.mark.as_ref().unwrap());
    let owners = bincode::serialize(&mark.pool_self_delegated_owners).unwrap();
    let terms = (mark.leios_committee_size, mark.leios_max_key_age);
    assert!(terms.0 > 0 && terms.1 > 0);
    let now = [&owners[..], &bincode::serialize(&terms).unwrap()].concat();
    pairs.push((now, owners));
    let vrf: BTreeMap<_, _> = state.certs.vrf_key_hashes.iter().collect();
    let bls: BTreeSet<_> = state.certs.bls_key_hashes.iter().collect();
    assert!(bls.len() >= 2);
    let vrf = bincode::serialize(&vrf).unwrap();
    let now = [&vrf[..], &bincode::serialize(&bls).unwrap()].concat();
    pairs.push((now, vrf));
    let before = (&state.era_starts, state.blocks_after_voting);
    let now = (before.0, before.1, &state.last_eb_announcement);
    assert!(now.2.is_some());
    let bytes = (
        bincode::serialize(&now).unwrap(),
        bincode::serialize(&before).unwrap(),
    );
    pairs.push(bytes);
    pairs
}

/// The canonical fixture as version 57 wrote it.
fn v57_payload() -> Vec<u8> {
    use dugite_ledger::state::snapshot_format::LedgerStateSnapshot;
    let state = dugite_ledger::state::test_fixtures::populated_ledger_state();
    let now = bincode::serialize(&LedgerStateSnapshot::from(&state)).unwrap();
    let old = each_replaced(&now, &added_in_58());
    assert_published(
        &old,
        "cdce870a807f9ee029eefa256d8fff6a5c66511a732f4ef3f49a56bc36e2ea4b",
    );
    old
}

/// What version 58 added, as in [`added_in_56`].
fn added_in_58() -> Vec<(Vec<u8>, Vec<u8>)> {
    let state = dugite_ledger::state::test_fixtures::populated_ledger_state();
    let snapshots = &state.epochs.snapshots;
    let mark = snapshots.mark.as_ref().unwrap();
    let unusual = &state.certs.unusual;
    assert!(!unusual.is_empty() && mark.unusual.is_some());
    // Before the terms of the committee, the last two fields of a stake snapshot.
    let terms = (mark.leios_committee_size, mark.leios_max_key_age);
    // After the BLS keys.
    let bls: std::collections::BTreeSet<_> = state.certs.bls_key_hashes.iter().collect();
    let mut pairs = vec![
        (
            bincode::serialize(&(&bls, unusual)).unwrap(),
            bincode::serialize(&bls).unwrap(),
        ),
        (
            bincode::serialize(&(mark.unusual, terms)).unwrap(),
            bincode::serialize(&terms).unwrap(),
        ),
    ];
    // 16 bytes for an amount that had 8.
    let pulsing = state.gov.governance.pulsing_snapshot().unwrap();
    use dugite_ledger::state::reward_pulser::PulsingRewUpdate;
    let Some(PulsingRewUpdate::Complete(rewards)) = &state.epochs.rupd_snapshot else {
        panic!("the fixture has one");
    };
    for amount in [
        rewards.fees.0,
        state.utxo.epoch_fees.0,
        state.utxo.pending_donations.0,
        snapshots.ss_fee.0,
        mark.epoch_fees.0,
        pulsing.pool_distr.total as i128,
    ] {
        assert!(amount > 255, "{amount}: it would be found elsewhere too");
        let then = bincode::serialize(&u64::try_from(amount).unwrap()).unwrap();
        pairs.push((bincode::serialize(&amount).unwrap(), then));
    }
    pairs
}

/// As version 55 wrote it.
fn v55_payload() -> Vec<u8> {
    let old = each_replaced(&v57_payload(), &added_in_56());
    assert_published(
        &old,
        "007c10c04b044cdc6fec6b6f197099471d410a7c4229d1ec953800012fe10112",
    );
    old
}

/// As versions 52 to 54 wrote it.
fn v54_payload() -> Vec<u8> {
    let old = swap_params(&v55_payload(), true);
    assert_published(
        &old,
        "7c23fd5e8088945c97077b23b86728ab6e0f5a17476788b0d94be5d44fe748f5",
    );
    old
}

/// As version 51 wrote it: without the count that follows the eras'
/// start epochs.
fn v51_payload() -> Vec<u8> {
    let state = dugite_ledger::state::test_fixtures::populated_ledger_state();
    assert!(state.era_starts.len() >= 2 && state.blocks_after_voting.is_some());
    older_payload(
        &v54_payload(),
        &bincode::serialize(&(&state.era_starts, state.blocks_after_voting)).unwrap(),
        &bincode::serialize(&state.era_starts).unwrap(),
        "2470467693a10898b36f5fc720f4eca041a49e82d5807f0abe74cc38c0c4f785",
    )
}

/// `payload` with every pool metadata hash as the `Hash32` it was up to version 50.
fn metadata_as_hash32(payload: &[u8]) -> Vec<u8> {
    let state = dugite_ledger::state::test_fixtures::populated_ledger_state();
    let hash = state
        .certs
        .pool_params
        .values()
        .find_map(|p| p.metadata_hash.clone())
        .expect("the fixture has a pool with metadata");
    let then = dugite_primitives::hash::Hash32::from_bytes(hash[..].try_into().unwrap());
    let now = bincode::serialize(&hash).unwrap();
    let then = bincode::serialize(&then).unwrap();
    each_replaced(payload, &[(now, then)])
}

/// As version 50 wrote it: every pool metadata hash as a `Hash32`.
fn v50_payload() -> Vec<u8> {
    let old = metadata_as_hash32(&v51_payload());
    assert_published(
        &old,
        "a56026941711227469c05728c816bbd3609496167fa0d16b43c120e022921331",
    );
    old
}

/// As version 49 wrote it: the frozen DReps' expiries alone.
fn v49_payload() -> Vec<u8> {
    use dugite_ledger::state::snapshot_format::DRepRegistrationWire;
    use std::collections::BTreeMap;
    let state = dugite_ledger::state::test_fixtures::populated_ledger_state();
    let dreps = &state.gov.governance.pulsing_snapshot().unwrap().drep_state;
    assert!(dreps.len() >= 2);
    let now: BTreeMap<_, DRepRegistrationWire> =
        dreps.iter().map(|(k, d)| (*k, d.into())).collect();
    let then: BTreeMap<_, _> = dreps.iter().map(|(k, d)| (*k, d.drep_expiry)).collect();
    older_payload(
        &v50_payload(),
        &bincode::serialize(&now).unwrap(),
        &bincode::serialize(&then).unwrap(),
        "40b6c97c34b96c7c98c3e7aa68d52085032104c0938d91ca95915c8393653f80",
    )
}

/// As version 48 wrote it: version 49 without `pool_distr`.
fn v48_payload() -> Vec<u8> {
    let state = dugite_ledger::state::test_fixtures::populated_ledger_state();
    let pool_distr = &state.gov.governance.pulsing_snapshot().unwrap().pool_distr;
    assert!(pool_distr.individual.len() >= 2);
    let total = u64::try_from(pool_distr.total).unwrap();
    older_payload(
        &v49_payload(),
        &bincode::serialize(&(&pool_distr.individual, total)).unwrap(),
        &[],
        "61e213cffdfdbfaeab0533a88692c57505e9f8584d8837a38b68e4c3b8a97960",
    )
}

#[test]
fn a_version_48_snapshot_is_refused_and_quarantined() {
    refused_quarantined_and_replayed(48, v48_payload());
    assert!(load_as_current(&v48_payload()).is_err());
}

#[test]
fn a_version_49_snapshot_is_refused_and_quarantined() {
    refused_quarantined_and_replayed(49, v49_payload());
    assert!(load_as_current(&v49_payload()).is_err());
}

#[test]
fn a_version_50_snapshot_is_refused_and_quarantined() {
    refused_quarantined_and_replayed(50, v50_payload());
    assert!(load_as_current(&v50_payload()).is_err());

    // Its hashes alone would not refuse it. A `Hash32` is written as 64 hex characters, which a
    // byte string takes too, so with the count of version 52, the parameters of version 55 and
    // what versions 56 and 58 added it loads with a wrong hash.
    let state = dugite_ledger::state::test_fixtures::populated_ledger_state();
    let with_count = replaced(
        &v50_payload(),
        &bincode::serialize(&state.era_starts).unwrap(),
        &bincode::serialize(&(&state.era_starts, state.blocks_after_voting)).unwrap(),
    );
    let back: Vec<_> = added_in_56()
        .into_iter()
        .map(|(now, then)| (metadata_as_hash32(&then), metadata_as_hash32(&now)))
        .collect();
    let as_57 = each_replaced(&swap_params(&with_count, false), &back);
    let back: Vec<_> = added_in_58()
        .into_iter()
        .map(|(now, then)| (then, now))
        .collect();
    let misread = load_as_current(&each_replaced(&as_57, &back))
        .expect("nothing but the version byte refuses");
    let hashes: Vec<_> = misread
        .certs
        .pool_params
        .values()
        .filter_map(|p| p.metadata_hash.clone())
        .collect();
    assert_eq!(hashes, [b"14".repeat(32)]);
}

#[test]
fn a_version_51_snapshot_is_refused_and_quarantined() {
    refused_quarantined_and_replayed(51, v51_payload());
    assert!(load_as_current(&v51_payload()).is_err());
}

#[test]
fn snapshots_of_versions_52_to_54_are_refused_and_quarantined() {
    for version in 52..=54 {
        refused_quarantined_and_replayed(version, v54_payload());
    }
    assert!(load_as_current(&v54_payload()).is_err());
}

#[test]
fn a_version_55_snapshot_is_refused_and_quarantined() {
    refused_quarantined_and_replayed(55, v55_payload());
    assert!(load_as_current(&v55_payload()).is_err());
}

#[test]
fn a_version_57_snapshot_is_refused_and_quarantined() {
    refused_quarantined_and_replayed(57, v57_payload());
    assert!(load_as_current(&v57_payload()).is_err());
}

/// Loads `payload` with the version byte forged to the current version.
fn load_as_current(payload: &[u8]) -> Result<LedgerState, dugite_ledger::state::LedgerError> {
    let dir = tempfile::tempdir().unwrap();
    let forged = dir.path().join("forged.bin");
    std::fs::write(&forged, framed(LedgerState::snapshot_version(), payload)).unwrap();
    LedgerState::load_snapshot(&forged)
}

fn refused_quarantined_and_replayed(version: u8, old: Vec<u8>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger-snapshot-epoch500-slot123.bin");
    std::fs::write(&path, framed(version, &old)).unwrap();
    let err = LedgerState::load_snapshot(&path)
        .expect_err("an older layout is never read")
        .to_string();
    assert!(
        err.contains(&format!("Snapshot version {version}"))
            && err.contains("replaying ImmutableDB chunks"),
        "{err}"
    );
    assert!(!path.exists());
    assert_eq!(
        std::fs::read(quarantined(&path, version)).unwrap(),
        framed(version, &old)
    );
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
