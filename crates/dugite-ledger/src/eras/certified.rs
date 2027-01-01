//! The transactions of an endorser block that a quorum has certified.
//!
//! cardano-node applies them without validation: `applyEndorserBlockNoValidation` runs rule LEDGERS
//! with `ValidateNone` (cardano-ledger 12.0.1, `Dijkstra/Block.hs` L149-170). Small-steps then takes
//! every predicate for true and skips the labelled ones, the scripts among them, and the rest of
//! each rule runs (`Control/State/Transition/Extended.hs` L697-747). So no transaction is refused
//! here, whatever is wrong with it, and each has the effect that the rules have without their
//! predicates: a withdrawal from an account that does not exist does nothing, and one of more than
//! the balance leaves a `Word64` that has wrapped.
//!
//! This is not [`BlockValidationMode::ApplyOnly`](crate::state::BlockValidationMode::ApplyOnly),
//! whose transactions were all found valid once. One of those that does not fit the state is an
//! error in the state, and is refused. An endorser block was found valid by a quorum, and that
//! quorum may have been wrong.
//!
//! On valid transactions the two give the same state.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use dugite_primitives::hash::Hash32;
use dugite_primitives::leios::EndorserBlock;
use dugite_primitives::time::EpochNo;
use dugite_primitives::transaction::{
    Certificate, GovActionId, Transaction, TransactionInput, TransactionOutput, Voter,
};
use dugite_primitives::value::Lovelace;

use super::conway;
use crate::state::governance::{delegate_vote, forest_add_proposal, gov_action_purpose_tag};
use crate::state::substates::{CertSubState, EpochSubState, GovSubState};
use crate::state::{stake_routing, GovernanceState, LedgerState, ProposalState, StakeRouting};
use crate::utxo::UtxoSet;
use crate::utxo_diff::UtxoDiff;

/// Rule LEDGERS without validation. What it changes in the UTxO set is returned.
pub(super) fn apply(ledger: &mut LedgerState, endorser_block: &EndorserBlock) -> UtxoDiff {
    let epoch = ledger.epoch;
    let (certs, gov, epochs) = (&mut ledger.certs, &mut ledger.gov, &mut ledger.epochs);
    let own = endorser_block.transactions.iter().map(|tx| tx.hash);
    let mut outputs = Outputs::new(&ledger.utxo.utxo_set, own.collect());
    let owed = owed_deposits(certs, gov);
    let mut deposits = 0i128;
    for tx in &endorser_block.transactions {
        if !tx.is_valid {
            // SUBLEDGER and LEDGER do nothing but UTXOS for a transaction whose scripts fail
            // (`Dijkstra/Rules/Ledger.hs` L411-492).
            ledger.utxo.epoch_fees.0 += outputs.spend_collateral(tx);
            continue;
        }
        deposits += change_of_deposits(tx, certs, epochs);
        // SUBLEDGERS first. A sub-transaction pays no fee.
        for sub in &tx.body.sub_transactions {
            let level = crate::validation::dijkstra::as_transaction(sub, true);
            apply_level(&level, epoch, certs, gov, epochs);
            outputs.spend(&level);
            add_donation(&mut ledger.utxo.pending_donations, &level);
        }
        apply_level(tx, epoch, certs, gov, epochs);
        outputs.spend(tx);
        add_donation(&mut ledger.utxo.pending_donations, tx);
        ledger.utxo.epoch_fees += tx.body.fee;
    }
    certs.unusual.deposits += deposits - (owed_deposits(certs, gov) - owed);
    let Changes { diff, stake } = outputs.changes();
    for (input, output) in &diff.inserts {
        ledger.utxo.utxo_set.insert(input.clone(), output.clone());
    }
    for (input, _) in &diff.deletes {
        ledger.utxo.utxo_set.remove(input);
    }
    for (credential, coin) in stake.of_ledger {
        match coin {
            Coin::Made(coin) => certs.stake_distribution.add_stake(credential, coin),
            Coin::Spent(coin) => certs.spend_stake(&credential, coin),
        }
    }
    for (credential, more) in stake.more_than_outputs {
        certs.unusual.add_stake_beside_outputs(credential, more);
    }
    diff
}

