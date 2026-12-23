//! The genesis UTxO of a chain that does not start in Byron.
//!
//! cardano-node builds its initial ledger state from the Byron genesis and runs every
//! hard fork scheduled for the first slot (`injectInitialExtLedgerState`,
//! ouroboros-consensus 5.5.0.0 `HardFork/Combinator/Embed/Nary.hs`). The translation to
//! Shelley drops the zero-value outputs (`translateUTxOByronToShelley`, cardano-ledger
//! 8af7a3a915 `Shelley/API/ByronTranslation.hs` L74-88), the one to Allegra returns the
//! AVVM outputs to the reserves (`Allegra/Translation.hs` L65). The Shelley
//! `initialFunds` are injected afterwards (`shelleyInjection`, `Cardano/Node.hs`
//! L929-946) and keep their zero entries.
//!
//! Measured: on the shipped preview files cardano-node 11.2.4 answers `query utxo
//! --whole-utxo` at Origin with 1 output. dugite held 8, the other 7 being the zero
//! entries of `nonAvvmBalances`, because it dropped them only at a block that goes from
//! Byron to Shelley, which preview does not have.

use std::path::PathBuf;

use dugite_ledger::LedgerState;
use dugite_primitives::address::Address;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::protocol_params::ProtocolParameters;

use super::era_tag_tests::triggers_up_to;
use crate::genesis::{ByronGenesis, ShelleyGenesis};

const PREPROD_MAGIC: u64 = 1;
const PREVIEW_MAGIC: u64 = 2;

fn shipped(network: &str, file: &str) -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../config")
        .join(network)
        .join(file)
}

/// The Byron genesis outputs of a shipped network, as `Node::new` hands them on.
fn byron_outputs(network: &str) -> Vec<(Vec<u8>, u64)> {
    let (genesis, _) =
        ByronGenesis::load_with_hash(&shipped(network, "byron-genesis.json")).expect(network);
    genesis
        .initial_utxos()
        .into_iter()
        .map(|e| (e.address, e.lovelace))
        .collect()
}

fn shelley_genesis(network: &str) -> ShelleyGenesis {
    ShelleyGenesis::load_with_hash(&shipped(network, "shelley-genesis.json"))
        .expect(network)
        .0
}

/// A fresh ledger through the production path. The magic gives the Shelley epoch of a
/// known network; `triggers` go before it.
fn fresh_ledger(
    byron: &[(Vec<u8>, u64)],
    shelley: &ShelleyGenesis,
    magic: u64,
    triggers: std::collections::BTreeMap<Era, u64>,
) -> LedgerState {
    let mut params = ProtocolParameters::mainnet_defaults();
    shelley.apply_to_protocol_params(&mut params);
    let config = super::Node::build_genesis_config(
        Some(shelley),
        Some(Hash32::from_bytes([0x07; 32])),
        magic,
        21_600,
        20_000,
        None,
        triggers,
    );
    super::Node::init_fresh_ledger(
        &params,
        &params,
        Some(shelley),
        &config,
        byron,
        None,
        &Default::default(),
    )
}

/// `(outputs, zero-value outputs, AVVM outputs, sum of coin)` of the UTxO set.
fn census(ledger: &LedgerState) -> (usize, usize, usize, u64) {
    let (mut all, mut zero, mut avvm, mut coin) = (0, 0, 0, 0u64);
    ledger.utxo.utxo_set.scan_all(|_, output| {
        all += 1;
        zero += usize::from(output.value.coin.0 == 0);
        avvm += usize::from(matches!(&output.address, Address::Byron(b) if b.is_redeem()));
        coin += output.value.coin.0;
    });
    (all, zero, avvm, coin)
}

/// The shipped preview files: 8 `nonAvvmBalances`, 7 of them zero, and Shelley at epoch
/// 0. cardano-node 11.2.4 has exactly 1 output at Origin.
#[test]
fn the_shipped_preview_genesis_starts_with_exactly_one_output() {
    let byron = byron_outputs("preview");
    assert_eq!(byron.len(), 8, "the Byron genesis itself keeps every entry");
    assert_eq!(byron.iter().filter(|(_, coin)| *coin == 0).count(), 7);
    let funded: u64 = byron.iter().map(|(_, coin)| coin).sum();
    let shelley = shelley_genesis("preview");

    let ledger = fresh_ledger(&byron, &shelley, PREVIEW_MAGIC, Default::default());

    assert_eq!(census(&ledger), (1, 0, 0, funded));
    assert_eq!(ledger.utxo.utxo_set.len(), 1);
    assert_eq!(
        ledger.epochs.reserves.0,
        shelley.max_lovelace_supply - funded,
        "the zero entries never counted for the reserves"
    );
    let diff = &ledger.utxo.diff_seq.era_transition_diff;
    assert!(
        diff.inserts.is_empty() && diff.deletes.is_empty(),
        "nothing waits for the first block's diff"
    );
}

