//! The era history a node starts with (#1238).
//!
//! `Node::new` seeded the HFC era history from a per-network transition table up
//! to the genesis ledger's placeholder era (`Conway`). On preprod the table put
//! Allegra, Mary and Alonzo at epoch 0, before the Shelley start at epoch 4, so
//! a start with debug assertions panicked in `EraHistory::record_era_transition`.
//! These tests start a real `Node` for each known network on a temporary
//! database (the test profile has debug assertions on).

use dugite_primitives::era::Era;

use super::era_tag_tests::try_build_node_for_magic;

/// Shelley genesis with the real shape of `magic`'s network.
pub(super) fn genesis_json(epoch_length: u64, k: u64) -> String {
    genesis_json_with_slot_length(epoch_length, k, "1")
}

/// [`genesis_json`] with `slotLength` written as `slot_length` (the JSON number's text).
fn genesis_json_with_slot_length(epoch_length: u64, k: u64, slot_length: &str) -> String {
    format!(
        r#"{{
  "systemStart": "2022-06-01T00:00:00Z",
  "networkMagic": 1,
  "networkId": "Testnet",
  "activeSlotsCoeff": 0.05,
  "securityParam": {k},
  "epochLength": {epoch_length},
  "slotLength": {slot_length},
  "maxLovelaceSupply": 45000000000000000,
  "maxKESEvolutions": 62,
  "slotsPerKESPeriod": 129600,
  "genDelegs": {{}}, "initialFunds": {{}}, "updateQuorum": 5,
  "protocolParams": {{
    "extraEntropy": {{ "tag": "NeutralNonce" }}, "decentralisationParam": 0, "minFeeA": 44, "minFeeB": 155381, "maxBlockBodySize": 65536,
    "maxTxSize": 16384, "maxBlockHeaderSize": 1100, "keyDeposit": 2000000,
    "poolDeposit": 500000000, "minPoolCost": 340000000, "eMax": 18,
    "nOpt": 150, "a0": 0.3, "rho": 0.003, "tau": 0.2,
    "protocolVersion": {{ "major": 2, "minor": 0 }}
  }}
}}"#
    )
}

/// A fresh start on every known network does not panic and begins as Byron then
/// Shelley (preprod and mainnet) or Shelley only on its Byron-less start
/// (preview): no era transition is assumed before a block applies.
#[tokio::test(flavor = "multi_thread")]
async fn a_fresh_start_seeds_no_era_transitions_on_any_known_network() {
    for (magic, epoch_length, k) in [
        (1u64, 432_000u64, 2160u64),
        (764_824_073, 432_000, 2160),
        (2, 86_400, 432),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("shelley-genesis.json"),
            genesis_json(epoch_length, k),
        )
        .expect("write genesis");
        let node =
            try_build_node_for_magic(dir.path(), dugite_storage::StorageConfig::default(), magic)
                .unwrap_or_else(|e| panic!("magic {magic}: Node::new failed: {e:#}"));
        let eh = node.era_history.read().await;
        assert_eq!(
            eh.current_era(),
            Era::Shelley,
            "magic {magic}: a fresh chain has crossed no era transition"
        );
        assert_eq!(eh.len(), 2, "magic {magic}: Byron and Shelley only");
    }
}

// ── A sub-second Shelley slot length (#1424) ─────────────────────────────────
//
// cardano-ledger rev 95b369053fd3 `Shelley/Genesis.hs`: `sgSlotLength :: !NominalDiffTimeMicro`
// (L316), parsed by `obj .: "slotLength"` (L506) through `Micro`'s `FromJSON` (L264-267), so
// `0.2` is 200 000 microseconds. Consensus builds the Shelley era's `EraParams` with
// `mkSlotLength (fromNominalDiffTimeMicro sgSlotLength)`, its era history converts
// `slot ↦ eraStart + (slot - eraStartSlot) × slotLength`, and the era history's wire form is
// `slotLengthToMillisec` (cardano-slotting `Cardano/Slotting/Time.hs` L156-165): 200.

/// A node starts from a 0.2 s genesis (it refused to: the file did not parse), and every
/// consumer of the slot length holds 200 ms exactly: the era history (slot ↔ time, its wire
/// `slot_length_ms`), the ledger's Plutus slot configuration, the forge ticker and the
/// `GetGenesisConfig` snapshot. The 1 s genesis is the control: unchanged.
#[tokio::test(flavor = "multi_thread")]
async fn a_sub_second_slot_length_reaches_every_consumer_exactly() {
    use dugite_primitives::time::{SlotNo, SystemStart};
    for (text, ms) in [("0.2", 200u64), ("1", 1_000)] {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("shelley-genesis.json"),
            genesis_json_with_slot_length(86_400, 432, text),
        )
        .expect("write genesis");
        let node =
            try_build_node_for_magic(dir.path(), dugite_storage::StorageConfig::default(), 2)
                .unwrap_or_else(|e| panic!("slotLength {text}: Node::new failed: {e:#}"));

        let start = SystemStart {
            utc_time: chrono::DateTime::parse_from_rfc3339("2022-06-01T00:00:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
        };
        let eh = node.era_history.read().await;
        let shelley = eh
            .entries()
            .iter()
            .find(|e| e.era == Era::Shelley)
            .expect("a Shelley era");
        assert_eq!(shelley.params.slot_length_ms, ms, "slotLength {text}");
        let s0 = shelley.start.slot;
        // eraStart + 7 slots.
        let t7 = eh.slot_to_wallclock(SlotNo(s0 + 7), &start).unwrap();
        let era_start = eh.slot_to_wallclock(SlotNo(s0), &start).unwrap();
        assert_eq!(
            (t7 - era_start).num_milliseconds(),
            7 * ms as i64,
            "slotLength {text}: slot to time"
        );
        // Half a slot in is still that slot; the next slot starts exactly one length later.
        let mid = t7 + chrono::Duration::milliseconds(ms as i64 / 2);
        assert_eq!(eh.wallclock_to_slot(mid, &start).unwrap(), SlotNo(s0 + 7));
        let next = t7 + chrono::Duration::milliseconds(ms as i64);
        assert_eq!(eh.wallclock_to_slot(next, &start).unwrap(), SlotNo(s0 + 8));
        drop(eh);

        assert_eq!(
            node.ledger_state.read().await.slot_config.slot_length as u64,
            ms,
            "slotLength {text}: the Plutus slot configuration"
        );
        assert_eq!(
            super::forge_tick_period(node.shelley_genesis.as_ref().map(|g| g.slot_length)),
            std::time::Duration::from_millis(ms),
            "slotLength {text}: one forge tick per slot"
        );
        node.update_query_state().await;
        let qh = node.query_handler.read().await;
        let micros = ms * 1_000;
        assert_eq!(qh.state().slot_length_micros, micros, "slotLength {text}");
        assert_eq!(
            qh.state()
                .genesis_config
                .as_ref()
                .expect("GetGenesisConfig snapshot")
                .slot_length_micros,
            micros,
            "slotLength {text}: GetGenesisConfig's sgSlotLength"
        );
    }
}