/// `totalObligation`: the deposits of what there is.
fn owed_deposits(certs: &CertSubState, gov: &GovSubState) -> i128 {
    let dreps = gov.governance.dreps.values().map(|drep| drep.deposit.0);
    let proposals = gov.governance.proposals.values();
    let proposals = proposals.map(|proposal| proposal.procedure.deposit.0);
    let pools = certs.pool_deposits.values().copied();
    let sum = pools.chain(dreps).chain(proposals).map(i128::from);
    sum.sum::<i128>() + i128::from(certs.total_stake_key_deposits)
}

/// `updateUTxOStateDeposits` (`Shelley/Rules/Utxo.hs` L635-652): what `tx` adds to the deposits
/// follows from `tx`, with `certs` from before it, and not from what it does to the state
/// (`Dijkstra/State/CertState.hs` L43-83).
fn change_of_deposits(tx: &Transaction, certs: &CertSubState, epochs: &EpochSubState) -> i128 {
    let params = &epochs.protocol_params;
    let subs = &tx.body.sub_transactions;
    let of_subs = subs.iter().flat_map(|sub| &sub.certificates);
    let mut new_pools = HashSet::new();
    let mut change = 0i128;
    for cert in of_subs.chain(&tx.body.certificates) {
        change += match cert {
            Certificate::StakeRegistration(_)
            | Certificate::ConwayStakeRegistration { .. }
            | Certificate::RegStakeDeleg { .. }
            | Certificate::VoteRegDeleg { .. }
            | Certificate::RegStakeVoteDeleg { .. } => params.key_deposit.0.into(),
            Certificate::RegDRep { .. } => params.drep_deposit.0.into(),
            Certificate::PoolRegistration(pool)
                if !certs.pool_params.contains_key(&pool.operator)
                    && new_pools.insert(pool.operator) =>
            {
                params.pool_deposit.0.into()
            }
            Certificate::ConwayStakeDeregistration { refund, .. }
            | Certificate::UnregDRep { refund, .. } => -i128::from(refund.0),
            _ => 0,
        };
    }
    let of_subs = subs.iter().map(|sub| sub.proposal_procedures.len());
    let proposals = of_subs.sum::<usize>() + tx.body.proposal_procedures.len();
    change + proposals as i128 * i128::from(params.gov_action_deposit.0)
}

/// Every output that `tx` may make.
pub(super) fn inputs_made_by(tx: &Transaction) -> impl Iterator<Item = TransactionInput> + '_ {
    let subs = tx.body.sub_transactions.iter();
    let subs = subs.map(|sub| (sub.tx_id, sub.outputs.len()));
    // One more for the collateral return.
    std::iter::once((tx.hash, tx.body.outputs.len() + 1))
        .chain(subs)
        .flat_map(|(transaction_id, outputs)| {
            (0..=u16::MAX)
                .take(outputs)
                .map(move |index| TransactionInput {
                    transaction_id,
                    index: index.into(),
                })
        })
}

fn add_donation(donations: &mut dugite_primitives::value::Pot, level: &Transaction) {
    if let Some(donation) = level.body.donation {
        *donations += donation;
    }
}

/// SUBENTITIES and SUBGOV, or ENTITIES and GOV (`Dijkstra/Rules/Entities.hs` L305-322).
fn apply_level(
    level: &Transaction,
    epoch: EpochNo,
    certs: &mut CertSubState,
    gov: &mut GovSubState,
    epochs: &EpochSubState,
) {
    conway::update_dormant_drep_expiry_for_tx(level, epoch, gov);
    conway::update_drep_expiries_for_tx(level, epoch, gov, epochs);
    // `applyWithdrawals` and `applyDirectDeposits` (`State/Account.hs` L272-319): `Map.adjust` by
    // credential, whatever the network of the address, with the arithmetic of `Word64`.
    for (address, amount) in &level.body.withdrawals {
        let key = super::common::reward_account_to_hash(address);
        if let Some(balance) = certs.reward_accounts.get_mut(&key) {
            balance.0 = balance.0.wrapping_sub(amount.0);
        }
    }
    for cert in &level.body.certificates {
        apply_certificate(cert, epoch, certs, gov, epochs);
    }
    for (address, amount) in &level.body.direct_deposits {
        let key = super::common::reward_account_to_hash(address);
        if let Some(balance) = certs.reward_accounts.get_mut(&key) {
            balance.0 = balance.0.wrapping_add(amount.0);
        }
    }
    apply_governance(level, epoch, certs, gov, epochs);
}

