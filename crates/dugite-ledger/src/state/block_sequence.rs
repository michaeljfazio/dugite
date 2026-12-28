//! The non-UTxO ledger state a block's transactions leave behind, one after another.
//!
//! Haskell's mempool snapshot threads the WHOLE ledger state through `reapplyTxs`
//! (ouroboros-consensus `Mempool/Impl/Common.hs`, `computeSnapshot`), and LEDGERS folds LEDGER
//! over a block's txs the same way (`Shelley/Rules/Ledgers.hs`), so each tx is judged against
//! the accounts, deposits, DReps, pools, committee and proposals the earlier ones left. The
//! forger judged every candidate against the tip's instead: two pooled txs that each withdraw
//! the full balance of one account both passed, and the forged block was refused (#1702).
//!
//! [`BlockSequence`] applies each accepted tx with the production era rules to a copy of the
//! sub-states that carry that state, and builds each [`ValidationContext`] from it as block
//! application does ([`TxContexts`]). The UTxO is the caller's: only the outputs a tx reads are
//! handed to the rules.
//!
//! The forger does this in its slot, for as many txs as fit a block, and the txs are anyone's.
//! So a tx costs what IT touches, never a copy of a registry: the copy is made once, and a
//! refused tx is undone from persistent maps and the few pool entries it named. A DRep that
//! leaves clears the delegation of each of its delegators (hundreds of thousands, for the
//! largest); those are set aside as one shared set and cleared one at a time, when a later tx
//! names the account.

use super::tx_context::TxContexts;
use super::{
    CertSubState, DiffSeq, EpochSubState, FuturePParams, GovSubState, GovernanceState, LedgerState,
    PoolRegistration, UtxoSubState,
};
use crate::eras::{EraRules, EraRulesImpl, RuleContext};
use crate::state::{BlockValidationMode, LedgerError};
use crate::utxo::{UtxoLookup, UtxoSet};
use crate::validation::ValidationContext;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::EpochNo;
use dugite_primitives::transaction::{Certificate, Transaction};
use dugite_primitives::value::Lovelace;
use std::sync::Arc;

/// The state after the txs accepted so far, and the context to judge the next one in.
pub struct BlockSequence<'a> {
    base: Base<'a>,
    state: SequenceState,
}

/// What a [`SequenceState`] is threaded over: always the same, from its first tx to its last.
#[derive(Clone, Copy)]
pub struct Base<'a> {
    pub ledger: &'a LedgerState,
    pub params: &'a ProtocolParameters,
    pub slot: u64,
    /// The era whose rules apply a tx.
    pub era: Era,
}

/// A [`BlockSequence`] without what it is threaded over, for a caller that keeps it while others
/// use the ledger (the mempool). It shares persistent maps with the ledger, so while it lives a
/// change of the ledger copies what it changes.
pub struct SequenceState {
    contexts: TxContexts,
    /// `None` until an accepted tx touches something other than the UTxO.
    state: Option<Threaded>,
    /// Delegators of DReps that left, whose DRep delegation is still in `state` and must read
    /// as cleared: [`Self::settle`] an account before anything reads it.
    unsettled: Vec<imbl::HashSet<Hash32>>,
    accepted: u64,
}

struct Threaded {
    certs: CertSubState,
    gov: GovSubState,
    epochs: EpochSubState,
}

impl Threaded {
    /// What the per-tx rules read and write, without what no per-tx rule or predicate reads:
    /// the ledger's instant stake, pointers, script-credential markers and pool deposits (plain
    /// hash maps, some with an entry per account of the chain) and its epoch-boundary data.
    fn of(ledger: &LedgerState, params: &ProtocolParameters) -> Self {
        let empty = LedgerState::new(params.clone());
        let certs = CertSubState {
            delegations: ledger.certs.delegations.clone(),
            pool_params: Arc::clone(&ledger.certs.pool_params),
            future_pool_params: ledger.certs.future_pool_params.clone(),
            pending_retirements: ledger.certs.pending_retirements.clone(),
            vrf_key_hashes: ledger.certs.vrf_key_hashes.clone(),
            bls_key_hashes: ledger.certs.bls_key_hashes.clone(),
            reward_accounts: ledger.certs.reward_accounts.clone(),
            stake_key_deposits: ledger.certs.stake_key_deposits.clone(),
            total_stake_key_deposits: ledger.certs.total_stake_key_deposits,
            ..empty.certs
        };
        let epochs = EpochSubState {
            treasury: ledger.epochs.treasury,
            reserves: ledger.epochs.reserves,
            ptr_stake_excluded: ledger.epochs.ptr_stake_excluded,
            ..empty.epochs
        };
        let governance = GovernanceState {
            drep_pulsing_state: None,
            future_pparams: FuturePParams::NoPParamsUpdate,
            last_ratified: Vec::new(),
            last_expired: Vec::new(),
            ..(*ledger.gov.governance).clone()
        };
        Threaded {
            certs,
            gov: GovSubState {
                governance: Arc::new(governance),
            },
            epochs,
        }
    }

