//! Snapshot format stability tests.
//!
//! LedgerState uses bincode serialization via LedgerStateSnapshot (field-order-dependent,
//! not self-describing). Adding, removing, or reordering fields in LedgerStateSnapshot
//! BREAKS deserialization of existing snapshots. These tests detect accidental format
//! changes by hashing the serialized output and comparing against a known expected hash.

use dugite_ledger::state::snapshot_format::LedgerStateSnapshot;
use dugite_ledger::LedgerState;

/// The shared, fully-populated fixture (#967).
///
/// Deliberately NOT a bare `LedgerState::new()`. bincode writes nothing for a
/// `None` and nothing for an empty collection, so an empty fixture makes the
/// hash below cover top-level scalars and essentially nothing else — any
/// positional change inside a nested structure is invisible to it.
///
/// That is demonstrated, not theoretical: #966 added `treasury: u64` to
/// `PulsingSnapshot`, a real layout change requiring SNAPSHOT_VERSION
/// 31 -> 32, and this test stayed green through it because
/// `ratification_snapshot` was `None`.
///
/// The fixture lives in the crate rather than here so that ONE definition
/// serves both this hash and the in-crate
/// `fixture_populates_every_snapshot_field`, which exhaustively destructures
/// `LedgerStateSnapshot` and therefore fails to COMPILE when a new field is
/// added without being populated. Two fixtures would drift, and a drifting
/// fixture is how the blind spot opened in the first place.
fn canonical_ledger_state() -> LedgerState {
    dugite_ledger::state::test_fixtures::populated_ledger_state()
}

/// Round-trip: serialize → deserialize → serialize produces identical bytes.
#[test]
fn snapshot_round_trip_deterministic() {
    let state = canonical_ledger_state();

    let snap1 = LedgerStateSnapshot::from(&state);
    let bytes1 = bincode::serialize(&snap1).expect("serialize 1");
    let snap2: LedgerStateSnapshot = bincode::deserialize(&bytes1).expect("deserialize");
    let state2 = LedgerState::from(snap2);
    let snap3 = LedgerStateSnapshot::from(&state2);
    let bytes2 = bincode::serialize(&snap3).expect("serialize 2");

    assert_eq!(
        bytes1, bytes2,
        "Round-trip serialization produced different bytes — bincode format is not stable"
    );
}

