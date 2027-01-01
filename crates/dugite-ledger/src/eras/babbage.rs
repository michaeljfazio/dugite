/// Babbage era ledger rules (protocol version 7-8).
///
/// Babbage introduces:
/// - Reference inputs (read-only UTxO access without consuming)
/// - Inline datums (datums embedded directly in UTxO outputs)
/// - Reference scripts (scripts attached to UTxOs for sharing)
/// - Collateral return output (change from collateral forfeiture)
/// - Total collateral field (explicit collateral fee declaration)
///
/// The core LEDGER rule pipeline for valid transactions is identical to
/// Alonzo — reference inputs and inline datums affect validation, not the
/// apply pipeline itself. The key difference from Alonzo is in
/// `apply_invalid_tx`: Babbage supports `collateral_return`, so failed
/// script executions can return excess collateral to the submitter.
///
/// The transition from TPraos to Praos (VRF output changes from raw 64-byte
/// to Blake2b-256 hashed) is handled at the consensus layer, not here.
use std::collections::HashSet;

use dugite_primitives::block::{Block, BlockHeader};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash28;
use dugite_primitives::transaction::{Certificate, Transaction};
use tracing::debug;

use super::common;
use super::shelley::ShelleyRules;
use super::{EraRules, RuleContext};
use crate::state::substates::*;
use crate::state::{BlockValidationMode, LedgerError};
use crate::utxo_diff::UtxoDiff;

/// Stateless Babbage era rule strategy.
///
/// Delegates most methods to the same common helpers as Alonzo/Shelley.
/// The epoch transition is delegated to ShelleyRules since the pre-Conway
/// epoch boundary logic is identical across Shelley through Babbage.
#[derive(Default, Debug, Clone, Copy)]
pub struct BabbageRules;

impl BabbageRules {
    pub fn new() -> Self {
        BabbageRules
    }
}

impl EraRules for BabbageRules {
    /// Babbage block body validation.
    ///
    /// In a full implementation this would check ExUnit budgets and reference
    /// script size limits. For now we return `Ok(())` — these checks will be
    /// added when full block validation is implemented.
    /// Validate Babbage block body constraints.
    ///
    /// Checks that the total ExUnit budget (memory + steps) across all valid
    /// transactions does not exceed `max_block_ex_units` from protocol params.
    fn validate_block_body(
        &self,
        block: &Block,
        ctx: &RuleContext,
        _utxo: &UtxoSubState,
    ) -> Result<(), LedgerError> {
        common::validate_block_ex_units(block, ctx)
    }

    /// Apply a single valid Babbage transaction (IsValid=true).
    ///
    /// The pipeline is identical to Alonzo/Shelley:
    /// 1. Drain withdrawal accounts
    /// 2. Process Shelley-era certificates (no governance certs in Babbage)
    /// 3. Apply UTxO changes (consume inputs, produce outputs, accumulate fee)
    ///
    /// Babbage's new features (reference inputs, inline datums, reference scripts)
    /// affect the validation path, not the apply pipeline for valid transactions.
    fn apply_valid_tx(
        &self,
        tx: &Transaction,
        _mode: BlockValidationMode,
        ctx: &RuleContext,
        utxo: &mut UtxoSubState,
        certs: &mut CertSubState,
        gov: &mut GovSubState,
        epochs: &mut EpochSubState,
    ) -> Result<UtxoDiff, LedgerError> {
        // Step 1: Drain withdrawal accounts.
        common::drain_withdrawal_accounts(tx, certs);

        // Step 2: Process Shelley-era certificates.
        common::process_shelley_certs(tx, ctx.current_slot, ctx.tx_index, certs, epochs, gov);

        // Step 3: Apply UTxO changes.
        let diff = common::apply_utxo_changes(tx, utxo, certs, epochs);

        Ok(diff)
    }

    /// Apply an invalid Babbage transaction (IsValid=false, collateral consumption).
    ///
    /// Like Alonzo, collateral inputs are consumed when a Plutus script fails
    /// Phase-2 validation. The key Babbage enhancement is `collateral_return`:
    /// if present, excess collateral is returned to the submitter as a new UTxO
    /// output. The `apply_collateral_consumption` helper handles both cases
    /// (with and without collateral_return).
    fn apply_invalid_tx(
        &self,
        tx: &Transaction,
        _mode: BlockValidationMode,
        _ctx: &RuleContext,
        utxo: &mut UtxoSubState,
        certs: &mut CertSubState,
        epochs: &mut EpochSubState,
    ) -> Result<UtxoDiff, LedgerError> {
        let diff = common::apply_collateral_consumption(tx, utxo, certs, epochs);
        Ok(diff)
    }