    /// What [`Self::restore`] needs to undo one tx that names `pools`: the persistent maps
    /// (each an O(1) clone) and those pools' entries in the plain ones. The fields
    /// [`Self::of`] left empty are not undone: nothing reads them.
    fn save(&self, pools: &[Hash28]) -> Undo {
        let c = &self.certs;
        Undo {
            governance: Arc::clone(&self.gov.governance),
            delegations: c.delegations.clone(),
            vrf_key_hashes: c.vrf_key_hashes.clone(),
            bls_key_hashes: c.bls_key_hashes.clone(),
            future_pool_params: c.future_pool_params.clone(),
            reward_accounts: c.reward_accounts.clone(),
            stake_key_deposits: c.stake_key_deposits.clone(),
            total_stake_key_deposits: c.total_stake_key_deposits,
            pools: pools
                .iter()
                .map(|id| PoolEntries {
                    id: *id,
                    current: c.pool_params.get(id).cloned(),
                    retiring: c.pending_retirements.get(id).copied(),
                })
                .collect(),
        }
    }

    fn restore(&mut self, undo: Undo) {
        let c = &mut self.certs;
        self.gov.governance = undo.governance;
        c.delegations = undo.delegations;
        c.vrf_key_hashes = undo.vrf_key_hashes;
        c.bls_key_hashes = undo.bls_key_hashes;
        c.future_pool_params = undo.future_pool_params;
        c.reward_accounts = undo.reward_accounts;
        c.stake_key_deposits = undo.stake_key_deposits;
        c.total_stake_key_deposits = undo.total_stake_key_deposits;
        for pool in undo.pools {
            // Without the check a pool that never was registered would copy the shared map.
            if pool.current.is_some() || c.pool_params.contains_key(&pool.id) {
                put(Arc::make_mut(&mut c.pool_params), pool.id, pool.current);
            }
            put(&mut c.pending_retirements, pool.id, pool.retiring);
        }
    }
}

struct Undo {
    governance: Arc<GovernanceState>,
    delegations: imbl::HashMap<Hash32, Hash28>,
    vrf_key_hashes: imbl::HashMap<Hash32, u64>,
    bls_key_hashes: imbl::HashSet<Hash32>,
    future_pool_params: imbl::HashMap<Hash28, PoolRegistration>,
    reward_accounts: imbl::HashMap<Hash32, Lovelace>,
    stake_key_deposits: imbl::HashMap<Hash32, u64>,
    total_stake_key_deposits: u64,
    pools: Vec<PoolEntries>,
}

struct PoolEntries {
    id: Hash28,
    current: Option<PoolRegistration>,
    retiring: Option<EpochNo>,
}

fn put<V>(map: &mut std::collections::HashMap<Hash28, V>, key: Hash28, value: Option<V>) {
    match value {
        Some(value) => map.insert(key, value),
        None => map.remove(&key),
    };
}

/// What a tx names, at every level of it.
#[derive(Default)]
struct Named {
    /// The accounts whose DRep delegation it may read, set or clear.
    accounts: Vec<Hash32>,
    /// The DReps it unregisters.
    leaving: Vec<Hash32>,
    /// The pools it registers or retires, each once: an entry can be large, and a tx can name
    /// one pool in hundreds of certificates.
    pools: Vec<Hash28>,
}

