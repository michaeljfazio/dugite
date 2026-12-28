//! The genesis-derived configuration of a running ledger, and the ONE place it is applied.
//!
//! Haskell reads these values from `Globals`/the era configuration, which are built from the
//! genesis files on every start. They are never part of the ledger state a snapshot carries, so
//! a ledger that did not come straight from genesis (a snapshot restore, a Haskell/Mithril
//! import, a rollback that adopts a snapshot) has to be given them again.
//!
//! Before [`GenesisConfig`] each of those paths re-applied its own subset by hand. The subsets
//! drifted: a restart from a snapshot ran with the decoder's mainnet `maxLovelaceSupply` for as
//! long as nothing re-applied it, so a network whose supply is not mainnet's froze its reward
//! pulser's `totalStake` from the wrong supply and paid every pool the wrong reward.
//!
//! # What Haskell does, and so what this does
//!
//! * The supply is configuration, rebuilt from the genesis file on every start
//!   (cardano-ledger `cardano-ledger-shelley-1.20.0.1`, the version at the pinned `95b369053f`;
//!   `Shelley/Genesis.hs` L774: `maxLovelaceSupply = sgMaxLovelaceSupply genesis` in
//!   `mkShelleyGlobals`; ouroboros-consensus-cardano `0.26.0.3`
//!   `Shelley/Ledger/Ledger.hs`: `shelleyLedgerGlobals :: !SL.Globals -- ^ Derived from
//!   'shelleyLedgerGenesis'`). Every consumer reads it from there: `Rules/Rupd.hs`
//!   L116 `maxLL <- asks maxLovelaceSupply`, L130 `startStep slotsPerEpoch b es maxsupply asc k`,
//!   whose `PulsingReward.hs` L144 is `totalStake = circulation es maxSupply`. The ledger state a snapshot stores
//!   (`ShelleyLedgerState`: tip, `NewEpochState`, transition) has no such field, and the
//!   `ShelleyLedgerConfig` holding `Globals` is not part of it.
//! * The reserves, by contrast, are ledger state (`PulsingReward.hs` L304-306):
//!   `circulation (EpochState acnt _ _ _) supply = supply <-> casReserves acnt`. A snapshot restore decodes them as written
//!   (ouroboros-consensus `5.4.0.1` `LedgerDB/V2.hs`: `initFromSnapshot` takes only the codec
//!   config), so applying the configuration never resets them.
//! * The Conway genesis (constitution, committee, DReps) enters the ledger only at the
//!   Babbage-to-Conway translation, from the config's `ConwayGenesis`
//!   (`Translation.hs`: `type instance TranslationContext ConwayEra = ConwayGenesis`,
//!   `translateGovState ctxt@ConwayGenesis {..}` ... `cgsConstitutionL .~ cgConstitution`), so the
//!   ledger keeps the config's value, not the on-chain constitution at restart.
//! * Praos nonces start from the genesis hash only at genesis (`initialChainDepState`); a
//!   restored ledger carries its own.
//!
//! [`LedgerState::apply_genesis_config`] destructures [`GenesisConfig`] and
//! [`ShelleyGenesisTerms`] WITHOUT a `..`, so a genesis-derived field added to either is a
//! compile error until the apply function handles it, and every path that produces a running
//! ledger goes through that function.

use super::{LedgerState, Lovelace};
use crate::eras::ConwayGenesisInit;
use crate::plutus::SlotConfig;
use dugite_primitives::era::Era;
use dugite_primitives::genesis::DijkstraGenesis;
use dugite_primitives::hash::Hash32;
use dugite_primitives::network::NetworkId;
use std::collections::BTreeMap;
use std::sync::Arc;

/// The terms read from the Shelley genesis file. Absent for a Byron-only configuration.
#[derive(Debug, Clone)]
pub struct ShelleyGenesisTerms {
    /// `maxLovelaceSupply` (Haskell `Globals.maxLovelaceSupply`).
    pub max_lovelace_supply: u64,
    /// `epochLength`.
    pub epoch_length: u64,
    /// `securityParam` (k).
    pub security_param: u64,
    /// The Plutus `SlotConfig`, anchored at the Shelley hard-fork boundary.
    pub slot_config: SlotConfig,
    /// `updateQuorum`.
    pub update_quorum: u64,
    /// For how many slots a KES key lasts: `maxKESEvolutions * slotsPerKESPeriod`.
    pub kes_key_lifetime: u64,
    /// `genDelegs` as `(genesis key hash, delegate key hash, VRF key hash)` raw bytes. The
    /// They are for a ledger without a block; any other has its own map
    /// (see [`LedgerState::seed_genesis_delegates_if_absent`]).
    pub genesis_delegates: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)>,
}