/// The shipped preprod files have the same 8 entries, and Shelley at epoch 4: the
/// chain starts in Byron, which keeps zero-value outputs (cardano-node has 8 in Byron
/// epochs 1 to 3). They go at the Byron-to-Shelley block
/// (`byron_to_shelley_drops_zero_value_txouts_798` in dugite-ledger).
#[test]
fn the_shipped_preprod_genesis_keeps_its_zero_outputs_while_in_byron() {
    let byron = byron_outputs("preprod");
    let ledger = fresh_ledger(
        &byron,
        &shelley_genesis("preprod"),
        PREPROD_MAGIC,
        Default::default(),
    );
    let (all, zero, _, _) = census(&ledger);
    assert_eq!((all, zero), (8, 7));
}

/// The same zero Byron entries, once with the chain starting in Byron and once with
/// Shelley at epoch 0, and a Shelley `initialFunds` entry of zero, which is injected
/// after the translation and stays.
#[test]
fn a_zero_initial_fund_stays_where_a_zero_byron_output_goes() {
    let byron = byron_outputs("preview");
    let funded: u64 = byron.iter().map(|(_, coin)| coin).sum();
    let genesis = |funds: serde_json::Value| -> ShelleyGenesis {
        let mut v: serde_json::Value = serde_json::from_slice(
            &std::fs::read(shipped("preview", "shelley-genesis.json")).unwrap(),
        )
        .unwrap();
        v["initialFunds"] = funds;
        serde_json::from_value(v).expect("the genesis parses")
    };
    // Enterprise addresses, key payment credential, testnet: header 0x60.
    let (zero_fund, paid_fund) = (
        format!("60{}", "11".repeat(28)),
        format!("60{}", "22".repeat(28)),
    );
    let with_funds = genesis(serde_json::json!({ zero_fund: 0, paid_fund: 5_000_000 }));

    // Shelley at epoch 0: the 7 zero Byron outputs are gone, the zero fund is there.
    let ledger = fresh_ledger(&byron, &with_funds, PREVIEW_MAGIC, Default::default());
    assert_eq!(census(&ledger), (1 + 2, 1, 0, funded + 5_000_000));
    let mut zero_addresses = Vec::new();
    ledger.utxo.utxo_set.scan_all(|_, output| {
        if output.value.coin.0 == 0 {
            zero_addresses.push(output.address.clone());
        }
    });
    assert!(
        matches!(zero_addresses.as_slice(), [a] if !matches!(a, Address::Byron(_))),
        "the zero output left is the Shelley fund: {zero_addresses:?}"
    );

    // Shelley later (preprod's schedule): the chain starts in Byron, every Byron
    // output stays and the Shelley funds are not injected at all.
    let ledger = fresh_ledger(&byron, &with_funds, PREPROD_MAGIC, Default::default());
    assert_eq!(census(&ledger), (8, 7, 0, funded));
}

/// Mainnet's Byron genesis is all AVVM outputs. A chain that started on it in Shelley
/// would keep them, as mainnet did through Shelley; one that starts in Allegra or later
/// has none, and their coin is in the reserves (`returnRedeemAddrsToReserves`).
#[test]
fn a_chain_that_starts_after_shelley_has_no_avvm_output() {
    let byron = byron_outputs("mainnet");
    let total: u64 = byron.iter().map(|(_, coin)| coin).sum();
    assert!(byron.len() > 14_000 && total > 0);
    let shelley = shelley_genesis("preview");
    let supply = shelley.max_lovelace_supply;

    let in_shelley = fresh_ledger(&byron, &shelley, 42, triggers_up_to(Era::Shelley));
    assert_eq!(census(&in_shelley), (byron.len(), 0, byron.len(), total));
    assert_eq!(in_shelley.epochs.reserves.0, supply - total);

    for start in [Era::Allegra, Era::Alonzo, Era::Conway] {
        let ledger = fresh_ledger(&byron, &shelley, 42, triggers_up_to(start));
        assert_eq!(census(&ledger), (0, 0, 0, 0), "{start:?}");
        assert_eq!(ledger.epochs.reserves.0, supply, "{start:?}");
        assert_eq!(ledger.epochs.pending_avvm_return, 0, "{start:?}");
    }
}