fn apply_certificate(
    cert: &Certificate,
    epoch: EpochNo,
    certs: &mut CertSubState,
    gov: &mut GovSubState,
    epochs: &EpochSubState,
) {
    // `registerConwayAccount`: a new account also where there is one. The sets in which its pool
    // and its DRep list the old one stay as they are (`Conway/Rules/Deleg.hs` L205-236).
    let register = |certs: &mut CertSubState, gov: &mut GovSubState, key: Hash32| {
        let deposit = epochs.protocol_params.key_deposit.0;
        certs.reward_accounts.insert(key, Lovelace(0));
        let before = certs.stake_key_deposits.insert(key, deposit).unwrap_or(0);
        let total = &mut certs.total_stake_key_deposits;
        *total = total.saturating_sub(before).saturating_add(deposit);
        certs.forget_pool_delegation(&key);
        if gov.governance.vote_delegations.contains_key(&key) {
            governance_mut(gov).vote_delegations.remove(&key);
        }
    };
    match cert {
        Certificate::StakeRegistration(credential)
        | Certificate::ConwayStakeRegistration { credential, .. } => {
            register(certs, gov, credential.to_typed_hash32());
            note_script_account(certs, credential);
        }
        Certificate::StakeDelegation {
            credential,
            pool_hash,
        } => {
            let key = credential.to_typed_hash32();
            if certs.reward_accounts.contains_key(&key) {
                certs.delegate_to_pool_unjudged(key, *pool_hash);
            }
        }
        Certificate::VoteDelegation { credential, drep } => {
            let key = credential.to_typed_hash32();
            if certs.reward_accounts.contains_key(&key) {
                delegate_vote(false, key, drep, governance_mut(gov));
            }
        }
        Certificate::StakeVoteDelegation {
            credential,
            pool_hash,
            drep,
        } => {
            let key = credential.to_typed_hash32();
            if certs.reward_accounts.contains_key(&key) {
                certs.delegate_to_pool_unjudged(key, *pool_hash);
                delegate_vote(false, key, drep, governance_mut(gov));
            }
        }
        Certificate::RegStakeDeleg {
            credential,
            pool_hash,
            ..
        } => {
            let key = credential.to_typed_hash32();
            register(certs, gov, key);
            note_script_account(certs, credential);
            certs.delegate_to_pool_unjudged(key, *pool_hash);
        }
        Certificate::VoteRegDeleg {
            credential, drep, ..
        } => {
            let key = credential.to_typed_hash32();
            register(certs, gov, key);
            note_script_account(certs, credential);
            delegate_vote(false, key, drep, governance_mut(gov));
        }
        Certificate::RegStakeVoteDeleg {
            credential,
            pool_hash,
            drep,
            ..
        } => {
            let key = credential.to_typed_hash32();
            register(certs, gov, key);
            note_script_account(certs, credential);
            certs.delegate_to_pool_unjudged(key, *pool_hash);
            delegate_vote(false, key, drep, governance_mut(gov));
        }
        Certificate::PoolRegistration(pool) => {
            super::dijkstra_pool::apply_registration(pool, epoch, certs, epochs);
        }
        Certificate::CommitteeHotAuth {
            cold_credential, ..
        } => {
            // One authorization of a member replaces the other, a resignation too
            // (`Conway/Rules/GovCert.hs` L318-330).
            let cold = cold_credential.to_typed_hash32();
            if gov.governance.committee_resigned.contains_key(&cold) {
                governance_mut(gov).committee_resigned.remove(&cold);
            }
            conway::apply_conway_cert(cert, epoch, certs, gov, epochs);
        }
        // `drepDeposit` is what the parameters say (`Conway/Rules/GovCert.hs` L221-230).
        Certificate::RegDRep {
            credential, anchor, ..
        } => {
            let cert = Certificate::RegDRep {
                credential: credential.clone(),
                deposit: epochs.protocol_params.drep_deposit,
                anchor: anchor.clone(),
            };
            conway::apply_conway_cert(&cert, epoch, certs, gov, epochs);
        }
        // These do the same with and without an entry for what they name. They come from both of
        // Conway's functions, each of which leaves to the other what is not its own.
        Certificate::StakeDeregistration(_)
        | Certificate::ConwayStakeDeregistration { .. }
        | Certificate::PoolRetirement { .. }
        | Certificate::UnregDRep { .. }
        | Certificate::UpdateDRep { .. }
        | Certificate::CommitteeColdResign { .. } => {
            super::common::apply_shelley_cert(cert, 0, 0, 0, certs, epochs, gov);
            conway::apply_conway_cert(cert, epoch, certs, gov, epochs);
        }
        // No such certificate decodes in Dijkstra.
        Certificate::GenesisKeyDelegation { .. } | Certificate::MoveInstantaneousRewards { .. } => {
        }
    }
}

