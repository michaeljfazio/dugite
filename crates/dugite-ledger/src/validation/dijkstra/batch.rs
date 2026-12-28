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
//! - the outputs it names are looked up in the UTxO before the transaction: no level can spend or
//!   read what another one creates (`Rules/SubUtxo.hs:215-262`);
//! - accounts, certificates, votes and proposals are judged on the state that the ones before it
//!   have left, as the top level's are on what all of them have left ([`after`]);
//! - a script that any level provides serves it, and missing or unneeded scripts are the top
//!   level's failure (`Rules/Utxow.hs:253-288`);
//! - fee, balance, collateral, size and execution units are the whole transaction's
//!   ([`is_asked_of_the_batch`]);
//! - PlutusV1 to V3 cannot run in it at all (`TxInfo.hs:530-541`).

use std::collections::{BTreeMap, HashMap, HashSet};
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
use crate::validation::phase1::{dijkstra_batch_balance, script_hashes_needed};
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
    // The decoder does the same for the top level: a guard that is a key has to sign.
    let signs = |guard: &Credential| match guard {
        Credential::VerificationKey(hash) => Some(hash.to_hash32_padded()),
        Credential::Script(_) => None,
    };
    Transaction {
        hash: sub.tx_id,
        era: Era::Dijkstra,
        body: TransactionBody {
            inputs: sub.inputs.clone(),
            outputs: sub.outputs.clone(),
            ttl: sub.ttl,
            certificates: sub.certificates.clone(),
            withdrawals: sub.withdrawals.clone(),
            auxiliary_data_hash: sub.auxiliary_data_hash,
            validity_interval_start: sub.validity_interval_start,
            mint: sub.mint.clone(),
            script_data_hash: sub.script_data_hash,
            required_signers: sub.guards.iter().filter_map(signs).collect(),
            network_id: sub.network_id,
            reference_inputs: sub.reference_inputs.clone(),
            voting_procedures: sub.voting_procedures.clone(),
            proposal_procedures: sub.proposal_procedures.clone(),
            treasury_value: sub.treasury_value,
            donation: sub.donation,
            account_balance_intervals: sub.account_balance_intervals.clone(),
            direct_deposits: sub.direct_deposits.clone(),
            guards: sub.guards.clone(),
            ..Default::default()
        },
        witness_set: sub.witness_set.clone(),
        is_valid,
        auxiliary_data: sub.auxiliary_data.clone(),
        raw_cbor: None,
        raw_body_cbor: sub.raw_body_cbor.clone(),
        raw_witness_cbor: sub.raw_witness_cbor.clone(),
    }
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
            | E::MultiAssetNotConserved { .. }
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

/// SUBLEDGERS: judges the sub-transactions of `tx` one after another, and the inputs that the top
/// level spends after them. Returns the state they leave, and what fails in any of them.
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
    let mut spent: HashSet<&TransactionInput> = HashSet::new();
    let provided = Provided::by(tx, utxo);
    for sub in &tx.body.sub_transactions {
        let level = as_transaction(sub, tx.is_valid);
        let needed = script_hashes_needed(&level, utxo);
        let mut errors = Vec::new();

        // `Rules/SubUtxo.hs:236-240`; that they are in the original UTxO is asked of every level.
        bad_inputs("SubBadInputsUTxO", &sub.inputs, &spent, &mut errors);
        if tx.is_valid {
            spent.extend(&sub.inputs);
        }

        for hash in &needed {
            match provided.plutus.get(hash) {
                None => {}
                Some(language @ 1..=3) => errors.push(ValidationError::Phase2ContextError(
                    ContextError::UnsupportedScriptInSubTx {
                        language: *language,
                        tx_id: sub.tx_id.to_hex(),
                    },
                )),
                // One with a redeemer is refused before, as a script dugite cannot run
                // (`super::runs_a_v4_script`).
                Some(_) => errors.push(ValidationError::MissingRedeemer {
                    tag: "PlutusV4".into(),
                    index: 0,
                    script_hash: hash.to_hex(),
                }),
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
    // `Rules/Utxo.hs:374-376`: the top level's inputs are in the UTxO the sub-transactions leave.
    bad_inputs("BadInputsUTxO", &tx.body.inputs, &spent, &mut failures);
    (state, failures)
}

fn bad_inputs(
    rule: &'static str,
    inputs: &[TransactionInput],
    spent: &HashSet<&TransactionInput>,
    errors: &mut Vec<ValidationError>,
) {
    let gone: Vec<String> = inputs
        .iter()
        .filter(|input| spent.contains(input))
        .map(ToString::to_string)
        .collect();
    if !gone.is_empty() {
        errors.push(ValidationError::DijkstraBatchBadInputs {
            rule,
            inputs: gone,
            against: "the UTxO after the sub-transactions before it",
        });
    }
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
    let tokens_agree = alone.assets.values().all(|left| *left == 0);
    if alone.consumed != alone.produced || !tokens_agree {
        errors.push(ValidationError::ValueNotConservedInLegacyMode {
            consumed: alone.consumed,
            produced: alone.produced,
            tokens_agree,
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