impl Named {
    fn by(tx: &Transaction) -> Self {
        let mut named = Named::default();
        let subs = &tx.body.sub_transactions;
        let withdrawals = subs.iter().flat_map(|s| s.withdrawals.keys());
        for account in tx.body.withdrawals.keys().chain(withdrawals) {
            let key = crate::eras::common::reward_account_to_hash(account);
            named.accounts.push(key);
        }
        let certs = subs.iter().flat_map(|s| &s.certificates);
        for cert in tx.body.certificates.iter().chain(certs) {
            match cert {
                Certificate::StakeRegistration(credential)
                | Certificate::StakeDeregistration(credential)
                | Certificate::ConwayStakeRegistration { credential, .. }
                | Certificate::ConwayStakeDeregistration { credential, .. }
                | Certificate::StakeDelegation { credential, .. }
                | Certificate::VoteDelegation { credential, .. }
                | Certificate::StakeVoteDelegation { credential, .. }
                | Certificate::RegStakeDeleg { credential, .. }
                | Certificate::RegStakeVoteDeleg { credential, .. }
                | Certificate::VoteRegDeleg { credential, .. } => {
                    named.accounts.push(credential.to_typed_hash32());
                }
                Certificate::UnregDRep { credential, .. } => {
                    named.leaving.push(credential.to_typed_hash32());
                }
                Certificate::PoolRegistration(pool) => named.pools.push(pool.operator),
                Certificate::PoolRetirement { pool_hash, .. } => named.pools.push(*pool_hash),
                Certificate::RegDRep { .. }
                | Certificate::UpdateDRep { .. }
                | Certificate::CommitteeHotAuth { .. }
                | Certificate::CommitteeColdResign { .. }
                | Certificate::GenesisKeyDelegation { .. }
                | Certificate::MoveInstantaneousRewards { .. } => {}
            }
        }
        named.pools.sort_unstable();
        named.pools.dedup();
        named
    }
}

impl<'a> BlockSequence<'a> {
    /// Before the first tx, whose context is the tip's own
    /// [`LedgerState::mempool_validation_context`]. `params`
    /// are the parameters of the ledger ticked to `slot`.
    pub fn new(ledger: &'a LedgerState, params: &'a ProtocolParameters, slot: u64) -> Self {
        BlockSequence {
            base: Base {
                ledger,
                params,
                slot,
                era: ledger.era_at_slot_after_tick(slot),
            },
            state: SequenceState::new(ledger),
        }
    }

    /// See [`SequenceState::context`].
    pub fn context(&mut self, tx: &Transaction) -> ValidationContext {
        self.state.context(self.base.ledger, tx)
    }

    /// See [`SequenceState::accept`].
    pub fn accept(&mut self, tx: &Transaction, utxo: &impl UtxoLookup) -> Result<(), LedgerError> {
        self.state.accept(self.base, tx, utxo)
    }
}

impl SequenceState {
    /// Before the first tx.
    pub fn new(ledger: &LedgerState) -> Self {
        SequenceState {
            contexts: TxContexts::new(ledger),
            state: None,
            unsettled: Vec::new(),
            accepted: 0,
        }
    }

    /// The sub-states after the txs so far; `None` while they are the ledger's. Tests compare
    /// them. DRep delegations that a later tx would find cleared are still in it.
    #[doc(hidden)]
    pub fn sub_states(&self) -> Option<(&CertSubState, &GovernanceState)> {
        let state = self.state.as_ref()?;
        Some((&state.certs, &state.gov.governance))
    }

    /// The context to judge `tx` in, as the next one. For `tx` only: the DRep
    /// delegation of an account it does not name may be one that has been cleared. Drop it
    /// before [`Self::accept`], which would otherwise copy what the two share.
    pub fn context(&mut self, ls: &LedgerState, tx: &Transaction) -> ValidationContext {
        self.settle_accounts(&Named::by(tx));
        let (certs, gov, epochs) = match &self.state {
            Some(state) => (&state.certs, &state.gov, &state.epochs),
            None => (&ls.certs, &ls.gov, &ls.epochs),
        };
        self.contexts.next(certs, &gov.governance, epochs.treasury)
    }

    fn settle_accounts(&mut self, named: &Named) {
        if !self.unsettled.is_empty() {
            for account in &named.accounts {
                self.settle(*account);
            }
        }
    }