fn governance_mut(gov: &mut GovSubState) -> &mut GovernanceState {
    Arc::make_mut(&mut gov.governance)
}

fn note_script_account(
    certs: &mut CertSubState,
    credential: &dugite_primitives::credentials::Credential,
) {
    if matches!(
        credential,
        dugite_primitives::credentials::Credential::Script(_)
    ) {
        certs
            .script_stake_credentials
            .insert(credential.to_typed_hash32());
    }
}

/// GOV (`Conway/Rules/Gov.hs` L460-628): the proposals, then the votes, then the votes of the DReps
/// that the level has deregistered go.
fn apply_governance(
    level: &Transaction,
    epoch: EpochNo,
    certs: &CertSubState,
    gov: &mut GovSubState,
    epochs: &EpochSubState,
) {
    let body = &level.body;
    if !body.proposal_procedures.is_empty() {
        let governance = governance_mut(gov);
        let lifetime = epochs.protocol_params.gov_action_lifetime;
        for (index, procedure) in (0u32..).zip(&body.proposal_procedures) {
            let id = GovActionId {
                transaction_id: level.hash,
                action_index: index,
            };
            let proposal = ProposalState {
                procedure: procedure.clone(),
                proposed_epoch: epoch,
                expires_epoch: EpochNo(epoch.0.saturating_add(lifetime)),
                yes_votes: 0,
                no_votes: 0,
                abstain_votes: 0,
                submission_index: governance.proposal_count,
            };
            add_proposal(governance, id, proposal);
        }
    }
    if !body.voting_procedures.is_empty() {
        // Votes of voters that are not known and votes on actions that are not there are left out
        // (L541-583). Whether a voter may vote on the action, or the action has expired, was only
        // the matter of a predicate.
        let governance = governance_mut(gov);
        let hot_keys: HashSet<Hash32> = governance.committee_hot_keys.values().copied().collect();
        for (voter, votes) in &body.voting_procedures {
            let is_known = match voter {
                Voter::ConstitutionalCommittee(hot) => hot_keys.contains(&hot.to_typed_hash32()),
                Voter::DRep(drep) => governance.dreps.contains_key(&drep.to_typed_hash32()),
                Voter::StakePool(pool) => certs
                    .pool_params
                    .keys()
                    .any(|id| id.to_hash32_padded() == *pool),
            };
            if !is_known {
                continue;
            }
            for (action, vote) in votes {
                if governance.proposals.contains_key(action) {
                    governance
                        .votes_by_action
                        .entry(action.clone())
                        .or_default()
                        .insert(voter.clone(), vote.clone());
                }
            }
        }
    }
    conway::remove_votes_of_deregistered_dreps(level, gov);
}