/// The forge tick is one slot, capped at one second: a 0.2 s slot ticks every 0.2 s, a
/// 1 s slot every second, and a 2 s or 20 s slot still every second, so an unaligned
/// ticker is never more than a second late for a slot.
#[test]
fn the_forge_tick_is_one_slot_at_most_one_second() {
    use dugite_primitives::time::GenesisSlotLength;
    use std::time::Duration;
    for (micros, tick) in [
        (200_000u64, Duration::from_millis(200)),
        (1_000_000, Duration::from_secs(1)),
        (2_000_000, Duration::from_secs(1)),
        (20_000_000, Duration::from_secs(1)),
    ] {
        let s = GenesisSlotLength::from_micros(micros).unwrap();
        assert_eq!(super::forge_tick_period(Some(s)), tick, "{micros} µs");
    }
    assert_eq!(super::forge_tick_period(None), Duration::from_secs(1));
}

// ── The history follows the ledger (#1238 review) ───────────────────────────

use dugite_network::{TxValidationError, TxValidator};
use tokio::sync::watch;

use super::era_tag_tests::Harness;
use super::serve::LedgerTxValidator;

/// The validator the node hands N2C, N2N and RPC, over the node's own ledger and
/// era history.
fn node_validator(h: &Harness) -> LedgerTxValidator {
    LedgerTxValidator {
        ledger: h.node.ledger_state.clone(),
        slot_config: dugite_ledger::plutus::SlotConfig {
            zero_time: 0,
            zero_slot: 0,
            slot_length: 1000,
            safe_zone_horizon_slot: None,
        },
        metrics: h.node.metrics.clone(),
        mempool: None,
        network: dugite_primitives::network::NetworkId::Testnet,
        era_history: h.node.era_history.clone(),
    }
}

/// `(era, start epoch)` of every entry of the node's era history.
async fn history_of(h: &Harness) -> Vec<(Era, u64)> {
    h.node
        .era_history
        .read()
        .await
        .entries()
        .iter()
        .map(|e| (e.era, e.start.epoch))
        .collect()
}

/// B1: a fresh devnet (magic 42, Conway from epoch 0). The genesis ledger's era
/// is a placeholder, so the first Conway block records no transition; the era
/// history used to stay at Shelley and `validate_tx` answered every Conway
/// submission with `HardForkApplyTxErrWrongEra`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fresh_devnet_admits_a_conway_transaction_after_its_first_block() {
    let mut h = Harness::new_with(10, 40, dugite_storage::StorageConfig::default()).await;
    let _ = h.bootstrap(Era::Conway, 10).await;
    assert_eq!(
        h.node.era_history.read().await.current_era(),
        Era::Conway,
        "the history follows the ledger"
    );
    let v = node_validator(&h);
    let conway = Era::Conway.to_era_index() as u16;
    // Garbage bytes: the point is that the WIRE-ERA check passes and the
    // verdict is about the bytes, not the era.
    match v.validate_tx(conway, &[0xff, 0x00]) {
        Err(TxValidationError::HardForkApplyTxErrWrongEra { .. }) => {
            panic!("a Conway transaction on a Conway ledger is not a wrong-era submission")
        }
        Err(TxValidationError::DecodeFailed { .. }) => {}
        other => panic!("expected a decode failure, got {other:?}"),
    }
}

/// The two era-history views a node serves must not be confused: `GetInterpreter` ends the
/// FINAL era at its safe-zone horizon (`with_final_era_horizon`), but `GetEraStart` for the next
/// era is `Nothing` unless a hard fork is KNOWN (consensus `SituatedNext`), and a horizon is not
/// a transition. Driven through the node's own builders and the real query handler.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn get_era_start_for_the_next_era_is_not_the_safe_zone_horizon() {
    use crate::node::n2c_query::{NodeStateSnapshot, QueryHandler, QueryResult};
    let mut h = Harness::new_with(10, 40, dugite_storage::StorageConfig::default()).await;
    let _ = h.bootstrap(Era::Conway, 10).await;
    let (summaries, known) = {
        let ls = h.node.ledger_state.read().await;
        let eh = h.node.era_history.read().await;
        (
            h.node.build_era_summaries_with(&ls, &eh, None),
            crate::node::query::known_era_transition(&eh),
        )
    };
    let conway = Era::Conway.to_era_index();
    assert!(
        summaries.last().and_then(|s| s.end.as_ref()).is_some(),
        "GetInterpreter ends the final era at the horizon"
    );
    assert!(known.is_none(), "no hard fork is known on this chain");

    let mut handler = QueryHandler::new(11);
    handler.update_state(NodeStateSnapshot {
        era: conway,
        era_summaries: summaries,
        known_era_transition: known,
        ..Default::default()
    });
    // `[3, [0, [1, [0], era]]]`: `QueryAnytime GetEraStart` for the era after Conway.
    let query = [
        0x82,
        0x03,
        0x82,
        0x00,
        0x83,
        0x01,
        0x81,
        0x00,
        (conway + 1) as u8,
    ];
    match handler.handle_query_cbor(&query) {
        QueryResult::EraStart(None) => {}
        other => panic!("the next era has no known start, got {other:?}"),
    }
}