    /// Clear `account`'s DRep delegation if the DRep it was a delegator of has left.
    fn settle(&mut self, account: Hash32) {
        let mut cleared = false;
        for delegators in &mut self.unsettled {
            cleared |= delegators.remove(&account).is_some();
        }
        if cleared {
            if let Some(state) = &mut self.state {
                let gov = Arc::make_mut(&mut state.gov.governance);
                gov.vote_delegations.remove(&account);
            }
        }
    }

    /// Record that `tx` is the next one. `utxo` resolves its inputs. On an error (the era rules
    /// refuse it, as block application would) nothing is recorded and the tx must be left out.
    ///
    /// A phase-2-invalid tx changes the UTxO only. The pre-Conway effects that are not in these
    /// sub-states (`GenesisKeyDelegation`, update proposals) are not threaded.
    pub fn accept(
        &mut self,
        base: Base<'_>,
        tx: &Transaction,
        utxo: &impl UtxoLookup,
    ) -> Result<(), LedgerError> {
        if tx.is_valid && touches_more_than_utxo(tx) {
            let named = Named::by(tx);
            self.settle_accounts(&named);
            let mut state = match self.state.take() {
                Some(state) => state,
                None => Threaded::of(base.ledger, base.params),
            };
            let undo = state.save(&named.pools);
            let delegators = set_aside_delegators(&mut state, &named);
            let applied = self.apply(base, tx, utxo, &mut state);
            if let Err(refused) = applied {
                state.restore(undo);
                self.state = Some(state);
                return Err(refused);
            }
            self.unsettled.extend(delegators);
            self.contexts.applied(tx, &state.gov.governance);
            self.state = Some(state);
        }
        self.accepted += 1;
        Ok(())
    }

    fn apply(
        &self,
        base: Base<'_>,
        tx: &Transaction,
        view: &impl UtxoLookup,
        state: &mut Threaded,
    ) -> Result<(), LedgerError> {
        let ls = base.ledger;
        let mut utxo = UtxoSubState {
            utxo_set: UtxoSet::new(),
            diff_seq: DiffSeq::new(),
            epoch_fees: Lovelace(0),
            pending_donations: Lovelace(0),
        };
        let subs = tx.body.sub_transactions.iter();
        let inputs = tx
            .body
            .inputs
            .iter()
            .chain(&tx.body.reference_inputs)
            .chain(subs.flat_map(|s| s.inputs.iter().chain(&s.reference_inputs)));
        for input in inputs {
            if let Some(output) = view.lookup(input) {
                utxo.utxo_set.insert(input.clone(), output);
            }
        }
        let ctx = RuleContext {
            params: base.params,
            current_slot: base.slot,
            // The epoch `mempool_validation_context` judges in.
            current_epoch: ls.epoch,
            era: base.era,
            slot_config: Some(&ls.slot_config),
            node_network: ls.node_network,
            genesis_delegates: &ls.genesis_delegates,
            update_quorum: ls.update_quorum,
            epoch_length: ls.epoch_length,
            shelley_transition_epoch: ls.shelley_transition_epoch,
            byron_epoch_length: ls.byron_epoch_length,
            stability_window: ls.randomness_stabilisation_window,
            stability_window_3kf: ls.stability_window_3kf,
            randomness_stabilisation_window: ls.randomness_stabilisation_window,
            tx_index: self.accepted,
            conway_genesis: ls.conway_genesis_init.as_ref(),
            dijkstra_genesis: ls.dijkstra_genesis.as_deref(),
            max_lovelace_supply: ls.max_lovelace_supply,
            leios_max_key_age: ls.leios_max_key_age(),
        };
        EraRulesImpl::for_era(base.era)
            .apply_valid_tx(
                tx,
                BlockValidationMode::ValidateAll,
                &ctx,
                &mut utxo,
                &mut state.certs,
                &mut state.gov,
                &mut state.epochs,
            )
            .map(|_| ())
    }
}

