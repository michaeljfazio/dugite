//! The Shelley genesis `slotLength` is a `NominalDiffTimeMicro`: microsecond precision, so a
//! sub-second slot length such as `0.2` is valid and EXACT. These tests build the real
//! `Node` on a genesis written by `cardano-cli 11.7 create-testnet-data` with
//! `slotLength: 0.2`, and read the era history, the slot config, the query snapshot and the
//! encoded query replies it ends up with.
//!
//! Haskell, cardano-ledger `95b369053fd3` `Shelley/Genesis.hs` L264-300 (`NominalDiffTimeMicro`,
//! `deriving newtype FromJSON` through aeson's `Fixed E6`) and L316 (`sgSlotLength`);
//! ouroboros-consensus-cardano 0.26.0.3 `Shelley/Ledger/Ledger.hs` L168 (`eraSlotLength =
//! mkSlotLength $ fromNominalDiffTimeMicro $ sgSlotLength genesis`); cardano-slotting `Time.hs`
//! L125-129 and L156-163 (a slot length goes on the wire as whole milliseconds, truncated).
//!
//! Expected values are derived from the definitions, in exact picoseconds, not from dugite's
//! functions: `slotToWallclock slot = start + (slot - eraStartSlot) * eraSlotLength` and
//! `wallclockToSlot t = eraStartSlot + floor((t - start) / eraSlotLength)`
//! (`HardFork/History/Qry.hs`), with `eraSlotLength = 0.2 s = 200_000_000_000 ps`.

use dugite_primitives::time::{SlotNo, SystemStart};

use super::era_tag_tests::build_node;

const POINT_TWO: &str =
    include_str!("../../tests/fixtures/cardano-cli-11.7-genesis-0.2s/shelley-genesis.json");

async fn node_on(genesis_json: &str) -> (super::Node, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("shelley-genesis.json"), genesis_json).expect("write");
    let node = build_node(dir.path(), dugite_storage::StorageConfig::default());
    (node, dir)
}