    /// Process a Babbage epoch boundary transition.
    ///
    /// The pre-Conway epoch transition is identical across Shelley through Babbage.
    /// Delegates to `ShelleyRules` to avoid duplicating the logic.
    fn process_epoch_transition(
        &self,
        new_epoch: dugite_primitives::time::EpochNo,
        ctx: &RuleContext,
        utxo: &mut UtxoSubState,
        certs: &mut CertSubState,
        gov: &mut GovSubState,
        epochs: &mut EpochSubState,
        consensus: &mut ConsensusSubState,
    ) -> Result<(), LedgerError> {
        debug!("Babbage epoch transition: -> {}", new_epoch.0);
        ShelleyRules.process_epoch_transition(new_epoch, ctx, utxo, certs, gov, epochs, consensus)
    }

    /// Evolve nonce state after a Babbage block header.
    ///
    /// Same VRF-based nonce evolution as Shelley/Alonzo.
    fn evolve_nonce(
        &self,
        header: &BlockHeader,
        ctx: &RuleContext,
        consensus: &mut ConsensusSubState,
    ) {
        let first_slot_of_current_epoch = common::first_slot_of_shelley_epoch(
            ctx.current_epoch.0,
            ctx.shelley_transition_epoch,
            ctx.byron_epoch_length,
            ctx.epoch_length,
        );
        let first_slot_of_next_epoch = first_slot_of_current_epoch.saturating_add(ctx.epoch_length);

        // Babbage (proto >= 7): d is always (0, 1) (fully decentralized).
        // Babbage uses 3k/f stability window (not 4k/f).
        common::compute_shelley_nonce(
            header,
            ctx.current_slot,
            first_slot_of_current_epoch,
            first_slot_of_next_epoch,
            ctx.stability_window_3kf,
            0u64,
            1u64,
            consensus,
        );
    }

    /// Babbage minimum fee: `min_fee_a * tx_size + min_fee_b`.
    ///
    /// Same linear fee formula. Babbage adds `minFeeRefScriptCostPerByte` for
    /// reference script costs, but that is part of the fee calculation used in
    /// validation, not this base min_fee function.
    fn min_fee(&self, tx: &Transaction, ctx: &RuleContext, _utxo: &UtxoSubState) -> u64 {
        let tx_size = tx.raw_cbor.as_ref().map_or(0, |b| b.len() as u64);
        ctx.params
            .min_fee_a
            .checked_mul(tx_size)
            .and_then(|product| product.checked_add(ctx.params.min_fee_b))
            .unwrap_or(u64::MAX)
    }

