//! An adopted `GenesisKeyDelegation` is ledger state (`dsGenDelegs`), seeded once at the Byron to
//! Shelley translation and changed only by adoption (cardano-ledger `95b369053fd3`
//! `Shelley/API/ByronTranslation.hs` L134-135 and L179, `Shelley/Translation.hs` L99-104). Neither
//! the snapshot-load fixup nor the Haskell/Mithril import may put the genesis file's delegate back.
//!
//! These drive the two node paths themselves: `Node::apply_genesis_config_to_loaded_snapshot`
//! (the fixup `Node::new` runs on every loaded snapshot) and
//! `Node::ledger_state_from_decoded_haskell_snapshot` (what `import_haskell_ledger_snapshot`
//! builds its ledger with).

use super::Node;
use crate::genesis::ShelleyGenesis;
use dugite_ledger::LedgerState;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::protocol_params::ProtocolParameters;

const PREVIEW_SHELLEY: &str = include_str!("../../../../config/preview/shelley-genesis.json");

fn genesis() -> ShelleyGenesis {
    serde_json::from_str(PREVIEW_SHELLEY).unwrap()
}

/// The genesis configuration the node builds for `g` on the preview network.
fn config_of(g: &ShelleyGenesis) -> dugite_ledger::GenesisConfig {
    Node::build_genesis_config(
        Some(g),
        None,
        2,
        4320,
        20_000,
        None,
        std::collections::BTreeMap::new(),
    )
    .unwrap()
}

/// The first genesis key of the preview genesis, and a delegate the chain rotated it to.
fn rotated(g: &ShelleyGenesis) -> (Hash28, (Hash28, Hash32)) {
    let entries = g.gen_delegs_entries();
    let mut key = [0u8; 28];
    key.copy_from_slice(&entries[0].0);
    let adopted = (
        Hash28::from_bytes([0x22; 28]),
        Hash32::from_bytes([0x33; 32]),
    );
    (Hash28::from_bytes(key), adopted)
}

#[test]
fn a_snapshot_load_keeps_an_adopted_genesis_delegate() {
    let g = genesis();
    let (gkey, adopted) = rotated(&g);
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    state.set_genesis_delegates(&g.gen_delegs_entries());
    state.genesis_delegates.insert(gkey, adopted);

    // The restart: the snapshot on disk, loaded, then the node's fixup.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("adopted.bin");
    state.save_snapshot(&path).unwrap();
    let mut loaded = LedgerState::load_snapshot(&path).unwrap();
    Node::apply_genesis_config_to_loaded_snapshot(&mut loaded, Some(&g), &config_of(&g));

    assert_eq!(loaded.genesis_delegates.get(&gkey), Some(&adopted));
    assert_eq!(
        loaded.genesis_delegates.len(),
        g.gen_delegs_entries().len(),
        "the rest of the map is kept as it was"
    );
}

#[test]
fn a_snapshot_at_origin_takes_the_genesis_files_delegates() {
    let g = genesis();
    let mut state = LedgerState::new(ProtocolParameters::mainnet_defaults());
    Node::apply_genesis_config_to_loaded_snapshot(&mut state, Some(&g), &config_of(&g));
    assert_eq!(state.genesis_delegates.len(), g.gen_delegs_entries().len());
}

#[test]
fn a_haskell_import_keeps_its_imported_genesis_delegates() {
    let g = genesis();
    let (gkey, adopted) = rotated(&g);
    let mut pp = ProtocolParameters::mainnet_defaults();
    pp.protocol_version_major = 10;
    pp.committee_min_size = 0;
    let mut hs = dugite_serialization::haskell_snapshot::minimal_haskell_state_for_test(
        pp.clone(),
        pp.clone(),
    );
    hs.new_epoch_state
        .cert_state
        .dstate
        .genesis_delegates
        .insert(gkey, adopted);

    let state = Node::ledger_state_from_decoded_haskell_snapshot(&hs, &pp, &config_of(&g)).unwrap();
    assert_eq!(state.genesis_delegates.get(&gkey), Some(&adopted));
    assert_eq!(
        state.genesis_delegates.len(),
        1,
        "only the imported map: the genesis file does not add to it"
    );

    // An import with no map at all is not seeded from the file, which the chain may have
    // overtaken. Below protocol version 9 the ledger needs the map: the import is refused.
    let import = |major: u64| {
        let mut pp = pp.clone();
        pp.protocol_version_major = major;
        let hs = dugite_serialization::haskell_snapshot::minimal_haskell_state_for_test(
            pp.clone(),
            pp.clone(),
        );
        Node::ledger_state_from_decoded_haskell_snapshot(&hs, &pp, &config_of(&g))
    };
    assert!(import(9).unwrap().genesis_delegates.is_empty());
    let refusal = import(8).expect_err("refused").to_string();
    assert!(refusal.contains("replay"), "{refusal}");
}