/// A hard fork the ledger KNOWS is coming (`TransitionKnown`) ends the current era at the fork
/// epoch and starts the next era there, instead of ending the current era at its safe-zone
/// horizon (which can lie past the fork) with no next era (#1609).
///
/// ouroboros-consensus release-5.4.0.1 `HardFork/Combinator/State/Infra.hs` L212-240
/// (`reconstructSummary`, `TransitionKnown`); `Shelley/ShelleyHFC.hs` L244-246
/// (`TriggerHardForkAtEpoch epoch -> Just epoch`). Driven through the node's own builders and
/// the real query handler: `GetInterpreter` and `GetEraStart`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_known_hard_fork_ends_the_era_at_the_fork_epoch_and_starts_the_next() {
    use crate::node::n2c_query::{NodeStateSnapshot, QueryHandler, QueryResult};
    let mut h = Harness::new_with(10, 40, dugite_storage::StorageConfig::default()).await;
    let _ = h.bootstrap(Era::Conway, 10).await;
    let fork_epoch = {
        let mut ls = h.node.ledger_state.write().await;
        let fork_epoch = ls.epoch.0 + 3;
        ls.set_hard_fork_triggers([(Era::Dijkstra, fork_epoch)].into_iter().collect());
        fork_epoch
    };
    assert_eq!(h.node.known_hard_fork_epoch().await, Some(fork_epoch));

    let (summaries, known) = {
        let ls = h.node.ledger_state.read().await;
        let eh = h.node.era_history.read().await;
        (
            h.node.build_era_summaries_with(&ls, &eh, Some(fork_epoch)),
            crate::node::query::known_era_end_bound(&eh, fork_epoch),
        )
    };
    let (conway, dijkstra) = (
        &summaries[summaries.len() - 2],
        &summaries[summaries.len() - 1],
    );
    let end = conway.end.as_ref().expect("Conway ends at the fork");
    assert_eq!(end.epoch, fork_epoch);
    assert_eq!(
        end.slot,
        conway.start_slot + (fork_epoch - conway.start_epoch) * conway.epoch_size
    );
    // The next era starts exactly where the current one ends, with the same parameters, and is
    // bounded by its own safe zone from that start.
    assert_eq!(
        (
            dijkstra.start_slot,
            dijkstra.start_epoch,
            dijkstra.start_time_pico
        ),
        (end.slot, end.epoch, end.time_pico)
    );
    assert_eq!(dijkstra.epoch_size, conway.epoch_size);
    assert_eq!(dijkstra.safe_zone, conway.safe_zone);
    let dijkstra_end = dijkstra
        .end
        .as_ref()
        .expect("the next era is bounded by its safe zone");
    let safe_epochs = dijkstra.safe_zone.div_ceil(dijkstra.epoch_size);
    assert_eq!(dijkstra_end.epoch, dijkstra.start_epoch + safe_epochs);
    assert_eq!(
        known.as_ref().map(|b| (b.slot, b.epoch)),
        Some((end.slot, end.epoch))
    );

    // The real handler: GetInterpreter reports both, GetEraStart(Dijkstra) the fork bound.
    let mut handler = QueryHandler::new(11);
    handler.update_state(NodeStateSnapshot {
        era: Era::Conway.to_era_index(),
        era_summaries: summaries.clone(),
        known_era_transition: known,
        ..Default::default()
    });
    // `[3, [0, [1, [0], era]]]`: `QueryAnytime GetEraStart` for the era after Conway.
    let query = [
        0x82,
        0x03,
        0x82,
        0x00,
        0x83,
        0x01,
        0x81,
        0x00,
        Era::Dijkstra.to_era_index() as u8,
    ];
    match handler.handle_query_cbor(&query) {
        QueryResult::EraStart(Some(b)) => assert_eq!((b.slot, b.epoch), (end.slot, end.epoch)),
        other => panic!("a known fork has a known start, got {other:?}"),
    }
    // `[3, [0, [2, [0]]]]`: `QueryHardFork GetInterpreter`.
    match handler.handle_query_cbor(&[0x82, 0x03, 0x82, 0x00, 0x82, 0x02, 0x81, 0x00]) {
        QueryResult::EraHistory(got) => assert_eq!(got.len(), summaries.len()),
        other => panic!("GetInterpreter, got {other:?}"),
    }
}

/// Without a known fork nothing changes: the final era is bounded by its safe zone, one entry.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_known_hard_fork_leaves_one_final_era() {
    let mut h = Harness::new_with(10, 40, dugite_storage::StorageConfig::default()).await;
    let _ = h.bootstrap(Era::Conway, 10).await;
    assert_eq!(h.node.known_hard_fork_epoch().await, None);
    let ls = h.node.ledger_state.read().await;
    let eh = h.node.era_history.read().await;
    let summaries = h.node.build_era_summaries_with(&ls, &eh, None);
    assert_eq!(
        summaries.len(),
        eh.to_era_summary_exports().len(),
        "no era is added without a known fork"
    );
    assert!(
        summaries.iter().all(|s| s.end.is_some()),
        "the final era is bounded by its safe zone"
    );
}

/// A definite update to `major`, through the real governance state.
async fn set_definite_future_pparams(h: &Harness, major: u64) {
    use dugite_ledger::state::FuturePParams;
    let mut ls = h.node.ledger_state.write().await;
    let mut pp = ls.epochs.protocol_params.clone();
    pp.protocol_version_major = major;
    std::sync::Arc::make_mut(&mut ls.gov.governance).future_pparams =
        FuturePParams::DefinitePParamsUpdate(Box::new(pp));
}

/// Extend the selected chain by one block per slot in `slots` (ascending, above the tip) and move
/// the ledger tip with it.
async fn extend_chain_at(h: &Harness, slots: impl IntoIterator<Item = u64>) {
    use dugite_primitives::block::Point;
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::time::{BlockNo, SlotNo};
    for slot in slots {
        let (tip_slot, mut block_no, prev) = {
            let ls = h.node.ledger_state.read().await;
            match &ls.tip.point {
                Point::Specific(s, hash) => (s.0, ls.tip.block_number.0, *hash),
                Point::Origin => panic!("bootstrapped"),
            }
        };
        assert!(
            slot > tip_slot,
            "slot {slot} is not above the tip {tip_slot}"
        );
        block_no += 1;
        let mut hb = [0u8; 32];
        hb[..8].copy_from_slice(&slot.to_be_bytes());
        hb[8] = 0xEE;
        let hash = Hash32::from_bytes(hb);
        h.node
            .chain_db
            .write()
            .await
            .add_block(hash, SlotNo(slot), BlockNo(block_no), prev, vec![0u8; 8])
            .unwrap();
        let mut ls = h.node.ledger_state.write().await;
        ls.tip.point = Point::Specific(SlotNo(slot), hash);
        ls.tip.block_number = BlockNo(block_no);
    }
}

