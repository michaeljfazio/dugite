//! A transaction with sub-transactions: SUBLEDGERS, and what the top level is asked because of
//! them.
//!
//! LEDGER runs SUBLEDGERS first (`Rules/Ledger.hs:392-427`), a fold of SUBLEDGER over the
//! sub-transactions in their order. One that fails fails the transaction, and nothing of it is
//! applied. The fold goes on after a failure, and so does LEDGER: the failures of all levels are
//! reported together (`Rules/SubLedgers.hs:141-146`; `trans` keeps the failures and returns the
//! state, `Control/State/Transition/Extended.hs:730-740`). Each is judged by the rules of a
//! transaction ([`super::super::validate_level`], in the form of [`as_transaction`]) with these
//! differences:
//!
//! - the outputs it names are looked up in the UTxO before the transaction, and no level can spend
//!   or read what another one creates (`Rules/Utxo.hs:369-375`, asked of every level at once). What
//!   it spends must also be in the UTxO those before it leave (`Rules/SubUtxo.hs:247-248`);
//! - accounts, certificates, votes and proposals are judged on the state that the ones before it
//!   have left, as the top level's are on what all of them have left ([`after`]);
//! - a script that any level provides serves it, and missing or unneeded scripts are the top
//!   level's failure (`Rules/Utxow.hs:253-288`);
//! - fee, balance, collateral, size and execution units are the whole transaction's
//!   ([`is_asked_of_the_batch`]);
//! - PlutusV1 to V3 cannot run in it at all (`TxInfo.hs:530-541`), and what runs, runs with the
//!   scripts of the top level, once every level has passed.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::EpochNo;
use dugite_primitives::transaction::{
    Certificate, GovAction, GovActionId, NativeScript, PoolParams, SubTransaction, Transaction,
    TransactionBody, TransactionInput,
};
use dugite_primitives::value::Lovelace;
use dugite_uplc::phase_two::ContextError;

use super::guards::check_guard_datums;
use super::{apply_direct_deposits, dijkstra_account_key, is_in_legacy_mode};
use crate::state::DRepRegistration;
use crate::utxo::UtxoLookup;
use crate::validation::phase1::{dijkstra_batch_balance, script_hashes_needed, wide_value};
use crate::validation::{
    failing_native_scripts_among, native_scripts_provided, plutus_script_version_map,
    validate_level, ActiveProposal, Contains, Level, ValidationContext, ValidationError,
};

/// `sub` as a transaction of its own, for the rules that every level shares. It has the validity
/// tag of the transaction it is part of (`topIsPhase2Valid`, `Rules/SubLedger.hs`).
///
/// The guards it requires of the top level are not in it: they are checked against the top level's
/// guards, not its own.
pub(crate) fn as_transaction(sub: &SubTransaction, is_valid: bool) -> Transaction {
    let mut level = sub.as_transaction(is_valid);
    level.body.required_top_level_guards.clear();
    level
}

/// The scripts that the levels of a transaction provide to one another: `scriptsProvided`, which is
/// one map for all of them (`UTxO.hs:180-187`).
pub(crate) struct Provided {
    pub natives: BTreeMap<Hash28, NativeScript>,
    /// The language of each Plutus script.
    pub plutus: HashMap<Hash28, u8>,
}

impl Provided {
    /// It hashes and copies every script: once for a transaction, not for each level.
    pub fn by(tx: &Transaction, utxo: &dyn UtxoLookup) -> Self {
        Provided {
            natives: native_scripts_provided(tx, utxo),
            plutus: plutus_script_version_map(tx, utxo),
        }
    }
}

/// Whether `error` is of a rule that is asked of the whole transaction and not of each level:
/// UTXO's fee, balance and size, LEDGER's limit on reference scripts, UTXOW's missing and unneeded
/// scripts, and the native scripts, which [`judge_sub_transactions`] evaluates with those of every
/// level.
pub(crate) fn is_asked_of_the_batch(error: &ValidationError) -> bool {
    use ValidationError as E;
    matches!(
        error,
        E::FeeTooSmall { .. }
            | E::ValueNotConserved { .. }
            | E::TxTooLarge { .. }
            | E::RefScriptsSizeTooBig { .. }
            | E::MissingScriptWitness(_)
            | E::MissingWithdrawalScriptWitness(_)
            | E::MissingCertificateScriptWitness(_)
            | E::ExtraneousScriptWitness { .. }
            | E::NativeScriptFailed { .. }
            | E::InvalidTxHasNothingToEvaluate
    )
}

