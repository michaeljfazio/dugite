//! `maxLovelaceSupply` is genesis configuration, not snapshot content: a ledger that did not come
//! straight from genesis must be given it again, on every path that builds a running ledger.
//!
//! A node restarted from its own snapshot used to run with the snapshot decoder's mainnet constant
//! (45e15) instead of the Shelley genesis value. On a network whose supply is not mainnet's, the
//! reward pulser then froze its `totalStake` from the wrong supply
//! (`totalStake = maxSupply - reserves`, cardano-ledger `PulsingReward.hs` `startStep`/`Rupd.hs`
//! `asks maxLovelaceSupply`, always from `Globals`, i.e. genesis), and `build_pool_reward_table`,
//! the NonMyopic likelihoods and the query denominators all read the same wrong value.
//!
//! These drive the node's own paths: `Node::init_fresh_ledger` (the genesis start), the snapshot
//! load followed by `Node::apply_genesis_config_to_loaded_snapshot` (the fixup `Node::new` runs on
//! every loaded snapshot) and `Node::ledger_state_from_decoded_haskell_snapshot` (what the
//! Haskell/Mithril import builds its ledger with), never a hand-set field.

use super::genesis_stake_seed_tests::{
    apply_until, genesis_json_with_supply, total_rewards, BLOCK_EVERY, DEVNET_MAGIC, EPOCH_LENGTH,
};
use super::Node;
use crate::genesis::ShelleyGenesis;
use dugite_ledger::state::non_myopic::NonMyopic;
use dugite_ledger::state::reward_pulser::PulsingRewUpdate;
use dugite_ledger::LedgerState;
use dugite_primitives::hash::Hash32;
use dugite_primitives::protocol_params::ProtocolParameters;

/// Not mainnet's 45e15, and larger than it: the wrong value is negative circulation.
const SUPPLY_ABOVE_MAINNET: u64 = 60_000_000_000_000_000;
/// Not mainnet's 45e15, and smaller than it: the wrong value is plausible circulation.
const SUPPLY_BELOW_MAINNET: u64 = 40_000_000_000_000_000;

// ── The node paths under test ──────────────────────────────────────────────

fn params_for(g: &ShelleyGenesis) -> ProtocolParameters {
    let mut params = ProtocolParameters::mainnet_defaults();
    g.apply_to_protocol_params(&mut params);
    params
}

fn config_for(g: &ShelleyGenesis) -> dugite_ledger::GenesisConfig {
    Node::build_genesis_config(
        Some(g),
        Some(Hash32::from_bytes([0x07; 32])),
        DEVNET_MAGIC,
        21_600,
        20_000,
        None,
        super::era_tag_tests::triggers_up_to(dugite_primitives::era::Era::Conway),
    )
    .unwrap()
}

/// The ledger at genesis, through the production genesis start.
fn boot(g: &ShelleyGenesis) -> LedgerState {
    let params = params_for(g);
    Node::init_fresh_ledger(
        &params,
        &params,
        Some(g),
        &config_for(g),
        &[],
        None,
        &Default::default(),
    )
}

/// A restart from the snapshot the node wrote: the snapshot file loaded, then the fixup
/// `Node::new` applies to every loaded snapshot.
fn restart(state: &LedgerState, g: &ShelleyGenesis) -> LedgerState {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger-snapshot.bin");
    state.save_snapshot(&path).unwrap();
    let mut loaded = LedgerState::load_snapshot(&path).unwrap();
    Node::apply_genesis_config_to_loaded_snapshot(&mut loaded, Some(g), &config_for(g));
    loaded
}

/// The ledger the Haskell/Mithril import builds from a decoded `ExtLedgerState`.
fn import(
    hs: &dugite_serialization::haskell_snapshot::HaskellLedgerState,
    pp: &ProtocolParameters,
    g: &ShelleyGenesis,
) -> LedgerState {
    Node::ledger_state_from_decoded_haskell_snapshot(hs, pp, &config_for(g)).unwrap()
}

// ── Observations ───────────────────────────────────────────────────────────

/// `nesRu`: the arm and, while pulsing, the pulser's wire view.
fn nes_ru(state: &LedgerState) -> String {
    let arm = match &state.epochs.rupd_snapshot {
        None => "SNothing",
        Some(PulsingRewUpdate::Pulsing(_)) => "Pulsing",
        Some(PulsingRewUpdate::Complete(_)) => "Complete",
    };
    let view =
        dugite_ledger::pulsing_wire_view(&state.epochs, &state.epochs.prev_d, state.security_param)
            .map(|v| {
                format!(
                    "{:?}",
                    (v.pulse_size, v.pools, v.balance, v.accum, v.recent)
                )
            });
    format!("{arm} {view:?}")
}

// ── Tests ──────────────────────────────────────────────────────────────────

/// A restart from the snapshot runs on the genesis supply, and the reserves, which are chain
/// state, are the ones the snapshot held.
#[test]
fn a_restart_from_a_snapshot_runs_on_the_genesis_max_lovelace_supply() {
    let g = genesis_json_with_supply(DEVNET_MAGIC, true, SUPPLY_ABOVE_MAINNET);
    let mut ledger = boot(&g);
    assert_eq!(
        ledger.max_lovelace_supply, SUPPLY_ABOVE_MAINNET,
        "control: the genesis start applies the genesis supply"
    );
    // A chain that has moved, so the reserves are not the genesis ones.
    let mut next = (BLOCK_EVERY, 1u64, Hash32::ZERO);
    apply_until(&mut ledger, &mut next, 2 * EPOCH_LENGTH);
    assert!(
        ledger.epochs.reserves.0 < SUPPLY_ABOVE_MAINNET - 10_000_000_000_000,
        "control: expansion has moved the reserves off the genesis value"
    );

    let restored = restart(&ledger, &g);

    assert_eq!(
        restored.max_lovelace_supply, SUPPLY_ABOVE_MAINNET,
        "the restored ledger runs on the genesis maxLovelaceSupply, not the decoder's constant"
    );
    assert_eq!(
        restored.epochs.reserves, ledger.epochs.reserves,
        "applying the supply never resets the restored reserves"
    );
    assert_eq!(restored.epochs.treasury, ledger.epochs.treasury);
}