/// Hash the serialized bytes and compare against a known value.
/// If this test fails, it means the LedgerStateSnapshot serialization format has changed,
/// which will break deserialization of existing snapshots on disk.
///
/// To update: run the test, copy the new hash from the failure message, and update
/// the EXPECTED_HASH constant below. Only do this intentionally when bumping
/// SNAPSHOT_VERSION.
#[test]
fn snapshot_format_hash_stability() {
    let state = canonical_ledger_state();
    let snap = LedgerStateSnapshot::from(&state);
    let bytes = bincode::serialize(&snap).expect("serialize");

    // blake2b-256 of the serialized bytes
    let hash = dugite_primitives::hash::blake2b_256(&bytes);
    let hash_hex = hash
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();

    // This hash was computed from the current LedgerStateSnapshot layout.
    // If this changes, existing snapshot files become unreadable.
    //
    // Last update: #977 — SNAPSHOT_VERSION 33 -> 34. `GovernanceState` gained
    // `future_pparams`. Another positional bincode change inside
    // `GovernanceState`, so existing snapshots are rejected.
    //
    // Previously: #988 — SNAPSHOT_VERSION 32 -> 33. `GovernanceState` gained
    // `pulsed_ratify_state`, the frozen DRep pulser result. This IS a layout
    // change: existing snapshots cannot supply the field and are rejected.
    //
    // The prior move (#967) was the opposite case and the distinction is the
    // point of the two rules below: it changed only the FIXTURE, so the hash
    // moved while the on-disk format did not.
    //
    // **Do not bump SNAPSHOT_VERSION for a fixture-only move.** The format is
    // byte-for-byte unchanged; what changed is that the fixture now populates
    // every field, so the serialized bytes are ~2.5 KB of real structure
    // instead of a few hundred bytes of top-level scalars. A hash over an
    // empty fixture and a hash over a populated one are simply not the same
    // number.
    //
    // Two distinct rules for changing this constant, and only the first is a
    // format change:
    //   * The layout of `LedgerStateSnapshot` (or anything nested in it)
    //     changed -> bump SNAPSHOT_VERSION as well. Existing snapshots on disk
    //     are now unreadable.
    //   * `test_fixtures::populated_ledger_state` gained a value -> update
    //     this constant alone. Nothing on disk is affected.
    //
    // Prior baselines:
    //   45d8c48be6338552a0dd04a8fbd38a65eba5d6d14930644bff9351945e745a00
    //     empty fixture, pre-#966
    //   4f5f06fba4d024e4c0370f52a3d7f92418dafad8391baf8b04a96126e1e46aaa
    //     SNAPSHOT 33 (#988, pulsed_ratify_state)
    //   4f914e63503247701e098638d7b2948ed3a1d8d7d0478c7da3e91b1cb706d099
    //     populated fixture, pre-#988 (SNAPSHOT 32)
    //   24039764909a573f5549262574928132b8e15d3bc9a6acc9e550e218db3a02e3
    //     empty fixture + a ratification snapshot (#966, SNAPSHOT 31 -> 32:
    //     `PulsingSnapshot` gained `treasury: u64`. That was a genuine
    //     layout change and this test stayed GREEN through it, because
    //     `ratification_snapshot` was `None` in the fixture — which is what
    //     #967 is about.)
    //   474c7869c31088f4310932825ca44657df5be7bfebd1da93abf57732b1f72f2e
    //     SNAPSHOT 37 (#994, PulsingSnapshot presence flags)
    //
    //   0b78b7f6df8e66b194d3578d74a9c53624742eda20fb8a7aa4685d4fa03f0089
    //     SNAPSHOT 38, #1067 fields only (never released — see
    //     xtask/tests/snapshot_one_bump_invariant.rs)
    //   ea9ce3ba3840ac8d99da93a47062410f322ed7736466b167ca2e536ad2f48e54
    //     SNAPSHOT 38 + #1072/Phase-1a RUPD fields, pre-#1073
    //   0d232f9217eadbb64a7e274dc120e6348178f5dc3d95d2b2c14d940f927e366b
    //     SNAPSHOT 38 + #1084 `DRepRegistration.delegs`, pre-#1085
    //   13ccf15836c55ac86885c9c9a5d0f8aa2347351b8421143cb51e5631454301ba
    //     SNAPSHOT 38 + #1073 `PulsedRatifyState.enact_state`, pre-#1084
    //
    // Current: SNAPSHOT 38, extended in place. #1067 added
    // `EpochSubState.non_myopic` + `PendingRewardUpdate.non_myopic`; #1072 adds
    // `EpochSubState.rupd_pulser_started`; Phase 1a adds
    // `EpochSubState.rupd_monetary`. All are positional bincode
    // additions, so both are layout changes — but 38 was never tagged, so they
    // ship as ONE re-sync rather than two. That invariant is enforced by
    // `xtask/tests/snapshot_one_bump_invariant.rs`, not by convention.
    //
    // #1073 joins them with `PulsedRatifyState.enact_state`: `rsEnactState`'s
    // `ensCommittee` / `ensConstitution` / `ensPrevGovActionIds`, captured from
    // the pulser's own dry run so the frozen plan is one boundary ahead of live
    // governance state exactly as upstream's is.
    //
    // #1084 joins them with `DRepRegistration.delegs` — Haskell's `drepDelegs`,
    // the reverse index a DRep deregistration uses to orphan its delegators.
    // It cannot be derived from the forward map below PV10 (ledger #4772), so
    // it is stored rather than reconstructed.
    //
    // #1085 joins them with `CertSubState.vrf_key_hashes` — Haskell's
    // `psVRFKeyHashes`, the occurrence count that makes the PV11
    // duplicate-VRF-key rejection possible. Also not derivable: POOLREAP
    // deletes a superseded key outright even when another pool still holds it.
    //
    // #1088 (SNAPSHOT 39, same version as #1067/#1073/#1085 — see
    // `state/snapshot.rs`'s SNAPSHOT_VERSION comment) moves this hash for a
    // DIFFERENT reason than every entry above: not a field added or moved,
    // but the FIXTURE widened. Every map/set field in `test_fixtures.rs` now
    // carries 2+ entries instead of ≤1, because a hash-ordered container
    // with 0 or 1 entries has nothing to reorder — the exact blindness that
    // let this test stay green for years while `imbl::HashMap`/`HashMap`
    // fields serialized in RANDOMIZED order. See `EXPECTED_SNAPSHOT_VERSION`
    // below for the guard this pairs with.
    //
    // #1071 (SAME SNAPSHOT_VERSION 39): `EpochSubState` gains `rupd_snapshot`
    // — the WIRE-ONLY `nesRu` mirror (`Option<PulsingRewUpdate>`), persisted
    // alongside the existing `rupd_pulser_started`/`rupd_monetary` pair so a
    // mid-epoch restart does not regress the N2C `Pulsing`/`Complete` arm to
    // `SNothing`. 39 was bumped in anticipation of exactly this addition
    // earlier in the same session (no released snapshot ever carried 39
    // without it), so this is a hash-only update, not a further version bump.
    //
    // #1084 (SAME SNAPSHOT_VERSION 39): `LedgerStateSnapshot` gains `byron`
    // — Byron's `UPI.State` (update-proposal system) + `DI.State`
    // (heavyweight delegation), the two `ChainValidationState` fields Byron
    // carries beyond the UTxO set. 39 was bumped this same session
    // specifically anticipating this addition alongside #1071's (see
    // `state/snapshot.rs`'s SNAPSHOT_VERSION comment and its own commit
    // message), so this too is a hash-only update.
    //
    // #1275 — SNAPSHOT_VERSION 39 -> 40. `ScriptRef::NativeScript` now carries
    // the script's original bytes, a positional addition to every native
    // reference script in `utxo_set`. The fixture also gained its first UTxO
    // (one entry, with such a script): with `utxo_set` empty,
    // `TransactionOutput`'s layout was outside this hash, so the field could
    // be dropped or added without the hash moving.
    //
    // #1099 — SNAPSHOT_VERSION 40 -> 41. `ByronSubState` gains `pbft`, the
    // Byron PBFT signer window (`PBftState`: `inWindow` + `counts`, plus the window size `k` from the Byron
    // genesis, which is the same version-41 layout, never released). The
    // fixture's Byron substate carries a two-signer window so the field is
    // inside this hash.
    //
    // #1323 — SNAPSHOT_VERSION 41 -> 42. `LedgerStateSnapshot` gains
    // `era_starts` (`Vec<(Era, EpochNo)>`, after `era`), the epoch each
    // crossed-into era started in. #1099 had taken 41 first; this layout is
    // both fields together, so it takes the next number.
    //
    // #1163 — SNAPSHOT_VERSION 42 -> 43 (#1099 and #1323 took 41 and 42 first).
    // `NativeScript::ScriptNOfK`'s threshold is an `i64`, not a `u32`. The
    // fixture's reference script gained an `n of k` node with a negative
    // threshold, so the width of that integer is inside this hash.
    //
    // #1197 — SNAPSHOT_VERSION 43 -> 44. `StakeSnapshot` (mark/set/go) gains
    // `pool_num_delegators` and `pool_self_delegated_owners`: Haskell's
    // `StakePoolSnapShot` derives `spssNumDelegators` and `selfDelegatedOwners`
    // from the pool's unfiltered delegator set, which the non-zero ActiveStake
    // half (`delegations`) cannot supply. The fixture's snapshots populate both.
    //
    // #1610 — SNAPSHOT_VERSION 46 -> 47. `LedgerStateSnapshot` gains
    // `rupd_pulses` (after `rupd_snapshot`), the reward pulser's position: the
    // number of pulses taken since the mark, which a restored state replays to
    // rebuild the fold where `nesRu` held it. The fixture sets it non-zero.
    //     Previous hash (SNAPSHOT 47):
    //       bccb3b2918bcebc0f1a58f79f83ed8daa2d58ffab1fd19268876484bd3174469
    //
    // #1659 — SNAPSHOT_VERSION 47 -> 48 (#1717 took 47 first).
    // `ProtocolParameters.active_slots_coeff` is the exact genesis ratio (`Rational`),
    // not an `f64`: a positional change inside every embedded `ProtocolParameters`.
    //
    // #1762 — SNAPSHOT_VERSION 48 -> 49. `PulsingSnapshot` gains `pool_distr`,
    // the SPO voting stake with proposal deposits. The fixture's holds two pools
    // and a total that is not their sum.
    //
    // #1761 — SNAPSHOT_VERSION 49 -> 50. `PulsingSnapshot.drep_expiry` becomes
    // `drep_state`, the whole frozen DRep registration.
    //
    // #1168 — SNAPSHOT_VERSION 50 -> 51. `PoolRegistration.metadata_hash` is the
    // registered bytes, not a `Hash32`.
    //
    // #2119 — SNAPSHOT_VERSION 51 -> 52. `LedgerStateSnapshot` gains
    // `blocks_after_voting` (`Option<u32>`, after `era_starts`): the blocks of the
    // epoch from the voting deadline on.
    //
    // #2270 — SNAPSHOT_VERSION 54 -> 55. The layout and this hash do not change:
    // the VRF keys in use of a ledger that rolled back do.
    //
    // #2221 — SNAPSHOT_VERSION 53 -> 54. The layout and this hash do not change:
    // the pool owners in the snapshots of an imported ledger do.
    //
    // #2142 — SNAPSHOT_VERSION 52 -> 53. The layout and this hash do not change:
    // `era_starts` of an imported ledger holds the forks before the import.
    //
    // SNAPSHOT_VERSION 55 -> 56. `ProtocolParameters` and `ProtocolParamUpdate` hold the
    // Dijkstra parameters of cardano-node 12.0.1 in one `dijkstra` field.
    //
    // SNAPSHOT_VERSION 56 -> 57. `LedgerStateSnapshot` gains `last_eb_announcement` (after
    // `blocks_after_voting`) and `bls_key_hashes` (after `vrf_key_hashes`), `PoolRegistration`
    // gains `bls_key`, and `StakeSnapshot` the committee size and the age limit.
    //
    // SNAPSHOT_VERSION 57 -> 58. `LedgerStateSnapshot` gains `unusual_certs` (after
    // `vrf_key_hashes` and `bls_key_hashes`), `StakeSnapshot` gains `unusual`, and fees and
    // donations are `Pot`s, of 16 bytes, like the total of the SPO voting stake.
    const EXPECTED_HASH: &str = "210befc63f7d325fe0a97755c0b119934641ab1a2585e8c8419a5870a1c78d59";

    if EXPECTED_HASH == "COMPUTE_ON_FIRST_RUN" {
        panic!(
            "Snapshot format hash not yet set. Current hash: {hash_hex}\n\
             Update EXPECTED_HASH in this test with the value above."
        );
    }

    assert_eq!(
        hash_hex,
        EXPECTED_HASH,
        "LedgerStateSnapshot layout for SNAPSHOT_VERSION {} changed.\n\
         \n\
         If this is a genuine format change: bump SNAPSHOT_VERSION in \
         state/snapshot.rs AND update BOTH EXPECTED_HASH and \
         EXPECTED_SNAPSHOT_VERSION in this test to match — two different \
         layouts must never share one SNAPSHOT_VERSION number (that is what \
         `xtask/tests/snapshot_one_bump_invariant.rs` used to catch via `git \
         tag`, and what this pair of constants catches instead, without \
         needing tags or a non-shallow clone).\n\
         \n\
         If this is a fixture-only change (test_fixtures.rs gained or \
         changed a value with no LedgerStateSnapshot field/type change): \
         update EXPECTED_HASH alone.\n\
         \n\
         New hash: {hash_hex}",
        dugite_ledger::LedgerState::snapshot_version(),
    );
}