/// `proposalsAddAction` (`Conway/Governance/Proposals.hs` L297-334), whose `Nothing` leaves the
/// proposals as they are. Nothing else keeps a proposal out.
fn add_proposal(governance: &mut GovernanceState, id: GovActionId, mut proposal: ProposalState) {
    let action = &proposal.procedure.gov_action;
    let previous = conway::gov_action_raw_prev_id(action);
    if let Some(purpose) = gov_action_purpose_tag(action) {
        let is_root = governance.proposal_roots.get(purpose).root == previous;
        let is_proposed = previous.as_ref().is_some_and(|previous| {
            governance.proposals.get(previous).is_some_and(|parent| {
                gov_action_purpose_tag(&parent.procedure.gov_action) == Some(purpose)
            })
        });
        if !is_root && !is_proposed {
            return;
        }
        // The node is a new one, without children, also where the action was there already.
        governance.proposal_graph.get_mut(purpose).nodes.remove(&id);
        forest_add_proposal(
            &id,
            previous.as_ref(),
            purpose,
            &mut governance.proposal_roots,
            &mut governance.proposal_graph,
        );
    }
    // `OMap.||>` puts the new value where the old one is, and the votes are in the value.
    match governance.proposals.get(&id) {
        Some(before) => proposal.submission_index = before.submission_index,
        None => governance.proposal_count += 1,
    }
    governance.votes_by_action.remove(&id);
    governance.proposals.insert(id, proposal);
}

/// The UTxO and the instant stake while the transactions are applied.
///
/// ouroboros-consensus loads the outputs that they name, but for those of the endorser block's own
/// transactions (`endorserBlockKeys`, 12.0.1 `Shelley/Leios.hs` L155-201), and afterwards writes the
/// difference between what it has loaded and what there is. So where a block had one of the
/// transactions already, its outputs cannot be spent before the transaction makes them anew, and
/// they stay in the set if they are spent after that.
struct Outputs<'a> {
    before: &'a UtxoSet,
    own: HashSet<Hash32>,
    changed: HashMap<TransactionInput, Option<TransactionOutput>>,
    /// What changes the instant stake, in the order of the rules.
    stake: Vec<(Hash32, Coin)>,
}

/// The coin of an output that a transaction makes or spends.
#[derive(Clone, Copy)]
enum Coin {
    Made(u64),
    Spent(u64),
}

struct Changes {
    diff: UtxoDiff,
    stake: StakeChanges,
}

struct StakeChanges {
    of_ledger: Vec<(Hash32, Coin)>,
    /// How much more a credential has gained by them than in the outputs of the UTxO set, as a
    /// `Word64`.
    more_than_outputs: HashMap<Hash32, u64>,
}

/// The stake of an output, if it counts for a credential. Pointers do not count since Conway.
fn stake_of(output: &TransactionOutput) -> Option<(Hash32, u64)> {
    match stake_routing(&output.address, true) {
        StakeRouting::Credential(credential) => Some((credential, output.value.coin.0)),
        StakeRouting::Pointer(_) | StakeRouting::None => None,
    }
}

impl<'a> Outputs<'a> {
    fn new(before: &'a UtxoSet, own: HashSet<Hash32>) -> Self {
        Outputs {
            before,
            own,
            changed: HashMap::new(),
            stake: Vec::new(),
        }
    }

    /// What was loaded.
    fn loaded(&self, input: &TransactionInput) -> Option<TransactionOutput> {
        if self.own.contains(&input.transaction_id) {
            return None;
        }
        self.before.lookup(input)
    }

    fn take(&mut self, input: &TransactionInput) -> Option<TransactionOutput> {
        let output = match self.changed.get(input) {
            Some(output) => output.clone(),
            None => self.loaded(input),
        }?;
        self.changed.insert(input.clone(), None);
        Some(output)
    }