    /// Handle hard fork state transformations when entering Babbage.
    ///
    /// Alonzo -> Babbage: ledger-side translation. In cardano-node the actual
    /// `ProtVer` bump to (7,0) is performed by the consensus Hard Fork
    /// Combinator (HFC) tick layered ABOVE the ledger STS — see
    /// `Cardano.Protocol.Crypto.Praos.Translation` and the HFC `Telescope`
    /// machinery in `ouroboros-consensus-cardano`. The pre-Conway ledger PPUP
    /// path (`ProposedPPUpdates` → `UPEC` → `NEWPP`) writes the new `ProtVer`
    /// into `curPParams` at the epoch boundary, and `prevPParams` captures the
    /// PRE-bump value (used by RUPD's `hardforkBabbageForgoRewardPrefilter`).
    ///
    /// Dugite must NOT write the new PV here. Doing so would race ahead of the
    /// PPUP application path (`shelley.rs::process_epoch_transition` lines
    /// 454–462 capture `old_proto_major` from `epochs.protocol_params` BEFORE
    /// PPUP runs at line 510, then `prev_pp` is set from `old_proto_major` at
    /// line 575–577). If `on_era_transition` (apply.rs Step 2) bumps PV before
    /// `process_epoch_transition` (Step 3) runs, `old_proto_major` reads the
    /// already-bumped value and `prev_pp.pv` ends up one boundary ahead of
    /// Haskell's `prevPParamsEpochStateL`. That breaks the prev-pv predicate
    /// used by Haskell's `hardforkBabbageForgoRewardPrefilter` and shifts the
    /// first effective reward-distribution boundary by one epoch (root cause
    /// of issue #626).
    ///
    /// After issue #624 the pre-Conway PPUP decoder correctly reads tx body
    /// key 6 across all five pre-Conway era decoders, so the PPUP path drives
    /// the PV bump exactly as in Haskell. This `on_era_transition` is now a
    /// no-op for Babbage — the era enum advance happens via `apply.rs:801`
    /// (`self.era = block.era`) and any state-shape changes are handled in
    /// the per-tx Babbage decoders + apply path.
    fn on_era_transition(
        &self,
        from_era: Era,
        ctx: &RuleContext,
        _utxo: &mut UtxoSubState,
        _certs: &mut CertSubState,
        _gov: &mut GovSubState,
        _consensus: &mut ConsensusSubState,
        _epochs: &mut EpochSubState,
    ) -> Result<(), LedgerError> {
        debug!(
            "{:?} -> Babbage era transition (ctx.era={:?}): no ledger-side state \
             mutation; PV bump driven by PPUP via UPEC/NEWPP",
            from_era, ctx.era
        );
        Ok(())
    }

    /// Compute the set of required VKey witnesses for a Babbage transaction.
    ///
    /// Same sources as Alonzo: spending inputs, withdrawals, certificates,
    /// and required_signers. Babbage's reference inputs do NOT require
    /// witnesses (they are read-only).
    fn required_witnesses(
        &self,
        tx: &Transaction,
        _ctx: &RuleContext,
        utxo: &UtxoSubState,
        _certs: &CertSubState,
        _gov: &GovSubState,
    ) -> HashSet<Hash28> {
        let mut witnesses = HashSet::new();

        // 1. Spending input pubkey hashes.
        // NOTE: reference_inputs are excluded — they don't require witnesses.
        for input in &tx.body.inputs {
            if let Some(output) = utxo.utxo_set.lookup(input) {
                if let Some(Credential::VerificationKey(hash)) = output.address.payment_credential()
                {
                    witnesses.insert(*hash);
                }
            }
        }

        // 2. Withdrawal key hashes.
        for reward_account in tx.body.withdrawals.keys() {
            if reward_account.len() >= 29 && reward_account[0] & 0x10 == 0 {
                let mut key_bytes = [0u8; 28];
                key_bytes.copy_from_slice(&reward_account[1..29]);
                witnesses.insert(Hash28::from_bytes(key_bytes));
            }
        }

        // 3. Certificate key hashes.
        for cert in &tx.body.certificates {
            match cert {
                Certificate::StakeRegistration(Credential::VerificationKey(hash))
                | Certificate::StakeDeregistration(Credential::VerificationKey(hash)) => {
                    witnesses.insert(*hash);
                }
                Certificate::StakeDelegation {
                    credential: Credential::VerificationKey(hash),
                    ..
                } => {
                    witnesses.insert(*hash);
                }
                Certificate::PoolRegistration(params) => {
                    witnesses.insert(params.operator);
                    for owner in &params.pool_owners {
                        witnesses.insert(*owner);
                    }
                }
                Certificate::PoolRetirement { pool_hash, .. } => {
                    witnesses.insert(*pool_hash);
                }
                _ => {}
            }
        }

        // 4. Required signers (Alonzo+ feature).
        // Required signers are Hash32 (28-byte key hashes zero-padded to 32 bytes).
        // Extract the 28-byte key hash for witness matching.
        for signer in &tx.body.required_signers {
            let mut key_bytes = [0u8; 28];
            key_bytes.copy_from_slice(&signer.as_bytes()[..28]);
            witnesses.insert(Hash28::from_bytes(key_bytes));
        }

        witnesses
    }
}

// ---------------------------------------------------------------------------
// Internal helpers for collateral stub state
// ---------------------------------------------------------------------------

#[cfg(test)]
use crate::state::{EpochSnapshots, StakeDistributionState};
#[cfg(test)]
use dugite_primitives::protocol_params::ProtocolParameters;
#[cfg(test)]
use dugite_primitives::value::Lovelace;
#[cfg(test)]
use std::collections::{BTreeMap, HashMap};
#[cfg(test)]
use std::sync::Arc;