/// The Haskell/Mithril import runs on the genesis supply too, and keeps the imported reserves.
#[test]
fn a_haskell_import_runs_on_the_genesis_max_lovelace_supply() {
    let g = genesis_json_with_supply(DEVNET_MAGIC, true, SUPPLY_ABOVE_MAINNET);
    let mut pp = ProtocolParameters::mainnet_defaults();
    pp.protocol_version_major = 10;
    pp.committee_min_size = 0;
    let hs = dugite_serialization::haskell_snapshot::minimal_haskell_state_for_test(
        pp.clone(),
        pp.clone(),
    );
    let decoded =
        LedgerState::try_from_haskell_snapshot(&hs, dugite_primitives::network::NetworkId::Testnet)
            .unwrap();

    let imported = import(&hs, &pp, &g);

    assert_eq!(imported.max_lovelace_supply, SUPPLY_ABOVE_MAINNET);
    assert_eq!(
        imported.epochs.reserves, decoded.epochs.reserves,
        "the imported reserves are chain state: the supply never resets them"
    );
}

/// The stronger form. A never-restarted twin and a ledger restarted from its snapshot run on
/// through the reward pulser's freeze, its pulses and the boundary that completes and applies the
/// reward update, and agree on everything the supply feeds: `rupd_monetary.total_stake`, `nesRu`,
/// NonMyopic and the completed reward update.
///
/// Restarted before the freeze (slot 240) the restored ledger freezes the pulser itself, so this
/// case is the behavioural RED for the supply defect. Restarted in the middle of the pulses
/// (slot 290) the persisted freeze, the pulser's position and the fold come from the snapshot,
/// not from the supply: that case is a regression guard for the persisted pulser and its
/// restore, which must keep agreeing with the twin once the supply is right.
#[test]
fn a_restarted_ledger_and_a_never_restarted_twin_agree_through_the_reward_update() {
    for supply in [SUPPLY_ABOVE_MAINNET, SUPPLY_BELOW_MAINNET] {
        // Epoch 1 is slots 200..400 (k = 2, f = 0.1: the pulser freezes after slot 280).
        for restart_at in [240u64, 290] {
            let ctx = format!("supply {supply}, restarted at slot {restart_at}");
            let g = genesis_json_with_supply(DEVNET_MAGIC, true, supply);
            let mut twin = boot(&g);
            let mut next = (BLOCK_EVERY, 1u64, Hash32::ZERO);
            apply_until(&mut twin, &mut next, restart_at);
            let mut restored = restart(&twin, &g);
            assert_eq!(restored.max_lovelace_supply, supply, "{ctx}");
            assert_eq!(restored.epochs.reserves, twin.epochs.reserves, "{ctx}");

            // Through the freeze and some pulses, inside epoch 1.
            let mut next_restored = next;
            apply_until(&mut twin, &mut next, 330);
            apply_until(&mut restored, &mut next_restored, 330);
            let frozen = twin
                .epochs
                .rupd_monetary
                .unwrap_or_else(|| panic!("{ctx}: control: the twin froze the pulser"));
            assert_eq!(
                frozen.total_stake,
                i64::try_from(supply - twin.epochs.reserves.0).unwrap(),
                "{ctx}: control: the twin's totalStake is `maxSupply - reserves`"
            );
            assert_eq!(
                restored.epochs.rupd_monetary, twin.epochs.rupd_monetary,
                "{ctx}: rupd_monetary (total_stake) after the freeze"
            );
            assert_eq!(nes_ru(&restored), nes_ru(&twin), "{ctx}: nesRu");

            // Through the boundary that applies the reward update.
            apply_until(&mut twin, &mut next, 2 * EPOCH_LENGTH);
            apply_until(&mut restored, &mut next_restored, 2 * EPOCH_LENGTH);
            assert_eq!(twin.epoch.0, 2, "{ctx}: control");
            assert!(
                total_rewards(&twin) > 0,
                "{ctx}: control: the boundary paid rewards"
            );
            assert_ne!(
                twin.epochs.non_myopic,
                NonMyopic::default(),
                "{ctx}: control: NonMyopic recorded the pool"
            );
            // So that `None == None` cannot pass: both ledgers applied a reward update.
            assert!(
                twin.epochs.last_applied_rupd.is_some(),
                "{ctx}: control: the twin applied a reward update"
            );
            assert!(
                restored.epochs.last_applied_rupd.is_some(),
                "{ctx}: the restored ledger applied a reward update"
            );
            assert_eq!(
                restored.epochs.last_applied_rupd, twin.epochs.last_applied_rupd,
                "{ctx}: the completed reward update"
            );
            assert_eq!(
                restored.epochs.non_myopic, twin.epochs.non_myopic,
                "{ctx}: NonMyopic"
            );
            assert_eq!(restored.epochs.reserves, twin.epochs.reserves, "{ctx}");
            assert_eq!(restored.epochs.treasury, twin.epochs.treasury, "{ctx}");
            assert_eq!(total_rewards(&restored), total_rewards(&twin), "{ctx}");
        }
    }
}