/// The version trigger: `shelleyTransition` needs a DEFINITE update to the next era's first
/// protocol-version major AND `shelleyAfterVoting >= k` (ShelleyHFC.hs L219-226). The count is
/// the selected chain's blocks at or after the voting deadline, up to the ledger tip.
///
/// k = 5 on the harness's 100-slot epoch and f = 0.5: the stability window is
/// `ceil(3k/f) = 30`, so the deadline (`100 - 2 * 30`) is slot 40, well past the epoch start. The
/// block AT the deadline counts, the ones before it do not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_version_trigger_is_known_only_after_k_blocks_past_the_voting_deadline() {
    let mut h = Harness::new_with(10, 5, dugite_storage::StorageConfig::default()).await;
    let _ = h.bootstrap(Era::Conway, 10).await;
    set_definite_future_pparams(&h, 12).await;
    let (k, deadline, epoch, tip_slot) = {
        let ls = h.node.ledger_state.read().await;
        (
            ls.security_param,
            ls.after_voting_window_start(),
            ls.epoch.0,
            ls.tip.point.slot().unwrap().0,
        )
    };
    assert_eq!(
        (k, deadline),
        (5, 40),
        "stability window 30, deadline 100 - 60"
    );
    assert!(
        tip_slot + 2 < deadline,
        "the bootstrap block is before the deadline"
    );

    // Two blocks BEFORE the deadline: they do not count.
    extend_chain_at(&h, [deadline - 2, deadline - 1]).await;
    assert_eq!(
        h.node.known_hard_fork_epoch().await,
        None,
        "nothing past the deadline"
    );
    // The first block AT the deadline counts (`slot >= deadline`): k - 1 of them is not enough.
    extend_chain_at(&h, deadline..deadline + k - 1).await;
    assert_eq!(h.node.known_hard_fork_epoch().await, None, "k - 1 blocks");
    extend_chain_at(&h, [deadline + k - 1]).await;
    assert_eq!(
        h.node.known_hard_fork_epoch().await,
        Some(epoch + 1),
        "k blocks"
    );

    // A merely POTENTIAL update, or one to a major that is not Dijkstra's FIRST (the same era's,
    // or one past it), is not this fork.
    for major in [11u64, 13] {
        set_definite_future_pparams(&h, major).await;
        assert_eq!(h.node.known_hard_fork_epoch().await, None, "major {major}");
    }
    {
        use dugite_ledger::state::FuturePParams;
        let mut ls = h.node.ledger_state.write().await;
        let mut pp = ls.epochs.protocol_params.clone();
        pp.protocol_version_major = 12;
        std::sync::Arc::make_mut(&mut ls.gov.governance).future_pparams =
            FuturePParams::PotentialPParamsUpdate(Some(Box::new(pp)));
    }
    assert_eq!(
        h.node.known_hard_fork_epoch().await,
        None,
        "not yet definite"
    );
}

/// `shelleyAfterVoting` is reset at every epoch tick (Ledger.hs L554-559), so blocks of the
/// previous epoch never count, even when the deadline formula puts them after it. With k = 40 the
/// harness's `2 * swindow = 480` exceeds its 100-slot epoch: the deadline is before the epoch
/// starts and the epoch start is the bound.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_blocks_of_the_previous_epoch_do_not_count_towards_after_voting() {
    use dugite_primitives::time::EpochNo;
    let mut h = Harness::new_with(10, 40, dugite_storage::StorageConfig::default()).await;
    let _ = h.bootstrap(Era::Conway, 10).await;
    set_definite_future_pparams(&h, 12).await;
    // Forty blocks in epoch 0, then the ledger is in epoch 1 (slots 100..199).
    extend_chain_at(&h, 50..90).await;
    h.node.ledger_state.write().await.epoch = EpochNo(1);
    let (deadline, k) = {
        let ls = h.node.ledger_state.read().await;
        (ls.after_voting_window_start(), ls.security_param)
    };
    assert_eq!((deadline, k), (100, 40), "the epoch start bounds the count");
    assert_eq!(
        h.node.known_hard_fork_epoch().await,
        None,
        "epoch 0's blocks do not count"
    );
    extend_chain_at(&h, 100..139).await;
    assert_eq!(
        h.node.known_hard_fork_epoch().await,
        None,
        "39 blocks of epoch 1"
    );
    extend_chain_at(&h, [139]).await;
    assert_eq!(
        h.node.known_hard_fork_epoch().await,
        Some(2),
        "40 blocks of epoch 1"
    );
}