/// Every genesis- or config-derived value the ledger keeps outside its persisted state.
#[derive(Debug, Clone)]
pub struct GenesisConfig {
    /// The Shelley genesis terms; `None` when no Shelley genesis is configured.
    pub shelley: Option<ShelleyGenesisTerms>,
    /// The Shelley genesis file's hash (`initNonce`).
    pub genesis_hash: Option<Hash32>,
    /// Number of Byron epochs before the Shelley hard fork.
    pub shelley_transition_epoch: u64,
    /// Byron epoch length in slots (10 * k); 0 selects the mainnet default.
    pub byron_epoch_length: u64,
    /// The chain's `ProtocolMagicId`.
    pub network_magic: u64,
    /// The ledger's network (`Globals.networkId`), from the Shelley genesis `networkId`.
    pub node_network: NetworkId,
    /// The Conway genesis, for the era-transition rules.
    pub conway_genesis_init: Option<ConwayGenesisInit>,
    /// The Dijkstra genesis. Without one the ledger cannot enter that era.
    pub dijkstra_genesis: Option<Arc<DijkstraGenesis>>,
    /// The `TestXHardForkAtEpoch` triggers from the node config.
    pub hard_fork_triggers: BTreeMap<Era, u64>,
}

impl LedgerState {
    /// Apply the genesis-derived configuration to this ledger, and remember it so that a later
    /// [`Self::adopt_snapshot_state`] applies the same configuration to the state it adopts.
    ///
    /// This never touches chain state: it sets fields only. A chain without a block has its
    /// start era from here ([`super::start_era`]). In particular it does NOT reset
    /// `epochs.reserves` to the supply (a restored ledger's reserves are chain state; a fresh
    /// genesis ledger resets them with [`Self::reset_reserves_to_max_supply`]), and it does NOT
    /// seed the Praos nonces from the genesis hash (a fresh ledger does that with
    /// [`Self::set_genesis_hash`]; a restored one carries its own nonces).
    pub fn apply_genesis_config(&mut self, config: &GenesisConfig) {
        // No `..`: a new field is a compile error here until it is applied.
        let GenesisConfig {
            shelley,
            genesis_hash,
            shelley_transition_epoch,
            byron_epoch_length,
            network_magic,
            node_network,
            conway_genesis_init,
            dijkstra_genesis,
            hard_fork_triggers,
        } = config;

        if let Some(ShelleyGenesisTerms {
            max_lovelace_supply,
            epoch_length,
            security_param,
            slot_config,
            update_quorum,
            genesis_delegates,
            kes_key_lifetime,
        }) = shelley
        {
            self.apply_max_lovelace_supply(*max_lovelace_supply);
            self.set_epoch_length(*epoch_length, *security_param);
            self.kes_key_lifetime = *kes_key_lifetime;
            self.set_slot_config(*slot_config);
            self.set_update_quorum(*update_quorum);
            if !genesis_delegates.is_empty() {
                self.seed_genesis_delegates_if_absent(genesis_delegates);
            }
        }
        // Sets the magic and a magic-derived network; the genesis `networkId` then overrides it.
        self.set_shelley_transition(
            *shelley_transition_epoch,
            *byron_epoch_length,
            *network_magic,
        );
        self.set_node_network(*node_network);
        if let Some(hash) = genesis_hash {
            self.genesis_hash = *hash;
        }
        self.conway_genesis_init = conway_genesis_init.clone();
        self.dijkstra_genesis = dijkstra_genesis.clone();
        self.set_hard_fork_triggers(hard_fork_triggers.clone());
        if self.tip.point == dugite_primitives::block::Point::Origin {
            self.era = super::start_era(hard_fork_triggers, *shelley_transition_epoch);
        }

        self.genesis_config = Some(Arc::new(config.clone()));
    }

    /// Set `max_lovelace_supply` and nothing else: safe on a restored ledger, whose reserves
    /// are chain state.
    pub fn apply_max_lovelace_supply(&mut self, max: u64) {
        self.max_lovelace_supply = max;
    }

    /// Reset the reserves to the configured supply. Genesis only: a fresh ledger starts with
    /// every lovelace in the reserves and `seed_genesis_utxos` then deducts the initial funds.
    /// Never call this on a restored state.
    pub fn reset_reserves_to_max_supply(&mut self) {
        self.epochs.reserves = Lovelace(self.max_lovelace_supply);
    }

    /// The genesis configuration last applied, if any.
    pub fn genesis_config(&self) -> Option<&GenesisConfig> {
        self.genesis_config.as_deref()
    }
}