    /// Those of `inputs` that are there (`extractKeys`), in the order of their names.
    fn take_all(&mut self, inputs: &[TransactionInput]) -> Vec<TransactionOutput> {
        let inputs: BTreeSet<_> = inputs.iter().collect();
        inputs.into_iter().filter_map(|i| self.take(i)).collect()
    }

    /// `deleteInstantStake`, which comes after `addInstantStake` for the new outputs.
    fn subtract_stake(&mut self, spent: &[TransactionOutput]) {
        let stakes = spent.iter().filter_map(stake_of);
        let stakes = stakes.map(|(credential, coin)| (credential, Coin::Spent(coin)));
        self.stake.extend(stakes);
    }

    /// `Map.union` with the new outputs on the right: one that is there stays. The stake counts
    /// it again.
    fn put(&mut self, tx: Hash32, index: u16, output: &TransactionOutput) {
        if let Some((credential, coin)) = stake_of(output) {
            self.stake.push((credential, Coin::Made(coin)));
        }
        let input = TransactionInput {
            transaction_id: tx,
            index: index.into(),
        };
        let is_there = match self.changed.get(&input) {
            Some(output) => output.is_some(),
            None => self.loaded(&input).is_some(),
        };
        if !is_there {
            self.changed.insert(input, Some(output.clone()));
        }
    }

    /// `updateUTxOAndInstantStake` (`Shelley/Rules/Utxo.hs` L618-633): inputs that are not there
    /// are passed over. An output that no `TxIx` can name is not made (`State/UTxO.hs` L146-158).
    fn spend(&mut self, level: &Transaction) {
        let spent = self.take_all(&level.body.inputs);
        for (index, output) in (0..=u16::MAX).zip(&level.body.outputs) {
            self.put(level.hash, index, output);
        }
        self.subtract_stake(&spent);
    }

    /// UTXOS for a transaction whose scripts fail (`Babbage/Rules/Utxo.hs` L456-505). The fee is
    /// what the collateral that is there has more than its return, which may be less than nothing.
    /// What the transaction says it is (`total_collateral`) was only the matter of a predicate.
    fn spend_collateral(&mut self, tx: &Transaction) -> i128 {
        let spent = self.take_all(&tx.body.collateral);
        let coins = spent.iter().map(|output| i128::from(output.value.coin.0));
        let mut fee = coins.sum();
        if let Some(output) = &tx.body.collateral_return {
            // `mkCollateralTxIn` (`Babbage/Collateral.hs` L60-70)
            let index = u16::try_from(tx.body.outputs.len()).unwrap_or(u16::MAX);
            self.put(tx.hash, index, output);
            fee -= i128::from(output.value.coin.0);
        }
        self.subtract_stake(&spent);
        fee
    }

    fn changes(self) -> Changes {
        let mut diff = UtxoDiff::new();
        let mut more_than_outputs: HashMap<Hash32, u64> = HashMap::new();
        let mut gain = |credential: Hash32, coin: u64| {
            let more = more_than_outputs.entry(credential).or_default();
            *more = more.wrapping_add(coin);
        };
        for (credential, coin) in &self.stake {
            match coin {
                Coin::Made(coin) => gain(*credential, *coin),
                Coin::Spent(coin) => gain(*credential, coin.wrapping_neg()),
            }
        }
        let mut of_outputs = |output: &TransactionOutput, gains: bool| {
            if let Some((credential, coin)) = stake_of(output) {
                gain(credential, if gains { coin.wrapping_neg() } else { coin });
            }
        };
        for (input, after) in &self.changed {
            match (self.loaded(input), after) {
                (None, Some(output)) => {
                    // One that a block had made before is in the set all along.
                    if !self.before.contains(input) {
                        of_outputs(output, true);
                        diff.record_insert(input.clone(), output.clone());
                    }
                }
                (Some(output), None) => {
                    of_outputs(&output, false);
                    diff.record_delete(input.clone(), output);
                }
                (Some(_), Some(_)) | (None, None) => {}
            }
        }
        let stake = StakeChanges {
            of_ledger: self.stake,
            more_than_outputs,
        };
        Changes { diff, stake }
    }
}