/// The production wiring, end to end: `update_query_state` decides the known fork, builds the
/// summaries and the snapshot, and the real `QueryHandler` answers `GetInterpreter` and
/// `GetEraStart` from it. The BYTES of the Conway/Dijkstra tail are decoded and compared with
/// `reconstructSummary` (`mkUpperBound` for Conway, then the next era from its start): Conway's
/// end bound is `[time, slot, epoch, 0]`, and Dijkstra's `EraParams` is a 5-element list ending
/// in the Peras round length 90, its end bound's `boundNextPerasRound` advanced by
/// `inEraSlots div 90` (EraParams.hs L253-266, Summary.hs L139-146).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn update_query_state_serves_the_known_fork_as_get_interpreter_bytes() {
    use crate::node::n2c_query::encoding::encode_query_result;
    let mut h = Harness::new_with(10, 40, dugite_storage::StorageConfig::default()).await;
    let _ = h.bootstrap(Era::Conway, 10).await;
    let fork_epoch = {
        let mut ls = h.node.ledger_state.write().await;
        let fork_epoch = ls.epoch.0 + 3;
        ls.set_hard_fork_triggers([(Era::Dijkstra, fork_epoch)].into_iter().collect());
        fork_epoch
    };
    h.node.update_query_state().await;

    // `[3, [0, [2, [0]]]]`: `QueryHardFork GetInterpreter`.
    let result = h
        .node
        .query_handler
        .read()
        .await
        .handle_query_cbor(&[0x82, 0x03, 0x82, 0x00, 0x82, 0x02, 0x81, 0x00]);
    let bytes = encode_query_result(&result);
    let mut dec = minicbor::Decoder::new(&bytes);
    assert_eq!(dec.array().unwrap(), Some(2));
    assert_eq!(dec.u32().unwrap(), 4, "MsgResult");
    assert_eq!(
        dec.array().unwrap(),
        None,
        "an indefinite list of EraSummary"
    );

    // Decode every summary: (start, end, params).
    type Bound = (u128, u64, u64, u64);
    let mut summaries: Vec<(Bound, Option<Bound>, Vec<u64>)> = Vec::new();
    while dec.datatype().unwrap() != minicbor::data::Type::Break {
        assert_eq!(dec.array().unwrap(), Some(3));
        let bound = |dec: &mut minicbor::Decoder<'_>| -> Bound {
            assert_eq!(
                dec.array().unwrap(),
                Some(4),
                "Bound has boundNextPerasRound"
            );
            let time = match dec.datatype().unwrap() {
                minicbor::data::Type::Tag => {
                    dec.tag().unwrap();
                    dec.bytes()
                        .unwrap()
                        .iter()
                        .fold(0u128, |a, b| (a << 8) | u128::from(*b))
                }
                _ => u128::from(dec.u64().unwrap()),
            };
            (
                time,
                dec.u64().unwrap(),
                dec.u64().unwrap(),
                dec.u64().unwrap(),
            )
        };
        let start = bound(&mut dec);
        let end = match dec.datatype().unwrap() {
            minicbor::data::Type::Null => {
                dec.null().unwrap();
                None
            }
            _ => Some(bound(&mut dec)),
        };
        let n = dec.array().unwrap().unwrap();
        let mut params = vec![dec.u64().unwrap(), dec.u64().unwrap()];
        dec.skip().unwrap(); // the safe zone
        params.push(dec.u64().unwrap()); // genesisWindow
        if n == 5 {
            params.push(dec.u64().unwrap()); // the Peras round length
        }
        assert_eq!(params.len() as u64, n - 1, "EraParams has {n} elements");
        summaries.push((start, end, params));
    }
    let (conway, dijkstra) = (
        &summaries[summaries.len() - 2],
        &summaries[summaries.len() - 1],
    );

    // Conway: pre-Peras params (4 elements), ends at the fork epoch, round unchanged (0).
    assert_eq!(conway.2.len(), 3, "Conway EraParams is array(4)");
    let (c_start, c_end) = (conway.0, conway.1.expect("Conway ends at the fork"));
    let epoch_size = conway.2[0];
    assert_eq!(c_end.2, fork_epoch);
    assert_eq!(c_end.1, c_start.1 + (fork_epoch - c_start.2) * epoch_size);
    assert_eq!(c_end.3, 0, "no Peras round has run");
    // Dijkstra: starts at Conway's end, EraParams is array(5) ending in 90.
    assert_eq!(dijkstra.0, c_end, "the next era starts where Conway ends");
    assert_eq!(dijkstra.2.len(), 4, "Dijkstra EraParams is array(5)");
    assert_eq!(dijkstra.2[3], 90, "eraPerasRoundLength");
    let d_end = dijkstra.1.expect("bounded by its safe zone");
    let in_era_slots = d_end.1 - c_end.1;
    assert!(in_era_slots > 0 && in_era_slots % epoch_size == 0);
    assert_eq!(
        d_end.3,
        in_era_slots / 90,
        "boundNextPerasRound advances by inEraSlots div 90"
    );

    // `GetEraStart` for Dijkstra: the same bound, from the same snapshot.
    let query = [
        0x82,
        0x03,
        0x82,
        0x00,
        0x83,
        0x01,
        0x81,
        0x00,
        Era::Dijkstra.to_era_index() as u8,
    ];
    let result = h.node.query_handler.read().await.handle_query_cbor(&query);
    match result {
        crate::node::n2c_query::QueryResult::EraStart(Some(b)) => {
            assert_eq!((b.slot, b.epoch, b.next_peras_round), (c_end.1, c_end.2, 0));
        }
        other => panic!("GetEraStart(Dijkstra), got {other:?}"),
    }
}

/// `[ {0: [[txid, 0]], 1: [[address, 1_000_000]], 2: fee [, 6: update]}, {}, true, null ]`.
/// Babbage reads `update` (key 6); Conway has no such key and refuses the body.
pub(crate) fn alonzo_family_tx(with_update: bool) -> Vec<u8> {
    let mut tx = vec![
        0x84,
        if with_update { 0xa4 } else { 0xa3 },
        0x00,
        0x81,
        0x82,
        0x58,
        0x20,
    ];
    tx.extend_from_slice(&[0x11; 32]);
    tx.push(0x00);
    tx.extend_from_slice(&[0x01, 0x81, 0x82, 0x58, 0x1d, 0x61]);
    tx.extend_from_slice(&[0x22; 28]);
    tx.extend_from_slice(&[0x1a, 0x00, 0x0f, 0x42, 0x40]);
    tx.extend_from_slice(&[0x02, 0x1a, 0x00, 0x03, 0x0d, 0x40]);
    if with_update {
        tx.extend_from_slice(&[0x06, 0x82, 0xa0, 0x00]);
    }
    tx.extend_from_slice(&[0xa0, 0xf5, 0xf6]);
    tx
}