/// SUBLEDGERS: judges the sub-transactions of `tx` one after another. Returns the state they leave, and what fails in any of them.
///
/// Those of a phase-2-invalid transaction leave everything as it was.
pub(in crate::validation) fn judge_sub_transactions(
    tx: &Transaction,
    utxo: &dyn UtxoLookup,
    params: &ProtocolParameters,
    slot: u64,
    original: &ValidationContext,
) -> (ValidationContext, Vec<ValidationError>) {
    let mut state = original.clone();
    let mut failures = Vec::new();
    let mut changes = UtxoChanges::default();
    let provided = Provided::by(tx, utxo);
    for sub in &tx.body.sub_transactions {
        let level = as_transaction(sub, tx.is_valid);
        let needed = script_hashes_needed(&level, utxo);
        let mut errors = Vec::new();

        // `Rules/SubUtxo.hs:247-248`: what it spends has to be in the UTxO that those before have
        // left. That everything is in the original UTxO is asked by the top level, for all of them.
        let gone = changes.missing(&sub.inputs, utxo);
        if !gone.is_empty() {
            let inputs = gone.iter().map(ToString::to_string).collect();
            errors.push(ValidationError::SubBadInputsUTxO { inputs });
        }
        if tx.is_valid {
            changes.apply(sub);
        }

        // Whatever `isValid` says, as every error of the translation.
        for hash in &needed {
            if let Some(language @ 1..=3) = provided.plutus.get(hash) {
                errors.push(ValidationError::Phase2ContextError(
                    ContextError::UnsupportedScriptInSubTx {
                        language: *language,
                        tx_id: sub.tx_id.to_hex(),
                    },
                ));
            }
        }

        // `validateFailedBabbageScripts` with the scripts of every level and the signers, interval
        // and guards of this one (`Rules/SubUtxow.hs:224-229`).
        let failing = failing_native_scripts_among(&level, &provided.natives, Some(&needed));
        if !failing.is_empty() {
            let hashes = failing.iter().map(|hash| hash.to_hex()).collect();
            errors.push(ValidationError::NativeScriptFailed { hashes });
        }
        check_guard_datums(&sub.required_top_level_guards, &provided, &mut errors);

        let of_the_sub = Level {
            original,
            context: &state,
            is_sub: true,
            failing: !failures.is_empty(),
            plutus_scripts: Some(&provided.plutus),
        };
        if let Err(more) = validate_level(&level, utxo, params, slot, 0, None, of_the_sub) {
            errors.extend(more);
        }
        if tx.is_valid {
            // GOV leaves out a proposal that follows none, and goes on (`Conway/Rules/Gov.hs`,
            // `processProposal`). The other failures do not keep the state from changing.
            let follows_none = |error: &ValidationError| match error {
                ValidationError::InvalidPrevGovActionId { action_index, .. } => Some(*action_index),
                _ => None,
            };
            let left_out: Vec<u32> = errors.iter().filter_map(follows_none).collect();
            state = after(state, &level, &left_out, params);
        }
        let in_the_sub = |error| ValidationError::InSubTransaction {
            sub_tx: sub.tx_id.to_hex(),
            error: Box::new(error),
        };
        failures.extend(errors.into_iter().map(in_the_sub));
    }
    (state, failures)
}

/// What the sub-transactions spend and read, `allSubTxInputs` (cardano-ledger 12.0.1
/// `Dijkstra/TxBody.hs` L1555-1562).
pub(in crate::validation) fn inputs_of_sub_transactions(
    body: &TransactionBody,
) -> impl Iterator<Item = &TransactionInput> {
    let subs = body.sub_transactions.iter();
    subs.flat_map(|sub| sub.inputs.iter().chain(&sub.reference_inputs))
}

/// What sub-transactions have changed in the UTxO. Each takes out what it spends and then puts in
/// its outputs (`updateUTxOAndInstantStake`, `Shelley/Rules/Utxo.hs` L618-633).
#[derive(Default)]
struct UtxoChanges(HashMap<TransactionInput, bool>);

impl UtxoChanges {
    fn apply(&mut self, sub: &SubTransaction) {
        let spent = sub.inputs.iter().map(|input| (input.clone(), false));
        self.0.extend(spent);
        self.0.extend((0..sub.outputs.len() as u32).map(|index| {
            let transaction_id = sub.tx_id;
            let output = TransactionInput {
                transaction_id,
                index,
            };
            (output, true)
        }));
    }