/// Take the delegators of each DRep the tx unregisters out of `state`, so that the certificate
/// rule does not walk them (`clearDRepDelegations`), and return them. The accounts the tx itself
/// names stay: whether the rule clears those depends on the order of its certificates.
fn set_aside_delegators(state: &mut Threaded, named: &Named) -> Vec<imbl::HashSet<Hash32>> {
    let mut aside = Vec::new();
    for drep in &named.leaving {
        let gov = Arc::make_mut(&mut state.gov.governance);
        let Some(drep) = gov.dreps.get_mut(drep) else {
            continue;
        };
        let mut delegators = std::mem::take(&mut drep.delegs);
        for account in &named.accounts {
            if delegators.remove(account).is_some() {
                drep.delegs.insert(*account);
            }
        }
        if !delegators.is_empty() {
            aside.push(delegators);
        }
    }
    aside
}

/// Whether the era rules read or write more than the UTxO for `tx`. Account balance intervals
/// change nothing, but the rules hold them against the accounts and can refuse the tx.
fn touches_more_than_utxo(tx: &Transaction) -> bool {
    let b = &tx.body;
    !b.certificates.is_empty()
        || !b.withdrawals.is_empty()
        || !b.voting_procedures.is_empty()
        || !b.proposal_procedures.is_empty()
        || !b.direct_deposits.is_empty()
        || !b.sub_transactions.is_empty()
        || !b.account_balance_intervals.is_empty()
        || !b.starting_account_balance_intervals.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{DRepRegistration, ProposalState};
    use crate::validation::Contains;
    use dugite_primitives::credentials::Credential;
    use dugite_primitives::transaction::*;
    use std::collections::BTreeMap;

    fn cred(i: u8) -> Credential {
        Credential::VerificationKey(Hash28::from_bytes([i; 28]))
    }

    fn key(i: u8) -> Hash32 {
        cred(i).to_typed_hash32()
    }

    fn account(i: u8) -> Vec<u8> {
        [vec![0xE0], vec![i; 28]].concat()
    }

    fn proposal(gov_action: GovAction) -> ProposalProcedure {
        ProposalProcedure {
            deposit: Lovelace(1),
            return_addr: account(1),
            gov_action,
            anchor: Anchor {
                url: String::new(),
                data_hash: Hash32::ZERO,
            },
        }
    }

    fn pool(operator: u8, vrf: u8) -> Certificate {
        Certificate::PoolRegistration(PoolParams {
            operator: Hash28::from_bytes([operator; 28]),
            vrf_keyhash: Hash32::from_bytes([vrf; 32]),
            pledge: Lovelace(0),
            cost: Lovelace(0),
            margin: Rational {
                numerator: 0,
                denominator: 1,
            },
            reward_account: account(1),
            pool_owners: vec![],
            relays: vec![],
            pool_metadata: None,
            bls_key: None,
        })
    }

    fn tx(tag: u8, edit: impl FnOnce(&mut TransactionBody)) -> Transaction {
        let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([tag; 32]));
        tx.era = Era::Conway;
        tx.is_valid = true;
        edit(&mut tx.body);
        tx
    }

    /// Accounts 1-9, DReps 1-3 (DRep 1 delegated to by accounts 1-5), pool 0x64 and a one-member
    /// committee (cold key 0x40), at protocol version 11.
    fn ledger() -> (LedgerState, ProtocolParameters) {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 11;
        let mut ls = LedgerState::new(params.clone());
        ls.era = Era::Conway;
        for i in 1..10 {
            ls.certs.reward_accounts.insert(key(i), Lovelace(5));
            ls.certs.stake_key_deposits.insert(key(i), 2);
        }
        // Pool 0x64: delegated to, re-registered and due to retire, all before the block.
        let id = Hash28::from_bytes([0x64; 28]);
        let registration = |vrf| PoolRegistration {
            pool_id: id,
            vrf_keyhash: Hash32::from_bytes([vrf; 32]),
            pledge: Lovelace(0),
            cost: Lovelace(0),
            margin_numerator: 0,
            margin_denominator: 1,
            reward_account: account(1),
            owners: vec![],
            relays: vec![],
            metadata_url: None,
            metadata_hash: None,
            bls_key: None,
        };
        Arc::make_mut(&mut ls.certs.pool_params).insert(id, registration(8));
        ls.certs.future_pool_params.insert(id, registration(9));
        ls.certs.pending_retirements.insert(id, EpochNo(7));
        ls.certs.delegations.insert(key(8), id);
        let gov = Arc::make_mut(&mut ls.gov.governance);
        gov.committee_expiration.insert(key(0x40), EpochNo(500));
        for i in 1..4 {
            let registration = DRepRegistration {
                credential: cred(i),
                deposit: Lovelace(1),
                anchor: None,
                registered_epoch: EpochNo(0),
                drep_expiry: EpochNo(20),
                active: true,
                delegs: Default::default(),
            };
            gov.dreps.insert(key(i), registration);
        }
        for i in 1..6 {
            gov.vote_delegations.insert(key(i), DRep::KeyHash(key(1)));
            gov.dreps.get_mut(&key(1)).unwrap().delegs.insert(key(i));
        }
        let state = ProposalState {
            procedure: proposal(GovAction::InfoAction),
            proposed_epoch: EpochNo(0),
            expires_epoch: EpochNo(20),
            yes_votes: 0,
            no_votes: 0,
            abstain_votes: 0,
            submission_index: 0,
        };
        gov.proposals.insert(live(), state);
        (ls, params)
    }

    fn live() -> GovActionId {
        GovActionId {
            transaction_id: Hash32::from_bytes([0x99; 32]),
            action_index: 0,
        }
    }

    /// `ls` after block application has applied one block of `txs`. Built from the ledger and
    /// not from [`Threaded::of`], so a map that `of` forgets differs here.
    fn block_applied(ls: &LedgerState, txs: &[Transaction]) -> LedgerState {
        let mut applied = ls.clone();
        let block = crate::state::tests::make_test_block(10, 0, Hash32::ZERO, txs.to_vec());
        applied
            .apply_block(&block, BlockValidationMode::ApplyOnly)
            .expect("the block applies");
        applied
    }

    /// The state is the one block application left in `eager`. (That a context is the one
    /// rebuilt from its state is `tx_context`'s test.)
    fn assert_state_is(seq: &mut BlockSequence<'_>, eager: &LedgerState, after: &str) {
        // The state is exact for the accounts of the tx it is asked for: ask for every account.
        let everyone = tx(0xFF, |b| {
            b.withdrawals = (1..=0x40).map(|i| (account(i), Lovelace(0))).collect();
        });
        let ctx = seq.context(&everyone);
        for i in 1..=0x40 {
            let delegates = ctx.vote_delegations.as_ref().unwrap().contains(&key(i));
            let want = eager.gov.governance.vote_delegations.contains_key(&key(i));
            assert_eq!(
                delegates, want,
                "DRep delegation of account {i} after {after}"
            );
        }
        if let Some(state) = &seq.state.state {
            assert_eq!(
                fingerprint(&state.certs, &state.gov),
                fingerprint(&eager.certs, &eager.gov),
                "after {after}"
            );
        }
    }

    type Edit = Box<dyn FnOnce(&mut TransactionBody)>;

    fn certs(certificates: Vec<Certificate>) -> Edit {
        Box::new(move |b| b.certificates = certificates)
    }

    #[test]
    fn the_state_is_the_one_the_rules_leave_after_every_kind_of_tx() {
        let (ls, params) = ledger();
        let mut seq = BlockSequence::new(&ls, &params, 10);
        let mut applied = Vec::new();
        let mut eager = ls.clone();
        let (deposit, pool_hash) = (Lovelace(2), Hash28::from_bytes([0x60; 28]));
        let refund = deposit;
        let to = |i: u8| DRep::KeyHash(key(i));
        let vote = VotingProcedure {
            vote: Vote::Yes,
            anchor: None,
        };
        let new_member = BTreeMap::from([(cred(0x41), 400)]);
        let steps: Vec<(&str, Edit)> = vec![
            (
                "a withdrawal",
                Box::new(|b| {
                    b.withdrawals.insert(account(1), Lovelace(5));
                }),
            ),
            (
                "every kind of registration",
                certs(vec![
                    Certificate::ConwayStakeRegistration {
                        credential: cred(20),
                        deposit,
                    },
                    Certificate::RegStakeDeleg {
                        credential: cred(21),
                        pool_hash,
                        deposit,
                    },
                    Certificate::RegStakeVoteDeleg {
                        credential: cred(22),
                        pool_hash,
                        drep: to(2),
                        deposit,
                    },
                    Certificate::VoteRegDeleg {
                        credential: cred(23),
                        drep: DRep::Abstain,
                        deposit,
                    },
                    Certificate::StakeRegistration(cred(24)),
                ]),
            ),
            (
                "delegations",
                certs(vec![
                    Certificate::VoteDelegation {
                        credential: cred(6),
                        drep: to(1),
                    },
                    Certificate::StakeVoteDelegation {
                        credential: cred(2),
                        pool_hash,
                        drep: to(2),
                    },
                ]),
            ),
            (
                "an account that delegates and leaves",
                certs(vec![
                    Certificate::VoteDelegation {
                        credential: cred(7),
                        drep: to(1),
                    },
                    Certificate::ConwayStakeDeregistration {
                        credential: cred(7),
                        refund,
                    },
                    Certificate::StakeDeregistration(cred(3)),
                ]),
            ),
            (
                "a DRep leaving, with delegators that move away before and after it does",
                certs(vec![
                    Certificate::VoteDelegation {
                        credential: cred(1),
                        drep: to(2),
                    },
                    Certificate::UnregDRep {
                        credential: cred(1),
                        refund,
                    },
                    Certificate::VoteDelegation {
                        credential: cred(4),
                        drep: to(2),
                    },
                ]),
            ),
            (
                "the DRep those moved to leaving, and a delegator of it returning",
                certs(vec![
                    Certificate::UnregDRep {
                        credential: cred(2),
                        refund,
                    },
                    Certificate::VoteDelegation {
                        credential: cred(4),
                        drep: DRep::Abstain,
                    },
                ]),
            ),
            (
                "a DRep coming back",
                certs(vec![Certificate::RegDRep {
                    credential: cred(2),
                    deposit,
                    anchor: None,
                }]),
            ),
            (
                "a DRep registration and an update",
                certs(vec![
                    Certificate::RegDRep {
                        credential: cred(30),
                        deposit,
                        anchor: None,
                    },
                    Certificate::UpdateDRep {
                        credential: cred(2),
                        anchor: None,
                    },
                ]),
            ),
            ("a pool registration", certs(vec![pool(0x61, 1)])),
            ("a re-registration", certs(vec![pool(0x61, 2)])),
            (
                "a second re-registration, which supersedes the first",
                certs(vec![pool(0x61, 3), pool(0x62, 4)]),
            ),
            (
                "a retirement",
                certs(vec![Certificate::PoolRetirement {
                    pool_hash: Hash28::from_bytes([0x61; 28]),
                    epoch: 3,
                }]),
            ),
            (
                "a hot key",
                certs(vec![Certificate::CommitteeHotAuth {
                    cold_credential: cred(0x40),
                    hot_credential: cred(0x50),
                }]),
            ),
            (
                "proposals",
                Box::new(move |b| {
                    b.proposal_procedures = vec![
                        proposal(GovAction::InfoAction),
                        proposal(GovAction::UpdateCommittee {
                            prev_action_id: None,
                            members_to_remove: vec![],
                            members_to_add: new_member,
                            threshold: Rational {
                                numerator: 1,
                                denominator: 2,
                            },
                        }),
                    ];
                }),
            ),
            (
                "a vote",
                Box::new(move |b| {
                    let ballot = BTreeMap::from([(live(), vote)]);
                    b.voting_procedures.insert(Voter::DRep(cred(2)), ballot);
                }),
            ),
            (
                "a resignation",
                certs(vec![Certificate::CommitteeColdResign {
                    cold_credential: cred(0x40),
                    anchor: None,
                }]),
            ),
        ];
        assert_state_is(&mut seq, &eager, "nothing");
        for (n, (what, edit)) in steps.into_iter().enumerate() {
            let before = fingerprint(&eager.certs, &eager.gov);
            let tx = tx(n as u8 + 1, edit);
            applied.push(tx.clone());
            eager = block_applied(&ls, &applied);
            let after = fingerprint(&eager.certs, &eager.gov);
            assert_ne!(before, after, "{what} did something");
            seq.accept(&tx, &UtxoSet::new()).unwrap();
            assert_state_is(&mut seq, &eager, what);
        }
    }

    /// A tx whose only special content is an account balance interval is held against the
    /// accounts the earlier txs of the block left: the first tx takes the 5 of account 1.
    #[test]
    fn a_balance_interval_is_held_against_the_state_the_earlier_txs_left() {
        let (mut ls, mut params) = ledger();
        ls.era = Era::Dijkstra;
        params.protocol_version_major = 12;
        let dijkstra = |tag, edit: Edit| {
            let mut tx = tx(tag, edit);
            tx.era = Era::Dijkstra;
            tx
        };
        let exactly = |b| vec![(account(1), AccountBalanceInterval::exactly(Lovelace(b)))];
        for starting in [false, true] {
            let mut seq = BlockSequence::new(&ls, &params, 10);
            let interval = |tag, balance| {
                let intervals = exactly(balance);
                dijkstra(
                    tag,
                    Box::new(move |b| match starting {
                        true => b.starting_account_balance_intervals = intervals,
                        false => b.account_balance_intervals = intervals,
                    }),
                )
            };
            let none = UtxoSet::new();
            seq.accept(&interval(1, 5), &none).expect("holds at first");
            let withdrawal = dijkstra(
                2,
                Box::new(|b| {
                    b.withdrawals.insert(account(1), Lovelace(5));
                }),
            );
            seq.accept(&withdrawal, &none).expect("the withdrawal");
            let refused = seq.accept(&interval(3, 5), &none).unwrap_err().to_string();
            assert!(refused.contains("AccountBalanceIntervals"), "{refused}");
            seq.accept(&interval(4, 0), &none).expect("holds now");
        }
    }

    /// Everything [`Threaded::restore`] is answerable for.
    fn fingerprint(c: &CertSubState, gov: &GovSubState) -> impl PartialEq + std::fmt::Debug {
        // What `Threaded::of` leaves out on purpose.
        let governance = GovernanceState {
            drep_pulsing_state: None,
            future_pparams: FuturePParams::NoPParamsUpdate,
            last_ratified: Vec::new(),
            last_expired: Vec::new(),
            ..(*gov.governance).clone()
        };
        let sorted = |mut lines: Vec<String>| {
            lines.sort();
            lines
        };
        let pools = c.pool_params.iter().map(|e| format!("{e:?}")).collect();
        let future = c.future_pool_params.iter().map(|e| format!("{e:?}"));
        (
            governance,
            (c.delegations.clone(), c.vrf_key_hashes.clone()),
            (c.reward_accounts.clone(), c.stake_key_deposits.clone()),
            c.total_stake_key_deposits,
            (sorted(pools), sorted(future.collect())),
            c.pending_retirements.clone(),
        )
    }

    /// GOV runs after CERTS, so a tx whose proposal it refuses has already changed accounts,
    /// DReps and pools. Haskell discards the failed transition's state; so must this.
    #[test]
    fn a_tx_the_rules_refuse_leaves_nothing_behind() {
        let (ls, params) = ledger();
        let mut seq = BlockSequence::new(&ls, &params, 10);
        let first = tx(1, certs(vec![pool(0x61, 1), pool(0x61, 2)]));
        let eager = block_applied(&ls, std::slice::from_ref(&first));
        seq.accept(&first, &UtxoSet::new()).unwrap();
        let state = |seq: &BlockSequence| {
            let state = seq.state.state.as_ref().unwrap();
            fingerprint(&state.certs, &state.gov)
        };
        let before = state(&seq);
        let refused = tx(2, |b| {
            b.withdrawals.insert(account(2), Lovelace(5));
            b.certificates = vec![
                Certificate::ConwayStakeDeregistration {
                    credential: cred(2),
                    refund: Lovelace(2),
                },
                Certificate::UnregDRep {
                    credential: cred(1),
                    refund: Lovelace(1),
                },
                pool(0x61, 3),
                pool(0x62, 4),
                Certificate::PoolRetirement {
                    pool_hash: Hash28::from_bytes([0x63; 28]),
                    epoch: 3,
                },
            ];
            b.proposal_procedures = vec![proposal(GovAction::NoConfidence {
                prev_action_id: Some(live()),
            })];
        });
        let error = seq.accept(&refused, &UtxoSet::new()).unwrap_err();
        assert!(
            error.to_string().contains("InvalidPrevGovActionId"),
            "{error}"
        );
        assert_eq!(state(&seq), before);
        assert_state_is(&mut seq, &eager, "a refused tx");
        assert_eq!(seq.state.accepted, 1);
    }
}