/// N2C LocalTxSubmission applies consensus's `matchTx` (ouroboros-consensus
/// release-5.4.0.1 `HardFork/Combinator/Mempool.hs` L497, `InjectTxs.hs` L215-247) through the
/// node's real validator on a Conway ledger:
///
/// * a Babbage-tagged tx that Conway's decoder also reads is applied as a Conway tx (the
///   verdict is the ledger's, here a missing input, NOT `HardForkApplyTxErrWrongEra`);
/// * a Babbage-tagged tx Conway's decoder refuses is `HardForkApplyTxErrWrongEra`;
/// * a tx its own tagged era's decoder refuses, or tagged for no era, is a codec failure
///   (`DecodeFailed`), which the server turns into the end of the session.
///
/// The validator used to refuse EVERY tx whose tag differed from the ledger era.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn n2c_re_matches_an_era_mismatched_tx_into_the_ledger_era() {
    let mut h = Harness::new_with(10, 40, dugite_storage::StorageConfig::default()).await;
    let _ = h.bootstrap(Era::Conway, 10).await;
    let v = node_validator(&h);
    let (babbage, conway) = (
        Era::Babbage.to_era_index() as u16,
        Era::Conway.to_era_index() as u16,
    );

    let readable = alonzo_family_tx(false);
    dugite_serialization::decode_transaction(conway, &readable).expect("Conway reads it");
    match v.validate_tx(babbage, &readable) {
        Err(TxValidationError::HardForkApplyTxErrWrongEra { .. }) => {
            panic!("a Babbage-tagged tx a Conway ledger can read must be applied, not refused")
        }
        Err(TxValidationError::DecodeFailed { reason }) => panic!("decode failed: {reason}"),
        // The ledger's own verdict (the input does not exist), or an admission.
        Err(_) | Ok(()) => {}
    }

    // The mempool holds the object `matchTx` applied (the LEDGER-era decode), not a second decode
    // under the tagged era: its `era` drives how it is re-encoded when relayed and forged.
    let mempool = dugite_mempool::Mempool::new(dugite_mempool::MempoolConfig::default());
    let hash =
        crate::node::serve::admit_n2c_tx(&v, &mempool, babbage, &readable, Default::default())
            .expect("admitted");
    let admitted = mempool.get_tx(&hash).expect("in the mempool");
    let ledger_decode = dugite_serialization::decode_transaction(conway, &readable).unwrap();
    let tagged_decode = dugite_serialization::decode_transaction(babbage, &readable).unwrap();
    assert_eq!(admitted.era, Era::Conway, "admitted as the ledger-era tx");
    assert_ne!(
        tagged_decode.era, ledger_decode.era,
        "the two decodes differ"
    );
    assert_eq!(format!("{admitted:?}"), format!("{ledger_decode:?}"));
    assert_eq!(hash, ledger_decode.hash, "the id is of the same bytes");
    assert_eq!(
        mempool.get_tx_size(&hash),
        Some(readable.len()),
        "and so is the size"
    );

    let unreadable = alonzo_family_tx(true);
    dugite_serialization::decode_transaction(babbage, &unreadable).expect("Babbage reads it");
    dugite_serialization::decode_transaction(conway, &unreadable).expect_err("Conway does not");
    match v.validate_tx(babbage, &unreadable) {
        Err(TxValidationError::HardForkApplyTxErrWrongEra {
            tx_era_index,
            ledger_era_index,
            ..
        }) => assert_eq!((tx_era_index, ledger_era_index), (5, 6)),
        other => panic!("expected WrongEra, got {other:?}"),
    }

    // The same for an empty vkey witness list, which only the decoders below version 9 take.
    let mut empty_vkeys = readable.clone();
    let witnesses = empty_vkeys.len() - 3;
    assert_eq!(empty_vkeys[witnesses..], [0xa0, 0xf5, 0xf6]);
    empty_vkeys.splice(witnesses..=witnesses, [0xa1, 0x00, 0x80]);
    match v.validate_tx(babbage, &empty_vkeys) {
        Err(TxValidationError::HardForkApplyTxErrWrongEra {
            tx_era_index,
            ledger_era_index,
            ..
        }) => assert_eq!((tx_era_index, ledger_era_index), (5, 6)),
        other => panic!("expected WrongEra, got {other:?}"),
    }

    // The same for an empty script list of a Plutus version the tagged era does not have.
    let alonzo = Era::Alonzo.to_era_index() as u16;
    for (tagged, key) in [(alonzo, 6u8), (alonzo, 7), (babbage, 7)] {
        let mut later_script = readable.clone();
        later_script.splice(witnesses..=witnesses, [0xa1, key, 0x80]);
        match v.validate_tx(tagged, &later_script) {
            Err(TxValidationError::HardForkApplyTxErrWrongEra {
                tx_era_index,
                ledger_era_index,
                ..
            }) => assert_eq!((tx_era_index, ledger_era_index), (tagged as u8, 6)),
            other => panic!("tagged era {tagged} key {key}: expected WrongEra, got {other:?}"),
        }
    }

    // A Mary tx has three parts. Conway reads those too, as a tx whose `isValid` flag was left
    // out (`Alonzo/Tx.hs` L592-600), so the ledger judges it. With an empty vkey witness list
    // only Mary reads it: WrongEra. With a script field in its witness set Mary's own decoder
    // refuses it, which is a codec failure.
    let mary = Era::Mary.to_era_index() as u16;
    let mary_tx = |ws: &[u8]| [&[0x83][..], &readable[1..witnesses], ws, &[0xf6]].concat();
    match v.validate_tx(mary, &mary_tx(&[0xa0])) {
        Err(TxValidationError::Multiple(failures)) => assert!(
            failures
                .iter()
                .any(|e| matches!(e, TxValidationError::BadInputsUTxO { .. })),
            "{failures:?}"
        ),
        other => panic!("a Mary tx: expected the ledger's verdict, got {other:?}"),
    }
    match v.validate_tx(mary, &mary_tx(&[0xa1, 0x00, 0x80])) {
        Err(TxValidationError::HardForkApplyTxErrWrongEra {
            tx_era_index,
            ledger_era_index,
            ..
        }) => assert_eq!((tx_era_index, ledger_era_index), (3, 6)),
        other => panic!("a Mary tx with no vkey witness: expected WrongEra, got {other:?}"),
    }
    match v.validate_tx(mary, &mary_tx(&[0xa1, 0x03, 0x80])) {
        Err(TxValidationError::DecodeFailed { reason }) => {
            assert!(reason.contains("unknown key 3"), "{reason}");
        }
        other => panic!("a Mary tx with key 3: expected a codec failure, got {other:?}"),
    }

    // Tagged era 3 (Mary): its decoder refuses a Babbage-shaped tx with an update field.
    for era in [3u16, 8, 200] {
        match v.validate_tx(era, &unreadable) {
            Err(TxValidationError::DecodeFailed { .. }) => {}
            other => panic!("tagged era {era}: expected a codec failure, got {other:?}"),
        }
    }
}

/// At a hard fork the mempool is re-decoded in the new era (consensus `rematchValidatedTxs`)
/// and every re-decoded tx is judged by the FULL validation (`ApplyTxs` -> `applyTx`, Phase-2
/// included), so every `GenTxId` announced under the new era names a tx that era reads and
/// accepts. A pooled Babbage tx Conway also decodes and validates is kept as a Conway object;
/// one only Babbage's decoder reads, one validation refuses, and one with no raw bytes to
/// re-decode are evicted.
#[test]
fn a_hard_fork_re_decodes_and_fully_validates_the_mempool_in_the_new_era() {
    let (babbage, conway) = (
        Era::Babbage.to_era_index() as u16,
        Era::Conway.to_era_index() as u16,
    );
    let mempool = dugite_mempool::Mempool::new(dugite_mempool::MempoolConfig::default());
    // Distinct inputs, so the txs do not conflict in the pool.
    let tx_bytes = |update: bool, input: u8| {
        let mut b = alonzo_family_tx(update);
        b[7] = input;
        b
    };
    let admit = |bytes: &[u8], strip_raw: bool| {
        let mut tx = dugite_serialization::decode_transaction(babbage, bytes).unwrap();
        if strip_raw {
            tx.raw_cbor = None;
        }
        let hash = tx.hash;
        mempool
            .add_tx(hash, tx, bytes.len())
            .expect("admitted as a Babbage tx");
        hash
    };
    let readable = admit(&tx_bytes(false, 0x11), false);
    let babbage_only = admit(&tx_bytes(true, 0x12), false);
    let fails_validation = admit(&tx_bytes(false, 0x13), false);
    let no_raw_bytes = admit(&tx_bytes(false, 0x14), true);
    assert_eq!(mempool.get_tx(&readable).unwrap().era, Era::Babbage);

    let validated = std::cell::RefCell::new(Vec::new());
    let validate = |tx: &dugite_primitives::transaction::Transaction| {
        validated.borrow_mut().push(tx.hash);
        tx.hash != fails_validation
    };

    // Nothing changes while the ledger is still in Babbage (and nothing is validated).
    assert_eq!(
        crate::node::serve::rematch_mempool_to_ledger_era(&mempool, babbage, validate),
        0
    );
    assert_eq!(mempool.len(), 4);
    assert!(validated.borrow().is_empty());

    assert_eq!(
        crate::node::serve::rematch_mempool_to_ledger_era(&mempool, conway, validate),
        3
    );
    assert!(!mempool.contains(&babbage_only), "Conway cannot read it");
    assert!(
        !mempool.contains(&fails_validation),
        "full validation refuses it"
    );
    assert!(!mempool.contains(&no_raw_bytes), "nothing to re-decode");
    let kept = mempool
        .get_tx(&readable)
        .expect("Conway reads and accepts it");
    assert_eq!(kept.era, Era::Conway, "stored as the new era's decode");
    assert_eq!(
        mempool.get_tx_size(&readable),
        Some(alonzo_family_tx(false).len())
    );
    // Only txs the new era decoded reached the validation.
    let validated = validated.borrow();
    assert_eq!(validated.len(), 2);
    assert!(validated.contains(&readable) && validated.contains(&fails_validation));
    drop(validated);
    // And a second pass is a no-op.
    assert_eq!(
        crate::node::serve::rematch_mempool_to_ledger_era(&mempool, conway, validate),
        0
    );
}

