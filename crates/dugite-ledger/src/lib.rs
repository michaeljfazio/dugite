//! Cardano ledger: UTxO management, transaction validation, rewards, governance.

#[cfg(any(test, feature = "test-fixtures"))]
#[doc(hidden)]
pub mod byron_fixture;
pub mod eras;
pub mod ledger_seq;
pub mod plutus;
pub mod state;
#[cfg(test)]
mod test_log;
pub mod utxo;
pub mod utxo_diff;
pub mod utxo_store;
pub mod validation;

pub use plutus::{
    evaluate_plutus_scripts, evaluate_plutus_scripts_with_reports, PlutusError, RedeemerReport,
    SlotConfig,
};
pub use state::reward_pulser::{start_step_eta, StartStepEta};
#[doc(hidden)]
pub use state::Rat;
pub use state::{
    check_snapshot_backend_match, compute_reward_update, era_rule_disagreements,
    forced_reward_update, infer_backend_from_snapshot, pulsing_wire_view, start_era,
    BackendCheckResult, BlockValidationMode, CertSubState, ConsensusSubState, EpochSubState,
    ForcedRewardUpdate, GenesisConfig, GovSubState, LedgerState, LedgerStateSnapshot,
    PulsingWireView, ShelleyGenesisTerms, Sidecar, SnapshotBackend, SnapshotMeta, UtxoSubState,
    WirePoolRewardInfo,
};
pub use utxo::{CompositeUtxoView, UtxoLookup, UtxoSet};
pub use utxo_diff::{DiffSeq, UtxoDiff};
pub use utxo_store::{UtxoStore, UtxoStoreFailure};
pub use validation::{
    evaluate_native_script, validate_transaction, validate_transaction_with_pools, ValidationError,
};