/// Create a minimal CertSubState for testing collateral consumption.
#[cfg(test)]
fn make_empty_cert_sub() -> CertSubState {
    CertSubState {
        delegations: imbl::HashMap::new(),
        pool_params: Arc::new(HashMap::new()),
        future_pool_params: Default::default(),
        pending_retirements: HashMap::new(),
        vrf_key_hashes: Default::default(),
        reward_accounts: imbl::HashMap::new(),
        stake_key_deposits: imbl::HashMap::new(),
        pool_deposits: HashMap::new(),
        total_stake_key_deposits: 0,
        pointer_map: HashMap::new(),
        stake_distribution: StakeDistributionState {
            stake_map: HashMap::new(),
        },
        script_stake_credentials: HashSet::new(),
        pending_mir_reserves: std::collections::HashMap::new(),
        pending_mir_treasury: std::collections::HashMap::new(),
        pending_mir_delta_reserves: 0,
        pending_mir_delta_treasury: 0,
        bls_key_hashes: Default::default(),
        unusual: Default::default(),
    }
}

/// Create a minimal EpochSubState for testing collateral consumption.
#[cfg(test)]
fn make_empty_epoch_sub() -> EpochSubState {
    EpochSubState {
        snapshots: EpochSnapshots::default(),
        treasury: Lovelace(0),
        reserves: Lovelace(0),
        pending_reward_update: None,
        non_myopic: Default::default(),
        last_applied_rupd: None,
        pending_pp_updates: BTreeMap::new(),
        future_pp_updates: BTreeMap::new(),
        ptr_stake: HashMap::new(),
        ptr_stake_excluded: false,
        protocol_params: ProtocolParameters::mainnet_defaults(),
        prev_protocol_params: ProtocolParameters::mainnet_defaults(),
        prev_protocol_version_major: 7,
        prev_d: dugite_primitives::transaction::Rational {
            numerator: 0,
            denominator: 1,
        },
        rupd_addrs_rew: None,
        rupd_pulser_started: false,
        rupd_monetary: None,
        rupd_snapshot: None,
        rupd_fold: Default::default(),
        rupd_pulses: 0,
        pending_avvm_return: 0,
    }
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eras::{EraRules, EraRulesImpl, RuleContext};
    use crate::state::{BlockValidationMode, GovernanceState, StakeDistributionState};
    use crate::utxo::UtxoSet;
    use crate::utxo_diff::DiffSeq;
    use dugite_primitives::address::Address;
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::protocol_params::ProtocolParameters;
    use dugite_primitives::time::EpochNo;
    use dugite_primitives::transaction::{
        OutputDatum, TransactionBody, TransactionInput, TransactionOutput, TransactionWitnessSet,
    };
    use dugite_primitives::value::Lovelace;
    use dugite_primitives::value::Value;
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Arc;

    // -----------------------------------------------------------------------
    // Test helpers
    // -----------------------------------------------------------------------

    fn make_babbage_ctx(params: &ProtocolParameters) -> RuleContext<'_> {
        let delegates = Box::leak(Box::new(HashMap::new()));
        RuleContext {
            params,
            current_slot: 100,
            current_epoch: EpochNo(5),
            era: Era::Babbage,
            slot_config: None,
            node_network: None,
            genesis_delegates: delegates,
            update_quorum: 5,
            epoch_length: 432000,
            shelley_transition_epoch: 0,
            byron_epoch_length: 21600,
            stability_window: 129600,
            stability_window_3kf: 129600,
            randomness_stabilisation_window: 129600,
            tx_index: 0,
            conway_genesis: None,
            dijkstra_genesis: None,
            max_lovelace_supply: crate::state::MAX_LOVELACE_SUPPLY,
            leios_max_key_age: 0,
        }
    }

    fn make_utxo_sub(entries: Vec<(TransactionInput, TransactionOutput)>) -> UtxoSubState {
        let mut utxo_set = UtxoSet::new();
        for (input, output) in entries {
            utxo_set.insert(input, output);
        }
        UtxoSubState {
            utxo_set,
            diff_seq: DiffSeq::new(),
            epoch_fees: dugite_primitives::value::Pot(0),
            pending_donations: dugite_primitives::value::Pot(0),
        }
    }

    fn make_cert_sub() -> CertSubState {
        CertSubState {
            delegations: imbl::HashMap::new(),
            pool_params: Arc::new(HashMap::new()),
            future_pool_params: Default::default(),
            pending_retirements: HashMap::new(),
            vrf_key_hashes: Default::default(),
            reward_accounts: imbl::HashMap::new(),
            stake_key_deposits: imbl::HashMap::new(),
            pool_deposits: HashMap::new(),
            total_stake_key_deposits: 0,
            pointer_map: HashMap::new(),
            stake_distribution: StakeDistributionState {
                stake_map: HashMap::new(),
            },
            script_stake_credentials: HashSet::new(),
            pending_mir_reserves: std::collections::HashMap::new(),
            pending_mir_treasury: std::collections::HashMap::new(),
            pending_mir_delta_reserves: 0,
            pending_mir_delta_treasury: 0,
            bls_key_hashes: Default::default(),
            unusual: Default::default(),
        }
    }

    fn make_gov_sub() -> GovSubState {
        GovSubState {
            governance: Arc::new(GovernanceState::default()),
        }
    }

    fn make_epoch_sub() -> EpochSubState {
        use crate::state::EpochSnapshots;
        EpochSubState {
            snapshots: EpochSnapshots::default(),
            treasury: Lovelace(0),
            reserves: Lovelace(0),
            pending_reward_update: None,
            non_myopic: Default::default(),
            last_applied_rupd: None,
            pending_pp_updates: BTreeMap::new(),
            future_pp_updates: BTreeMap::new(),
            ptr_stake: HashMap::new(),
            ptr_stake_excluded: false,
            protocol_params: ProtocolParameters::mainnet_defaults(),
            prev_protocol_params: ProtocolParameters::mainnet_defaults(),
            prev_protocol_version_major: 7,
            prev_d: dugite_primitives::transaction::Rational {
                numerator: 0,
                denominator: 1,
            },
            rupd_addrs_rew: None,
            rupd_pulser_started: false,
            rupd_monetary: None,
            rupd_snapshot: None,
            rupd_fold: Default::default(),
            rupd_pulses: 0,
            pending_avvm_return: 0,
        }
    }

    fn make_output(address: Address, coin: u64) -> TransactionOutput {
        TransactionOutput {
            address,
            value: Value::lovelace(coin),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: true,
            raw_cbor: None,
        }
    }

    fn make_input(tx_id_byte: u8, index: u32) -> TransactionInput {
        TransactionInput {
            transaction_id: Hash32::from_bytes([tx_id_byte; 32]),
            index,
        }
    }

    fn make_tx(
        tx_id_byte: u8,
        inputs: Vec<TransactionInput>,
        outputs: Vec<TransactionOutput>,
        fee: u64,
    ) -> Transaction {
        let body = TransactionBody {
            inputs,
            outputs,
            fee: Lovelace(fee),
            ttl: None,
            certificates: vec![],
            withdrawals: BTreeMap::new(),
            auxiliary_data_hash: None,
            validity_interval_start: None,
            mint: BTreeMap::new(),
            script_data_hash: None,
            collateral: vec![],
            required_signers: vec![],
            network_id: None,
            collateral_return: None,
            total_collateral: None,
            reference_inputs: vec![],
            update: None,
            voting_procedures: BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: None,
            sub_transactions: vec![],
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: Vec::new(),
            account_balance_intervals: vec![],
            direct_deposits: ::std::collections::BTreeMap::new(),
            guards: Vec::new(),
        };
        Transaction {
            era: Era::Babbage,
            hash: Hash32::from_bytes([tx_id_byte; 32]),
            body,
            witness_set: TransactionWitnessSet {
                vkey_witnesses: vec![],
                native_scripts: vec![],
                bootstrap_witnesses: vec![],
                plutus_v1_scripts: vec![],
                plutus_v2_scripts: vec![],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                redeemers: vec![],
                raw_redeemers_cbor: None,
                raw_plutus_data_cbor: None,
                original_script_data_hash: None,
            },
            is_valid: true,
            auxiliary_data: None,
            raw_cbor: Some(vec![0u8; 200]),
            raw_body_cbor: None,
            raw_witness_cbor: None,
        }
    }

    fn make_consensus_sub() -> ConsensusSubState {
        ConsensusSubState {
            evolving_nonce: Hash32::ZERO,
            candidate_nonce: Hash32::ZERO,
            epoch_nonce: Hash32::ZERO,
            previous_epoch_nonce: Hash32::ZERO,
            lab_nonce: Hash32::ZERO,
            last_epoch_block_nonce: Hash32::ZERO,
            extra_entropy: dugite_primitives::nonce::Nonce::Neutral,
            rolling_nonce: Hash32::ZERO,
            first_block_hash_of_epoch: None,
            prev_epoch_first_block_hash: None,
            epoch_blocks_by_pool: Arc::new(HashMap::new()),
            epoch_block_count: 0,
            opcert_counters: HashMap::new(),
        }
    }

    fn make_enterprise_address(key_hash: Hash28) -> Address {
        let mut addr_bytes = vec![0x61]; // Enterprise, key credential, network 1
        addr_bytes.extend_from_slice(key_hash.as_bytes());
        Address::from_bytes(&addr_bytes).expect("valid enterprise address")
    }

    // -----------------------------------------------------------------------
    // Tests
    // -----------------------------------------------------------------------

    /// Verify that EraRulesImpl::for_era correctly maps Babbage.
    #[test]
    fn test_era_rules_impl_for_babbage() {
        assert!(matches!(
            EraRulesImpl::for_era(Era::Babbage),
            EraRulesImpl::Babbage(_)
        ));
    }

    /// validate_block_body returns Ok for an empty Babbage block (zero redeemers,
    /// so total ExUnits is 0 and the per-block budget check trivially passes).
    /// The budget enforcement itself is exercised by `common::validate_block_ex_units`
    /// tests.
    #[test]
    fn test_validate_block_body_succeeds() {
        let rules = BabbageRules::new();
        let params = ProtocolParameters::mainnet_defaults();
        let ctx = make_babbage_ctx(&params);
        let utxo = make_utxo_sub(vec![]);

        let block = dugite_primitives::block::Block {
            era: Era::Babbage,
            header: dugite_primitives::block::BlockHeader {
                header_hash: Hash32::ZERO,
                prev_hash: Hash32::ZERO,
                issuer_vkey: vec![],
                vrf_vkey: vec![],
                vrf_result: dugite_primitives::block::VrfOutput {
                    output: vec![],
                    proof: vec![],
                },
                block_number: dugite_primitives::time::BlockNo(0),
                slot: dugite_primitives::time::SlotNo(0),
                epoch_nonce: Hash32::ZERO,
                body_size: 0,
                body_hash: Hash32::ZERO,
                operational_cert: dugite_primitives::block::OperationalCert {
                    hot_vkey: vec![],
                    sequence_number: 0,
                    kes_period: 0,
                    sigma: vec![],
                },
                protocol_version: dugite_primitives::block::ProtocolVersion { major: 7, minor: 0 },
                kes_signature: vec![],
                nonce_vrf_output: vec![],
                nonce_vrf_proof: vec![],
                header_protocol: dugite_primitives::block::HeaderProtocol::Praos,
                leios: None,
            },
            transactions: vec![],
            raw_cbor: None,
            byron: None,
            dijkstra: None,
        };

        assert!(rules.validate_block_body(&block, &ctx, &utxo).is_ok());
    }

    /// Apply a valid Babbage transaction that spends a UTxO and produces a new one.
    #[test]
    fn test_apply_valid_tx_with_utxo() {
        let rules = BabbageRules::new();
        let params = ProtocolParameters::mainnet_defaults();
        let ctx = make_babbage_ctx(&params);

        let key_hash = Hash28::from_bytes([0x42; 28]);
        let addr = make_enterprise_address(key_hash);
        let input = make_input(0xAA, 0);
        let spent_output = make_output(addr.clone(), 5_000_000);
        let mut utxo = make_utxo_sub(vec![(input.clone(), spent_output)]);
        let mut certs = make_cert_sub();
        let mut gov = make_gov_sub();
        let mut epochs = make_epoch_sub();

        let new_output = make_output(addr, 4_800_000);
        let tx = make_tx(0x01, vec![input.clone()], vec![new_output], 200_000);
        let result = rules.apply_valid_tx(
            &tx,
            BlockValidationMode::ApplyOnly,
            &ctx,
            &mut utxo,
            &mut certs,
            &mut gov,
            &mut epochs,
        );
        assert!(result.is_ok());
        let diff = result.unwrap();

        assert_eq!(diff.deletes.len(), 1);
        assert_eq!(diff.inserts.len(), 1);
        assert_eq!(utxo.epoch_fees.0, 200_000);
        assert!(!utxo.utxo_set.contains(&input));
    }

    /// Apply an invalid Babbage transaction — collateral consumed WITH collateral_return.
    #[test]
    fn test_apply_invalid_tx_with_collateral_return() {
        let rules = BabbageRules::new();
        let params = ProtocolParameters::mainnet_defaults();
        let ctx = make_babbage_ctx(&params);

        let key_hash = Hash28::from_bytes([0x42; 28]);
        let addr = make_enterprise_address(key_hash);

        // Set up collateral input: 10 ADA.
        let collateral_input = make_input(0xCC, 0);
        let collateral_output = make_output(addr.clone(), 10_000_000);
        let mut utxo = make_utxo_sub(vec![(collateral_input.clone(), collateral_output)]);

        // Build an invalid transaction with collateral_return (Babbage feature).
        let mut tx = make_tx(0x02, vec![], vec![], 0);
        tx.is_valid = false;
        tx.body.collateral = vec![collateral_input.clone()];
        // Return 8 ADA, forfeit 2 ADA.
        tx.body.collateral_return = Some(make_output(addr, 8_000_000));
        tx.body.total_collateral = Some(Lovelace(2_000_000));

        let mut certs = make_empty_cert_sub();
        let mut epochs = make_empty_epoch_sub();
        let result = rules.apply_invalid_tx(
            &tx,
            BlockValidationMode::ApplyOnly,
            &ctx,
            &mut utxo,
            &mut certs,
            &mut epochs,
        );
        assert!(result.is_ok());
        let diff = result.unwrap();

        // Collateral input consumed.
        assert_eq!(diff.deletes.len(), 1);
        assert!(diff.deletes.iter().any(|(i, _)| *i == collateral_input));

        // Collateral return output created.
        assert_eq!(diff.inserts.len(), 1);

        // Fee is total_collateral (2 ADA), not the full collateral input (10 ADA).
        assert_eq!(utxo.epoch_fees.0, 2_000_000);

        // Collateral input removed from UTxO set.
        assert!(!utxo.utxo_set.contains(&collateral_input));
    }

    /// Apply an invalid Babbage transaction WITHOUT collateral_return (same as Alonzo).
    #[test]
    fn test_apply_invalid_tx_without_collateral_return() {
        let rules = BabbageRules::new();
        let params = ProtocolParameters::mainnet_defaults();
        let ctx = make_babbage_ctx(&params);

        let key_hash = Hash28::from_bytes([0x42; 28]);
        let addr = make_enterprise_address(key_hash);

        let collateral_input = make_input(0xCC, 0);
        let collateral_output = make_output(addr, 10_000_000);
        let mut utxo = make_utxo_sub(vec![(collateral_input.clone(), collateral_output)]);

        let mut tx = make_tx(0x02, vec![], vec![], 0);
        tx.is_valid = false;
        tx.body.collateral = vec![collateral_input.clone()];
        // No collateral_return, no total_collateral — full forfeiture.

        let mut certs = make_empty_cert_sub();
        let mut epochs = make_empty_epoch_sub();
        let result = rules.apply_invalid_tx(
            &tx,
            BlockValidationMode::ApplyOnly,
            &ctx,
            &mut utxo,
            &mut certs,
            &mut epochs,
        );
        assert!(result.is_ok());
        let diff = result.unwrap();

        assert_eq!(diff.deletes.len(), 1);
        assert!(diff.inserts.is_empty());
        // Full 10 ADA forfeited.
        assert_eq!(utxo.epoch_fees.0, 10_000_000);
    }

    /// Babbage min_fee matches the linear formula.
    #[test]
    fn test_min_fee_linear() {
        let rules = BabbageRules::new();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.min_fee_a = 44;
        params.min_fee_b = 155381;
        let ctx = make_babbage_ctx(&params);
        let utxo = make_utxo_sub(vec![]);

        let tx = make_tx(0x01, vec![], vec![], 0);
        let fee = rules.min_fee(&tx, &ctx, &utxo);
        assert_eq!(fee, 44 * 200 + 155381);
    }

    /// Alonzo -> Babbage bumps protocol_version to (7, 0). Mirrors the HFC
    /// era-crossing tick in cardano-node — the same class as the resolved
    /// Babbage→Conway PV9 bug (issue #481). See issue #615.
    #[test]
    fn test_on_era_transition_alonzo_to_babbage_does_not_bump_pv() {
        // After issue #626 fix: on_era_transition must NOT bump PV. Haskell's
        // HFC tick happens at the consensus layer, not the ledger STS. The PV
        // bump is driven by PPUP via UPEC/NEWPP at the same boundary, AFTER
        // `prevPParams` is captured. Bumping here races ahead of that capture
        // and breaks `hardforkBabbageForgoRewardPrefilter` semantics by one
        // boundary.
        let rules = BabbageRules::new();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 6;
        params.protocol_version_minor = 0;
        let ctx = make_babbage_ctx(&params);
        let mut utxo = make_utxo_sub(vec![]);
        let mut certs = make_cert_sub();
        let mut gov = make_gov_sub();
        let mut consensus = make_consensus_sub();
        let mut epochs = make_epoch_sub();
        epochs.protocol_params.protocol_version_major = 6;
        epochs.protocol_params.protocol_version_minor = 0;

        let result = rules.on_era_transition(
            Era::Alonzo,
            &ctx,
            &mut utxo,
            &mut certs,
            &mut gov,
            &mut consensus,
            &mut epochs,
        );
        assert!(result.is_ok());
        assert_eq!(
            epochs.protocol_params.protocol_version_major, 6,
            "on_era_transition must NOT bump PV — PPUP via UPEC/NEWPP does that",
        );
        assert_eq!(epochs.protocol_params.protocol_version_minor, 0);
    }

    /// Defensive: when ctx.era is unexpected, do NOT clobber the PV.
    #[test]
    fn test_on_era_transition_babbage_unexpected_ctx_era_no_clobber() {
        let rules = BabbageRules::new();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 9;
        // Wrongly claim Conway so we can verify the guard.
        let mut ctx = make_babbage_ctx(&params);
        ctx.era = Era::Conway;
        let mut utxo = make_utxo_sub(vec![]);
        let mut certs = make_cert_sub();
        let mut gov = make_gov_sub();
        let mut consensus = make_consensus_sub();
        let mut epochs = make_epoch_sub();
        epochs.protocol_params.protocol_version_major = 9;

        let result = rules.on_era_transition(
            Era::Alonzo,
            &ctx,
            &mut utxo,
            &mut certs,
            &mut gov,
            &mut consensus,
            &mut epochs,
        );
        assert!(result.is_ok());
        assert_eq!(
            epochs.protocol_params.protocol_version_major, 9,
            "BabbageRules must not bump PV when ctx.era != Babbage",
        );
    }

    /// required_witnesses includes required_signers and excludes reference inputs.
    #[test]
    fn test_required_witnesses_excludes_reference_inputs() {
        let rules = BabbageRules::new();
        let params = ProtocolParameters::mainnet_defaults();
        let ctx = make_babbage_ctx(&params);

        let key_hash = Hash28::from_bytes([0x42; 28]);
        let addr = make_enterprise_address(key_hash);

        // Set up a spending input and a reference input in the UTxO.
        let spending_input = make_input(0xAA, 0);
        let reference_input = make_input(0xBB, 0);
        let spending_output = make_output(addr.clone(), 5_000_000);
        let reference_output = make_output(addr, 3_000_000);
        let utxo = make_utxo_sub(vec![
            (spending_input.clone(), spending_output),
            (reference_input.clone(), reference_output),
        ]);
        let certs = make_cert_sub();
        let gov = make_gov_sub();

        let mut tx = make_tx(0x01, vec![spending_input], vec![], 200_000);
        tx.body.reference_inputs = vec![reference_input];

        let witnesses = rules.required_witnesses(&tx, &ctx, &utxo, &certs, &gov);
        // Spending input requires witness.
        assert!(witnesses.contains(&key_hash));
        // Only 1 witness — reference input does not add one.
        assert_eq!(witnesses.len(), 1);
    }
}