/// A Byron `GenTx` over N2C (`[0, [tag, payload]]`, golden `GenTx_Byron` in ouroboros-consensus
/// 5.4.0.1) on a Conway ledger is `HardForkApplyTxErrWrongEra` after `decodeByronGenTx` reads it
/// in full (`Byron/Ledger/Mempool.hs` L379-383: tag 0..=3); a bad tag or a tag-0 body that is not
/// a Byron tx is a codec failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn n2c_answers_wrong_era_to_a_byron_gentx_on_a_conway_ledger() {
    let mut h = Harness::new_with(10, 40, dugite_storage::StorageConfig::default()).await;
    let _ = h.bootstrap(Era::Conway, 10).await;
    let v = node_validator(&h);
    // The golden is `[0, [tag, payload]]`; the server hands the validator `[tag, payload]`.
    let golden = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../dugite-network/tests/fixtures/consensus-golden-n2n/GenTx_Byron"
    ))
    .unwrap();
    assert_eq!(&golden[..2], &[0x82, 0x00]);
    match v.validate_tx(0, &golden[2..]) {
        Err(TxValidationError::HardForkApplyTxErrWrongEra {
            tx_era_index,
            ledger_era_index,
            ..
        }) => assert_eq!((tx_era_index, ledger_era_index), (0, 6)),
        other => panic!("expected WrongEra, got {other:?}"),
    }
    for (name, bytes) in [
        ("a tag past 3", vec![0x82, 0x04, 0x80]),
        (
            "a tag-0 body that is no Byron tx",
            vec![0x82, 0x00, 0x82, 0x01, 0x02],
        ),
        ("not [tag, payload]", vec![0x01]),
    ] {
        match v.validate_tx(0, &bytes) {
            Err(TxValidationError::DecodeFailed { .. }) => {}
            other => panic!("{name}: expected a codec failure, got {other:?}"),
        }
    }
}

/// B2: a ledger replayed from Origin crosses Babbage and Conway with no
/// consumer of the transitions. The history must end up as the full list, with
/// the live transition at its own epoch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replay_from_origin_yields_the_full_era_history() {
    // The chain, built live on one node.
    let mut live = Harness::new_with(8, 40, dugite_storage::StorageConfig::default()).await;
    live.node
        .ledger_state
        .write()
        .await
        .set_hard_fork_triggers([(Era::Conway, 1)].into_iter().collect());
    let b1 = live.bootstrap(Era::Babbage, 8).await;
    let (_, c2) = live
        .honest_leader_block(Era::Conway, 8, 100, 200, 2, b1.1)
        .await;
    live.deliver(&c2).await;
    let expected = vec![
        (Era::Byron, 0),
        (Era::Shelley, 0),
        (Era::Allegra, 0),
        (Era::Mary, 0),
        (Era::Alonzo, 0),
        (Era::Babbage, 0),
        (Era::Conway, 1),
    ];
    assert_eq!(history_of(&live).await, expected, "the live node");
    let first = live
        .node
        .chain_db
        .read()
        .await
        .get_block(&b1.1)
        .unwrap()
        .expect("block 1 is stored");

    // The same chain replayed from Origin on a node that applied nothing.
    let mut replay = Harness::new_with(8, 40, dugite_storage::StorageConfig::default()).await;
    replay
        .node
        .ledger_state
        .write()
        .await
        .set_hard_fork_triggers([(Era::Conway, 1)].into_iter().collect());
    assert_eq!(history_of(&replay).await.len(), 2, "Byron and Shelley only");
    for cbor in [first, c2] {
        let b = replay.decode(&cbor).unwrap();
        replay
            .node
            .chain_db
            .write()
            .await
            .add_block(*b.hash(), b.slot(), b.block_number(), *b.prev_hash(), cbor)
            .expect("store");
    }
    let (_tx, rx) = watch::channel(false);
    replay.node.replay_ledger_from_storage(rx).await;
    assert_eq!(replay.ledger_era().await, Era::Conway, "the replay applied");
    assert_eq!(
        history_of(&replay).await,
        expected,
        "the replayed history equals the live one"
    );
}

/// B1 (preview): from genesis the first block is already past Allegra, Mary and
/// Alonzo, so they are never a transition; the history records them from the
/// network's table, and a later fork at its own epoch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn preview_from_genesis_yields_all_seven_eras() {
    // The test forger writes Babbage and later blocks, not Alonzo, so the first
    // block is Babbage: Allegra, Mary and Alonzo are still never a transition
    // (the placeholder genesis ledger jumps straight to the first block's era).
    let mut h = Harness::new_with_magic(8, 40, dugite_storage::StorageConfig::default(), 2).await;
    h.node
        .ledger_state
        .write()
        .await
        .set_hard_fork_triggers([(Era::Conway, 1)].into_iter().collect());
    let b1 = h.bootstrap(Era::Babbage, 8).await;
    assert_eq!(
        h.node.era_history.read().await.current_era(),
        Era::Babbage,
        "after the first block"
    );
    let (_, c2) = h
        .honest_leader_block(Era::Conway, 8, 100, 200, 2, b1.1)
        .await;
    h.deliver(&c2).await;
    let history = history_of(&h).await;
    let eras: Vec<Era> = history.iter().map(|(e, _)| *e).collect();
    assert_eq!(
        eras,
        vec![
            Era::Byron,
            Era::Shelley,
            Era::Allegra,
            Era::Mary,
            Era::Alonzo,
            Era::Babbage,
            Era::Conway
        ],
        "seven eras, as Haskell's summary has: {history:?}"
    );
    // Preview's own table puts Allegra, Mary and Alonzo at epoch 0.
    assert_eq!(
        &history[2..5],
        &[(Era::Allegra, 0), (Era::Mary, 0), (Era::Alonzo, 0)]
    );
    // Ascending, never before the era it follows.
    assert!(history.windows(2).all(|w| w[0].1 <= w[1].1), "{history:?}");
}