fn system_start() -> SystemStart {
    SystemStart {
        utc_time: chrono::DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_zero_point_two_second_genesis_loads_and_its_era_history_is_exact() {
    let (node, _dir) = node_on(POINT_TWO).await;
    let g = node.shelley_genesis.as_ref().expect("the genesis loads");
    assert_eq!(g.slot_length.micros(), 200_000);

    let eh = node.era_history.read().await;
    let start = system_start();
    // slotToWallclock: slot * 0.2 s, exactly.
    for (slot, millis_after_start) in [
        (0u64, 0i64),
        (1, 200),
        (5, 1_000),
        (7, 1_400),
        (500, 100_000),
    ] {
        let t = eh
            .slot_to_wallclock(SlotNo(slot), &start)
            .expect("in range");
        assert_eq!(
            t.signed_duration_since(start.utc_time).num_milliseconds(),
            millis_after_start,
            "slot {slot}"
        );
    }
    // wallclockToSlot: floor(t / 0.2 s). A sub-millisecond amount before a boundary is the
    // slot before it (a millisecond-truncating clock would have said the boundary slot).
    let at = |nanos: i64| start.utc_time + chrono::Duration::nanoseconds(nanos);
    assert_eq!(
        eh.wallclock_to_slot(at(1_000_000_000), &start).unwrap(),
        SlotNo(5)
    );
    assert_eq!(
        eh.wallclock_to_slot(at(999_999_999), &start).unwrap(),
        SlotNo(4)
    );
    assert_eq!(
        eh.wallclock_to_slot(at(199_999_999), &start).unwrap(),
        SlotNo(0)
    );
    assert_eq!(
        eh.wallclock_to_slot(at(200_000_000), &start).unwrap(),
        SlotNo(1)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_slot_config_keeps_the_exact_slot_length_and_the_persisted_layout() {
    let (node, _dir) = node_on(POINT_TWO).await;
    let ls = node.ledger_state.read().await;
    assert_eq!(ls.slot_config.slot_length_micros(), 200_000);
    // The persisted field is the truncated millisecond view, as before.
    assert_eq!(ls.slot_config.slot_length, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_query_replies_carry_the_exact_slot_length() {
    use crate::node::n2c_query::encoding::encode_query_result;
    use crate::node::n2c_query::protocol::handle_genesis_config;

    let (node, _dir) = node_on(POINT_TWO).await;
    node.update_query_state().await;
    let handler = node.query_handler.read().await;
    let state = handler.state();
    assert_eq!(
        state.genesis_config.as_ref().unwrap().slot_length_micros,
        200_000
    );

    // GetGenesisConfig: `slotLength` is `Fixed E6`, an integer count of microseconds, at
    // index 8 of the CompactGenesis array.
    let bytes = encode_query_result(&handle_genesis_config(state, 16));
    let mut d = minicbor::Decoder::new(&bytes);
    d.array().unwrap(); // MsgResult
    d.u32().unwrap(); // 4
    d.array().unwrap(); // HFC success wrapper
    assert_eq!(d.array().unwrap(), Some(15));
    for _ in 0..8 {
        d.skip().unwrap();
    }
    assert_eq!(
        d.u64().unwrap(),
        200_000,
        "slotLength on the wire, microseconds"
    );

    // GetInterpreter / era history: the era's slot length goes on the wire as WHOLE
    // MILLISECONDS, truncated (`slotLengthToMillisec`): 0.2 s is 200.
    let eh = node.era_history.read().await;
    let ls = node.ledger_state.read().await;
    let summaries = node.build_era_summaries(&ls, &eh);
    assert_eq!(summaries.last().unwrap().slot_length_ms, 200);
}

/// A slot length that is not a whole number of milliseconds keeps its microseconds in the
/// slot config and truncates only on the wire, as Haskell does.
#[tokio::test(flavor = "multi_thread")]
async fn a_sub_millisecond_part_is_kept_internally_and_truncated_on_the_wire() {
    let json = POINT_TWO.replacen("\"slotLength\": 0.2", "\"slotLength\": 0.0125", 1);
    assert_ne!(
        json, POINT_TWO,
        "the fixture's slotLength line was replaced"
    );
    let (node, _dir) = node_on(&json).await;
    assert_eq!(
        node.shelley_genesis.as_ref().unwrap().slot_length.micros(),
        12_500
    );
    let eh = node.era_history.read().await;
    let start = system_start();
    // 8 slots = exactly 100 ms; a millisecond-rounded 12 ms/slot would say 96.
    let t = eh.slot_to_wallclock(SlotNo(8), &start).unwrap();
    assert_eq!(
        t.signed_duration_since(start.utc_time).num_milliseconds(),
        100
    );
    // wallclockToSlot at exactly one slot (12.5 ms): slot 1, not the 12 ms truncation's 0.
    let at = start.utc_time + chrono::Duration::microseconds(12_500);
    assert_eq!(eh.wallclock_to_slot(at, &start).unwrap(), SlotNo(1));
    let ls = node.ledger_state.read().await;
    assert_eq!(ls.slot_config.slot_length_micros(), 12_500);
    assert_eq!(ls.slot_config.slot_length, 12);
    let summaries = node.build_era_summaries(&ls, &eh);
    assert_eq!(
        summaries.last().unwrap().slot_length_ms,
        12,
        "wire: truncated"
    );
}

/// The forging check must run at least once per slot, or a sub-second devnet's leader slots
/// between two checks are never looked at. It was a fixed one second.
#[test]
fn the_forge_check_runs_once_per_slot_but_never_slower_than_a_second() {
    use std::time::Duration;
    let tick = super::forge_tick_period;
    assert_eq!(tick(Some(200_000)), Duration::from_millis(200));
    assert_eq!(tick(Some(12_500)), Duration::from_micros(12_500));
    // Every real network: exactly the old one second.
    assert_eq!(tick(Some(1_000_000)), Duration::from_secs(1));
    assert_eq!(tick(None), Duration::from_secs(1));
    // A slot longer than a second is still checked every second.
    assert_eq!(tick(Some(20_000_000)), Duration::from_secs(1));
}

/// Existing networks: the three real Shelley genesis files hold `slotLength: 1`, which is
/// 1_000_000 µs, and everything derived from it is what it was when the slot length was a
/// whole number of seconds / milliseconds: the slot config (persisted layout included) and
/// the era history's slot/time conversions, checked against the old integer-millisecond
/// arithmetic written out independently here.
#[test]
fn a_one_second_genesis_gives_the_values_it_always_did() {
    use dugite_consensus::era_history::{EraHistory, EraParams};

    // (network, shelley transition epoch, byron slot ms, byron epoch size)
    for (name, transition_epoch, byron_slot_ms, byron_epoch_size) in [
        ("mainnet", 208u64, 20_000u64, 21_600u64),
        ("preprod", 4, 20_000, 21_600),
        ("preview", 0, 20_000, 4_320),
    ] {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../config")
            .join(name)
            .join("shelley-genesis.json");
        let (g, _) = crate::genesis::ShelleyGenesis::load_with_hash(&path).unwrap();
        assert_eq!(g.slot_length.micros(), 1_000_000, "{name}");

        let zero_slot = transition_epoch * byron_epoch_size;
        let start_ms = chrono::DateTime::parse_from_rfc3339(&g.system_start)
            .unwrap()
            .timestamp_millis() as u64;
        let sc = g.slot_config(transition_epoch, byron_epoch_size, byron_slot_ms);
        assert_eq!(sc.zero_slot, zero_slot, "{name}");
        assert_eq!(sc.zero_time, start_ms + zero_slot * byron_slot_ms, "{name}");
        assert_eq!(sc.slot_length, 1_000, "{name}: persisted field unchanged");
        assert_eq!(sc.slot_length_micros(), 1_000_000, "{name}");

        let eh = EraHistory::from_genesis(
            EraParams {
                epoch_size: byron_epoch_size,
                slot_length_micros: byron_slot_ms * 1_000,
                safe_zone: 100,
                genesis_window: 100,
            },
            EraParams {
                epoch_size: g.epoch_length,
                slot_length_micros: g.slot_length.micros(),
                safe_zone: 100,
                genesis_window: 100,
            },
            transition_epoch,
        );
        let start = SystemStart {
            utc_time: chrono::DateTime::parse_from_rfc3339(&g.system_start)
                .unwrap()
                .with_timezone(&chrono::Utc),
        };
        for slot in [
            0u64,
            1,
            4_319,
            21_599,
            zero_slot,
            zero_slot + 1,
            zero_slot + 86_400,
        ] {
            // The old formula, in whole milliseconds: Byron slots before the transition
            // at the Byron slot length, Shelley slots after it at 1000 ms.
            let expected_ms = if slot < zero_slot {
                slot * byron_slot_ms
            } else {
                zero_slot * byron_slot_ms + (slot - zero_slot) * 1_000
            };
            let got = eh.slot_to_wallclock(SlotNo(slot), &start).unwrap();
            assert_eq!(
                got.signed_duration_since(start.utc_time).num_milliseconds() as u64,
                expected_ms,
                "{name} slot {slot}"
            );
            // And back: the slot at that instant is the slot.
            assert_eq!(
                eh.wallclock_to_slot(got, &start).unwrap(),
                SlotNo(slot),
                "{name} slot {slot}"
            );
        }
    }
}