    /// Those of `inputs` that are not in `utxo` with these changes.
    fn missing(
        &self,
        inputs: &[TransactionInput],
        utxo: &dyn UtxoLookup,
    ) -> BTreeSet<TransactionInput> {
        let is_there = |input: &&TransactionInput| match self.0.get(input) {
            Some(there) => *there,
            None => utxo.lookup(input).is_some(),
        };
        inputs.iter().filter(|i| !is_there(i)).cloned().collect()
    }
}

/// The inputs the top level spends that are not in the UTxO the sub-transactions leave, which is
/// the original one if the transaction is phase-2 invalid.
pub(in crate::validation) fn inputs_gone_after_sub_transactions(
    tx: &Transaction,
    utxo: &dyn UtxoLookup,
) -> Vec<TransactionInput> {
    let mut changes = UtxoChanges::default();
    for sub in tx.body.sub_transactions.iter().filter(|_| tx.is_valid) {
        changes.apply(sub);
    }
    let gone = changes.missing(&tx.body.inputs, utxo);
    gone.into_iter().collect()
}

/// `ValueNotConservedInLegacyMode` (`Rules/Utxo.hs:401-410`): a top level that runs PlutusV1 to V3
/// balances without its sub-transactions too, because such a script sees a transaction without
/// them. `pools` are those the sub-transactions have left: one that they register is paid for.
pub(in crate::validation) fn check_legacy_balance(
    tx: &Transaction,
    utxo: &dyn UtxoLookup,
    params: &ProtocolParameters,
    pools: Option<&dyn Contains<Hash28>>,
    errors: &mut Vec<ValidationError>,
) {
    let has_subs = tx.era >= Era::Dijkstra && !tx.body.sub_transactions.is_empty();
    // Without sub-transactions it is the balance that every transaction must have.
    if !has_subs || !tx.is_valid || !is_in_legacy_mode(tx, utxo) {
        return;
    }
    let alone = dijkstra_batch_balance(&tx.body, &[], utxo, params, pools);
    if alone.consumed != alone.produced || !alone.tokens_agree() {
        errors.push(ValidationError::ValueNotConservedInLegacyMode {
            consumed: wide_value(alone.consumed, &alone.consumed_assets),
            produced: wide_value(alone.produced, &alone.produced_assets),
        });
    }
}

/// The state after `level`, a sub-transaction, without its proposals `left_out`: SUBENTITIES
/// (`Rules/SubEntities.hs:259-285`) and SUBGOV (`Rules/SubLedger.hs`), as far as a rule of Dijkstra
/// reads it. The delegations to DReps are not among that: a withdrawal needs none any more
/// (`Rules/Ledger.hs:553`).
///
/// For one that has passed it must be what [`crate::state`]'s application leaves; `tx_context`'s
/// tests compare the two.
pub(crate) fn after(
    mut state: ValidationContext,
    level: &Transaction,
    left_out: &[u32],
    params: &ProtocolParameters,
) -> ValidationContext {
    let body = &level.body;
    if let Some(accounts) = &mut state.reward_accounts {
        for (address, amount) in &body.withdrawals {
            let account = dijkstra_account_key(address).and_then(|key| accounts.get_mut(&key));
            if let Some(balance) = account {
                balance.0 = balance.0.saturating_sub(amount.0);
            }
        }
    }
    for certificate in &body.certificates {
        apply_certificate(&mut state, certificate, params);
    }
    if let Some(accounts) = &mut state.reward_accounts {
        // The accounts have been checked, by `check_direct_deposits`.
        let _ = apply_direct_deposits(&body.direct_deposits, accounts);
    }
    if !body.proposal_procedures.is_empty() {
        let epoch = EpochNo(state.current_epoch.unwrap_or(0));
        let proposals = Arc::make_mut(state.active_proposals.get_or_insert_default());
        for (index, proposal) in body.proposal_procedures.iter().enumerate() {
            let index = index as u32;
            if left_out.contains(&index) {
                continue;
            }
            let id = GovActionId {
                transaction_id: level.hash,
                action_index: index,
            };
            if let GovAction::UpdateCommittee { members_to_add, .. } = &proposal.gov_action {
                let members = members_to_add.keys().map(Credential::to_typed_hash32);
                Arc::make_mut(state.committee_members.get_or_insert_default()).extend(members);
            }
            let proposal = ActiveProposal {
                gov_action: proposal.gov_action.clone(),
                return_addr: proposal.return_addr.clone(),
                deposit: proposal.deposit,
                expires_after_epoch: EpochNo(epoch.0 + params.gov_action_lifetime),
                proposed_in_epoch: epoch,
            };
            proposals.insert(id, proposal);
        }
    }
    state
}