/// The `SNAPSHOT_VERSION` [`EXPECTED_HASH`] above was computed against.
///
/// This is the direct replacement for
/// `xtask/tests/snapshot_one_bump_invariant.rs` (deleted — its `git
/// tag`-based mechanism for detecting "two different `LedgerStateSnapshot`
/// layouts both claiming the same `SNAPSHOT_VERSION`" was vacuous under CI's
/// shallow `actions/checkout`, which fetches no tags, so the guard had been
/// silently passing on every push since the day it was written).
///
/// The replacement needs no tags and works identically at any clone depth:
/// it pins the hash AND the version number it describes side by side, in one
/// commit, by a human. If `SNAPSHOT_VERSION` moves without this constant
/// moving with it — in EITHER direction, a bump that forgot to update the
/// pair or a layout change that forgot to bump — the assertion below fails
/// with a message naming exactly what to do. `snapshot_format_hash_stability`
/// itself is the layout guard `#1088`'s fix makes trustworthy: before that
/// fix, a multi-entry map field made the hash vary between RUNS of identical
/// code, so pinning a version number to it would have been pinning noise.
#[test]
fn snapshot_hash_is_pinned_to_the_current_snapshot_version() {
    const EXPECTED_SNAPSHOT_VERSION: u8 = 58;

    assert_eq!(
        dugite_ledger::LedgerState::snapshot_version(),
        EXPECTED_SNAPSHOT_VERSION,
        "SNAPSHOT_VERSION changed ({EXPECTED_SNAPSHOT_VERSION} -> {}) without updating \
         this test.\n\
         \n\
         Compute the new layout hash from `snapshot_format_hash_stability`'s failure \
         message (or by temporarily setting its EXPECTED_HASH to a bogus value and \
         re-running), then update BOTH `snapshot_format_hash_stability`'s EXPECTED_HASH \
         and this test's EXPECTED_SNAPSHOT_VERSION together, in the same commit as the \
         SNAPSHOT_VERSION bump.",
        dugite_ledger::LedgerState::snapshot_version(),
    );
}