// ── The era starts survive a restart (#1323) ────────────────────────────────

/// A devnet that forks Babbage to Conway at epoch 1 reports Conway at epoch 1
/// after a restart, not at the table's epoch 0: the ledger snapshot carries the
/// epoch each crossed-into era started in.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_keeps_a_devnet_forks_epoch() {
    let mut h = Harness::new_with(8, 10, dugite_storage::StorageConfig::default()).await;
    h.node
        .ledger_state
        .write()
        .await
        .set_hard_fork_triggers([(Era::Conway, 1)].into_iter().collect());
    let b1 = h.bootstrap(Era::Babbage, 8).await;
    // k = 10 leaves a 60-slot forecast window: a Babbage block in between keeps
    // the fork block inside it.
    let (_, f) = h
        .honest_leader_block(Era::Babbage, 8, 50, 100, 2, b1.1)
        .await;
    let filler = h.deliver(&f).await;
    let (_, c2) = h
        .honest_leader_block(Era::Conway, 8, 100, 140, 3, *filler.hash())
        .await;
    let b2 = h.deliver(&c2).await;
    let live = history_of(&h).await;
    assert_eq!(*live.last().unwrap(), (Era::Conway, 1), "live");
    assert_eq!(live[live.len() - 2], (Era::Babbage, 0));

    h.node.save_ledger_snapshot().await;
    // The snapshot is only a start point once it is k = 10 blocks deep.
    let mut prev = *b2.hash();
    let mut from = 141;
    for block_no in 4..18 {
        let (slot, cbor) = h
            .honest_leader_block(Era::Conway, 8, from, from + 100, block_no, prev)
            .await;
        prev = *h.deliver(&cbor).await.hash();
        from = slot + 1;
    }
    {
        let mut db = h.node.chain_db.write().await;
        db.persist().expect("persist ImmutableDB");
        db.sync_volatile_wal().expect("sync VolatileDB WAL");
    }
    let restart = tempfile::tempdir().expect("tempdir");
    super::startup_replay_tests::copy_crash_image(h.dir.path(), restart.path());
    drop(h);

    let node = super::era_tag_tests::build_node(restart.path(), Default::default());
    assert_eq!(
        node.ledger_state.read().await.era,
        Era::Conway,
        "the snapshot was loaded"
    );
    let after: Vec<(Era, u64)> = node
        .era_history
        .read()
        .await
        .entries()
        .iter()
        .map(|e| (e.era, e.start.epoch))
        .collect();
    assert_eq!(after, live, "the restarted history equals the live one");
}

fn chain_params() -> (
    dugite_consensus::era_history::EraParams,
    dugite_consensus::era_history::EraParams,
) {
    let byron = dugite_consensus::era_history::EraParams {
        epoch_size: 21_600,
        slot_length_ms: 20_000,
        safe_zone: 4320,
        genesis_window: 4320,
    };
    let shelley = dugite_consensus::era_history::EraParams {
        epoch_size: 432_000,
        slot_length_ms: 1000,
        safe_zone: 129_600,
        genesis_window: 129_600,
    };
    (byron, shelley)
}

/// The start-up seeding and the per-apply reconcile fill an era the table does
/// not know the SAME way: from the ledger's epoch. (They used to differ: `0` at
/// start-up, the ledger epoch in reconcile; a Dijkstra snapshot on mainnet or
/// preprod started with a zero-width Conway.)
#[test]
fn start_up_and_reconcile_fill_an_unknown_era_alike() {
    for (magic, ledger_epoch) in [(764_824_073u64, 600u64), (1, 300), (999, 7)] {
        let (byron, shelley) = chain_params();
        let startup = super::epoch::initial_era_history(
            magic,
            byron.clone(),
            shelley.clone(),
            Era::Dijkstra,
            true,
            &[],
            ledger_epoch,
        );

        let mut ls = dugite_ledger::state::LedgerState::new(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );
        ls.era = Era::Dijkstra;
        ls.epoch = dugite_primitives::time::EpochNo(ledger_epoch);
        ls.tip.point = dugite_primitives::block::Point::Specific(
            dugite_primitives::time::SlotNo(1),
            dugite_primitives::hash::Hash32::from_bytes([1; 32]),
        );
        let mut reconciled = dugite_consensus::EraHistory::from_genesis(
            byron,
            shelley,
            super::epoch::shelley_transition_epoch_for_magic(magic),
        );
        super::epoch::reconcile_era_history(&mut reconciled, magic, &mut ls);

        assert_eq!(
            startup.entries(),
            reconciled.entries(),
            "magic {magic}: the two paths agree"
        );
        let dijkstra = startup
            .entries()
            .iter()
            .find(|e| e.era == Era::Dijkstra)
            .expect("Dijkstra recorded");
        assert_eq!(
            dijkstra.start.epoch,
            ledger_epoch.max(
                startup
                    .entries()
                    .iter()
                    .rev()
                    .nth(1)
                    .map(|e| e.start.epoch)
                    .unwrap()
            ),
            "magic {magic}: an era the table does not know starts at the ledger's epoch"
        );
    }
}

/// A persisted start beats the table, including preview's Dijkstra placeholder.
#[test]
fn a_persisted_era_start_beats_the_table() {
    use dugite_primitives::time::EpochNo;
    let (byron, shelley) = chain_params();
    let eh = super::epoch::initial_era_history(
        2,
        byron,
        shelley,
        Era::Dijkstra,
        true,
        &[(Era::Conway, EpochNo(650)), (Era::Dijkstra, EpochNo(700))],
        701,
    );
    let start = |era| {
        eh.entries()
            .iter()
            .find(|e| e.era == era)
            .map(|e| e.start.epoch)
    };
    assert_eq!(start(Era::Conway), Some(650), "table says 646");
    assert_eq!(start(Era::Dijkstra), Some(700), "table says 9_999_999");
    assert_eq!(start(Era::Babbage), Some(3), "not persisted: the table");
}