fn apply_certificate(
    state: &mut ValidationContext,
    certificate: &Certificate,
    params: &ProtocolParameters,
) {
    match certificate {
        // The delegation that some of them make changes nothing that a rule reads.
        Certificate::StakeRegistration(who)
        | Certificate::ConwayStakeRegistration {
            credential: who, ..
        }
        | Certificate::RegStakeDeleg {
            credential: who, ..
        }
        | Certificate::RegStakeVoteDeleg {
            credential: who, ..
        }
        | Certificate::VoteRegDeleg {
            credential: who, ..
        } => {
            let key = who.to_typed_hash32();
            if let Some(accounts) = &mut state.reward_accounts {
                accounts.entry(key).or_insert(Lovelace(0));
            }
            if let Some(deposits) = &mut state.stake_key_deposits {
                deposits.insert(key, params.key_deposit.0);
            }
        }
        Certificate::StakeDeregistration(who)
        | Certificate::ConwayStakeDeregistration {
            credential: who, ..
        } => {
            let key = who.to_typed_hash32();
            if let Some(accounts) = &mut state.reward_accounts {
                accounts.remove(&key);
            }
            if let Some(deposits) = &mut state.stake_key_deposits {
                deposits.remove(&key);
            }
        }
        Certificate::PoolRegistration(pool) => register_pool(state, pool),
        Certificate::RegDRep {
            credential,
            deposit,
            anchor,
        } => {
            let key = credential.to_typed_hash32();
            if let Some(dreps) = &mut state.registered_dreps {
                dreps.insert(key);
            }
            if let Some(registry) = &mut state.drep_registry {
                // Only the deposit is read.
                let epoch = EpochNo(state.current_epoch.unwrap_or(0));
                let drep = DRepRegistration {
                    credential: credential.clone(),
                    deposit: *deposit,
                    anchor: anchor.clone(),
                    registered_epoch: epoch,
                    drep_expiry: epoch,
                    active: true,
                    delegs: Default::default(),
                };
                registry.insert(key, drep);
            }
        }
        Certificate::UnregDRep { credential, .. } => {
            let key = credential.to_typed_hash32();
            if let Some(dreps) = &mut state.registered_dreps {
                dreps.remove(key);
            }
            if let Some(registry) = &mut state.drep_registry {
                registry.remove(&key);
            }
        }
        // `checkAndOverwriteCommitteeMemberState`: over whatever the member had.
        Certificate::CommitteeHotAuth {
            cold_credential,
            hot_credential,
        } => {
            let hot = Some(hot_credential.to_typed_hash32());
            set_committee_member(state, cold_credential.to_typed_hash32(), hot);
        }
        Certificate::CommitteeColdResign {
            cold_credential, ..
        } => set_committee_member(state, cold_credential.to_typed_hash32(), None),
        _ => {}
    }
}

/// `cold` authorises `hot`, or resigns.
fn set_committee_member(state: &mut ValidationContext, cold: Hash32, hot: Option<Hash32>) {
    if let Some(resigned) = &mut state.committee_resigned {
        let resigned = Arc::make_mut(resigned);
        match hot {
            Some(_) => resigned.remove(&cold),
            None => resigned.insert(cold),
        };
    }
    let Some(hot_keys) = &mut state.committee_hot_key_by_cold else {
        return;
    };
    let hot_keys = Arc::make_mut(hot_keys);
    match hot {
        Some(hot) => hot_keys.insert(cold, hot),
        None => hot_keys.remove(&cold),
    };
    // A handful: the committee's members only.
    let authorized = hot_keys.values().copied().collect();
    state.committee_authorized_hot_keys = Some(Arc::new(authorized));
    if let Some(enacted) = &state.committee_enacted_cold {
        let elected = hot_keys.iter().filter(|(cold, _)| enacted.contains(*cold));
        let elected = elected.map(|(_, hot)| *hot).collect();
        state.committee_authorized_elected_hot_keys = Some(Arc::new(elected));
    }
}

/// POOL's `RegPool`, which has been judged.
fn register_pool(state: &mut ValidationContext, new: &PoolParams) {
    if let Some(registry) = &mut state.registered_vrf_keys {
        Arc::make_mut(registry).apply(new);
    }
    if let Some(pools) = &mut state.registered_pools {
        pools.insert(new.operator);
    }
}