/// blake2b-256 of the canonical fixture's serialized `LedgerStateSnapshot`: the
/// layout hash `snapshot_format_hash_stability` pins.
fn layout_hash_hex() -> String {
    let snap = LedgerStateSnapshot::from(&canonical_ledger_state());
    let bytes = bincode::serialize(&snap).expect("serialize");
    dugite_primitives::hash::blake2b_256(&bytes)
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Every `(SNAPSHOT_VERSION, layout hash)` pair that has merged to main, in
/// merge order. APPEND ONLY: never edit or remove an entry.
///
/// The pair above (`EXPECTED_HASH` + `EXPECTED_SNAPSHOT_VERSION`) pins one
/// version to one layout, but only within one commit. Two branches that each
/// take version N with different layouts both pass that check: whichever
/// rebases second just rewrites the pair, and N then names two layouts on
/// main, so a node reads the other branch's N snapshot as its own. This
/// registry remembers every pair main has published, so the second branch
/// finds its version already taken and must move to N+1.
///
/// Seeded from the baselines recorded in `snapshot_format_hash_stability`'s
/// comments where one hash maps to one version (32, 33, 37; 38 was extended
/// in place under several hashes and is left out), then 46 as on main before
/// 47.
///
/// The hash covers the fixture as well as the layout. A fixture-only change
/// (`test_fixtures::populated_ledger_state` gained a value, the on-disk format
/// unchanged) therefore also moves it, and this guard cannot tell the two
/// apart. Such a change fails here like a layout change. The rule in
/// `snapshot_format_hash_stability` ("do not bump for a fixture-only move")
/// does not override this guard; a fixture-only change needs a reviewed
/// decision.
const PUBLISHED_LAYOUTS: &[(u8, &str)] = &[
    (
        32,
        "4f914e63503247701e098638d7b2948ed3a1d8d7d0478c7da3e91b1cb706d099",
    ),
    (
        33,
        "4f5f06fba4d024e4c0370f52a3d7f92418dafad8391baf8b04a96126e1e46aaa",
    ),
    (
        37,
        "474c7869c31088f4310932825ca44657df5be7bfebd1da93abf57732b1f72f2e",
    ),
    (
        46,
        "b5961bebb61c6b229fb950fe3c859a3f590ea3f094bdd9a7155cfb4397b22b2c",
    ),
    // #1610: `rupd_pulses`.
    (
        47,
        "bccb3b2918bcebc0f1a58f79f83ed8daa2d58ffab1fd19268876484bd3174469",
    ),
    // #1659: `ProtocolParameters.active_slots_coeff` is an exact `Rational`, not an `f64`.
    (
        48,
        "61e213cffdfdbfaeab0533a88692c57505e9f8584d8837a38b68e4c3b8a97960",
    ),
    // #1762: `PulsingSnapshot.pool_distr`, the SPO voting stake with proposal deposits.
    (
        49,
        "40b6c97c34b96c7c98c3e7aa68d52085032104c0938d91ca95915c8393653f80",
    ),
    // #1761: `PulsingSnapshot.drep_state`, the frozen DRep registrations.
    (
        50,
        "a56026941711227469c05728c816bbd3609496167fa0d16b43c120e022921331",
    ),
    // #1168: `PoolRegistration.metadata_hash`, the registered bytes.
    (
        51,
        "2470467693a10898b36f5fc720f4eca041a49e82d5807f0abe74cc38c0c4f785",
    ),
    // #2119: `LedgerStateSnapshot.blocks_after_voting`, the blocks after the voting deadline.
    (
        52,
        "7c23fd5e8088945c97077b23b86728ab6e0f5a17476788b0d94be5d44fe748f5",
    ),
    // #2142: the layout of 52. `era_starts` of an imported ledger is complete.
    (
        53,
        "7c23fd5e8088945c97077b23b86728ab6e0f5a17476788b0d94be5d44fe748f5",
    ),
    // #2221: the layout of 52. The stake snapshots of an imported ledger keep their own pool owners.
    (
        54,
        "7c23fd5e8088945c97077b23b86728ab6e0f5a17476788b0d94be5d44fe748f5",
    ),
    (
        55,
        "7c23fd5e8088945c97077b23b86728ab6e0f5a17476788b0d94be5d44fe748f5",
    ),
    // The Dijkstra parameters of cardano-node 12.0.1 in `ProtocolParameters.dijkstra` and
    // `ProtocolParamUpdate.dijkstra`.
    (
        56,
        "007c10c04b044cdc6fec6b6f197099471d410a7c4229d1ec953800012fe10112",
    ),
    // `PoolRegistration.bls_key`, `LedgerStateSnapshot.{bls_key_hashes,last_eb_announcement}` and
    // the Leios terms of a stake snapshot.
    (
        57,
        "cdce870a807f9ee029eefa256d8fff6a5c66511a732f4ef3f49a56bc36e2ea4b",
    ),
    // `LedgerStateSnapshot.unusual_certs`, `StakeSnapshot.unusual` and sums without a bound.
    (
        58,
        "210befc63f7d325fe0a97755c0b119934641ab1a2585e8c8419a5870a1c78d59",
    ),
];

/// The current `SNAPSHOT_VERSION` must not be one that main already published
/// with a different layout.
#[test]
fn the_current_snapshot_version_never_names_a_second_layout() {
    let version = dugite_ledger::LedgerState::snapshot_version();
    let hash = layout_hash_hex();
    for (published, published_hash) in PUBLISHED_LAYOUTS {
        assert!(
            *published != version || *published_hash == hash,
            "SNAPSHOT_VERSION {version}: this version already shipped with another layout \
             ({published_hash}); bump to {} and append ({}, \"{hash}\") to PUBLISHED_LAYOUTS.",
            version + 1,
            version + 1,
        );
    }
}

/// The current pair is the registry's last entry, and the registry's versions
/// strictly increase, so a new layout can only be appended at a new version.
#[test]
fn the_current_layout_is_the_last_published_entry() {
    for pair in PUBLISHED_LAYOUTS.windows(2) {
        assert!(
            pair[0].0 < pair[1].0,
            "PUBLISHED_LAYOUTS versions must strictly increase: {} then {}",
            pair[0].0,
            pair[1].0
        );
    }
    let current = (
        dugite_ledger::LedgerState::snapshot_version(),
        layout_hash_hex(),
    );
    let last = PUBLISHED_LAYOUTS
        .last()
        .map(|(v, h)| (*v, h.to_string()))
        .expect("the registry is never empty");
    assert_eq!(
        last, current,
        "the current (SNAPSHOT_VERSION, layout hash) is not the last entry of \
         PUBLISHED_LAYOUTS. A layout change takes the next unused version and appends \
         its pair; earlier entries are never edited."
    );
}

/// Two INDEPENDENT serializations of logically identical state must produce
/// byte-identical output (#1088) — this is the test that actually proves the
/// fix, rather than re-asserting a fixed hash constant.
///
/// `snapshot_format_hash_stability` pins a single serialization's hash and
/// so cannot, by itself, distinguish "this hash is deterministic" from "this
/// hash happens to be what one process produced". The two calls below are
/// enough to catch that gap WITHOUT a second hand-maintained fixture builder
/// (which would have to be kept in sync with `populated_ledger_state`
/// forever, and drift is exactly how #1088-shaped bugs hide): `std`'s
/// `RandomState::new()` increments a thread-local counter on every call
/// (`k0.wrapping_add(1)`, `library/std/src/collections/hash/map.rs`), so two
/// SEPARATE `LedgerState::new()` calls in the same test process build their
/// `HashMap`s from DIFFERENT seeds — same logical content, same insertion
/// order, still a different underlying hash function per call. A
/// `HashMap`/`imbl::HashMap` field that survived the ordering fix would
/// therefore (overwhelmingly likely, across the ~40 affected fields) iterate
/// differently between the two calls and produce different bytes.
///
/// Proven RED by disarming the fix before writing this test: reverting a
/// single field's wire type from `BTreeMap` back to `HashMap` — see the
/// commit history for #1088 — made this fail on the very first run, with no
/// retry needed. A flaky RED here would mean the seed argument above does
/// not hold in practice; it held.
#[test]
fn snapshot_bytes_are_independent_of_insertion_order() {
    let state_a = dugite_ledger::state::test_fixtures::populated_ledger_state();
    let state_b = dugite_ledger::state::test_fixtures::populated_ledger_state();

    let bytes_a = bincode::serialize(&LedgerStateSnapshot::from(&state_a)).expect("serialize a");
    let bytes_b = bincode::serialize(&LedgerStateSnapshot::from(&state_b)).expect("serialize b");

    assert_eq!(
        bytes_a, bytes_b,
        "two independently-built LedgerState values with identical logical content \
         serialized to DIFFERENT bytes — a map or set reachable from \
         LedgerStateSnapshot is still writing in hash-iteration order instead of key \
         order (std::collections::hash_map::RandomState reseeds every HashMap::new() \
         call, so this catches it even within one process/thread)"
    );
}

/// Verify the snapshot header format (magic + version + checksum).
#[test]
fn snapshot_save_load_round_trip() {
    let state = canonical_ledger_state();
    let dir = tempfile::tempdir().expect("create temp dir");
    let path = dir.path().join("test_snapshot.bin");

    state.save_snapshot(&path).expect("save snapshot");

    let loaded = LedgerState::load_snapshot(&path).expect("load snapshot");

    // Compare key fields
    assert_eq!(state.epoch, loaded.epoch);
    assert_eq!(state.era, loaded.era);
    assert_eq!(
        state.era_starts, loaded.era_starts,
        "the era starts survive a snapshot round trip (#1323)"
    );
    assert!(!loaded.era_starts.is_empty(), "the fixture carries starts");
    assert_eq!(state.epochs.treasury, loaded.epochs.treasury);
    assert_eq!(state.epochs.reserves, loaded.epochs.reserves);
    assert_eq!(state.epoch_length, loaded.epoch_length);
    assert_eq!(
        state.consensus.evolving_nonce,
        loaded.consensus.evolving_nonce
    );
    assert_eq!(state.consensus.epoch_nonce, loaded.consensus.epoch_nonce);
}

/// Pool metadata hashes that are not 32 bytes long survive the file, in the current, the future
/// and the snapshotted registrations.
#[test]
fn pool_metadata_hashes_of_any_length_survive_a_snapshot() {
    use std::sync::Arc;
    let mut state = canonical_ledger_state();
    let pools: Vec<_> = state.certs.pool_params.keys().copied().collect();
    assert!(pools.len() >= 2);
    let template = state.certs.pool_params[&pools[0]].clone();
    let with_hash = |i: usize, len: usize| {
        let mut reg = template.clone();
        reg.pool_id = pools[i];
        reg.metadata_url = Some("https://p.example".to_string());
        reg.metadata_hash = Some(vec![0xab; len]);
        (pools[i], reg)
    };
    state.certs.pool_params = Arc::new([with_hash(0, 0), with_hash(1, 20)].into());
    state.certs.future_pool_params = [with_hash(0, 31), with_hash(1, 64)].into_iter().collect();
    let mark = state.epochs.snapshots.mark.as_mut().expect("a mark");
    mark.pool_params = Arc::new([with_hash(0, 33)].into());

    let dir = tempfile::tempdir().expect("create temp dir");
    let path = dir.path().join("test_snapshot.bin");
    state.save_snapshot(&path).expect("save snapshot");
    let loaded = LedgerState::load_snapshot(&path).expect("load snapshot");
    assert_eq!(loaded.certs.pool_params, state.certs.pool_params);
    assert_eq!(
        loaded.certs.future_pool_params,
        state.certs.future_pool_params
    );
    assert_eq!(
        loaded.epochs.snapshots.mark.as_ref().unwrap().pool_params,
        state.epochs.snapshots.mark.as_ref().unwrap().pool_params
    );
}

/// Verify that the snapshot file starts with the expected header.
#[test]
fn snapshot_file_has_correct_header() {
    let state = canonical_ledger_state();
    let dir = tempfile::tempdir().expect("create temp dir");
    let path = dir.path().join("test_snapshot.bin");

    state.save_snapshot(&path).expect("save snapshot");

    let raw = std::fs::read(&path).expect("read snapshot");
    assert!(raw.len() >= 37, "snapshot file too small");
    assert_eq!(&raw[0..4], b"DUGT", "missing DUGT magic");
    assert!(raw[4] > 0 && raw[4] < 128, "invalid version byte");
}
