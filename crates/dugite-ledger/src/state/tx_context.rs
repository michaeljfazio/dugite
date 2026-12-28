//! The [`ValidationContext`] each transaction of a block is judged in.
//!
//! Haskell's LEDGERS folds LEDGER over a block's transactions, threading CertState and the
//! proposals (Shelley `Rules/Ledgers.hs`, `foldM`), so a transaction sees the certificates and
//! proposals of the ones before it: `[RegDRep, UnRegDRep]` in two transactions of one block is
//! valid and a second `RegDRep` is not (observed: preview block 4456609).
//!
//! A mainnet registry has up to a million entries and a block holds hundreds of transactions, so
//! nothing here may cost what the ledger holds, per transaction. Block application used to
//! collect every registry into fresh sets after each certificate transaction, which took up to
//! 19 seconds for one block (#1898). Now the pools, DReps, delegations, accounts, deposits and
//! VRF keys are read from the ledger's own maps ([`Registered`], an O(1) clone), and only what
//! has to be derived (the live proposals, the committee's sets) is kept beside them and updated
//! by the transactions that change it.

use super::header_state::HeaderClock;
use super::{CertSubState, GovernanceState, LedgerState};
use crate::validation::mir::MirPots;
use crate::validation::{Registered, ValidationContext, VrfKeyRegistry};
use dugite_primitives::transaction::{Certificate, GovAction, GovActionId, Transaction};
use dugite_primitives::value::Lovelace;
use std::sync::Arc;

/// The contexts of a sequence of transactions applied one after another.
pub(crate) struct TxContexts {
    /// Every field except the ones [`Self::next`] reads from the ledger's maps.
    derived: ValidationContext,
    /// The major protocol version, which no transaction changes.
    pv: u64,
}

impl TxContexts {
    /// Before the first transaction.
    pub(crate) fn new(ls: &LedgerState) -> Self {
        let gov = &*ls.gov.governance;
        let mut derived = with_proposals(ValidationContext::new(), gov)
            // The roots move only when RATIFY enacts an action, at an epoch boundary. A
            // proposal may also chain onto a live one, read from `active_proposals`.
            .with_enacted_gov_roots(ls.enacted_gov_roots())
            .with_epoch(ls.epoch.0)
            // #804: the DELEGATE (hot) keys and quorum of `validateMIRInsufficientGenesisSigs`.
            .with_genesis_delegate_keys(
                ls.genesis_delegates
                    .values()
                    .map(|(delegate, _)| *delegate)
                    .collect(),
            )
            .with_update_quorum(ls.update_quorum);
        if let Some(network) = ls.node_network {
            derived = derived.with_network(network);
        }
        if ls.epochs.protocol_params.protocol_version_major < 9 {
            derived = with_genesis_rules(derived, ls);
        }
        // #1028: with a constitution enacted, its guardrail is authoritative INCLUDING its
        // absence (`SNothing`), which a proposal must match. Only with no constitution at all is
        // the context left unset and the check skipped.
        if let Some(constitution) = gov.constitution.as_ref() {
            derived = derived.with_constitution_guardrail(constitution.script_hash);
        }
        TxContexts {
            derived: with_committee_keys(derived, gov),
            pv: ls.epochs.protocol_params.protocol_version_major,
        }
    }

    /// The context of the next transaction, given the state the earlier ones left. Drop it
    /// before applying the transaction: while it lives, the maps it shares are copied on write.
    pub(crate) fn next(
        &self,
        certs: &CertSubState,
        gov: &GovernanceState,
        treasury: Lovelace,
    ) -> ValidationContext {
        let mut ctx = self
            .derived
            .clone()
            .with_treasury(treasury.0)
            .with_reward_accounts_imbl(certs.reward_accounts.clone())
            .with_stake_key_deposits_imbl(certs.stake_key_deposits.clone())
            .with_drep_registry(gov.dreps.clone())
            // `psVRFKeyHashes` is the MAINTAINED registry, not a fold over the live pools
            // (#1085): a fold omits pending re-registrations, releases a retiring pool's key
            // early and cannot hold a pre-PV11 duplicate.
            .with_vrf_key_registry(VrfKeyRegistry {
                occurrences: certs.vrf_key_hashes.clone(),
                pools: Arc::clone(&certs.pool_params),
                future_pools: certs.future_pool_params.clone(),
                bls_keys: certs.bls_key_hashes.clone(),
                registered_since: Default::default(),
            });
        ctx.registered_pools = Some(Registered::keys_of(Arc::clone(&certs.pool_params)));
        ctx.registered_dreps = Some(Registered::keys_of(gov.dreps.clone()));
        ctx.vote_delegations = Some(Registered::keys_of(gov.vote_delegations.clone()));
        ctx
    }

    /// `tx` has been applied and left `gov`.
    ///
    /// Within a block proposals are only added and the enacted committee does not change, so
    /// only the transaction's own proposals and committee certificates matter, with those of its
    /// sub-transactions.
    pub(crate) fn applied(&mut self, tx: &Transaction, gov: &GovernanceState) {
        if !tx.is_valid {
            return;
        }
        let subs = &tx.body.sub_transactions;
        let proposals = subs.iter().map(|s| (s.tx_id, s.proposal_procedures.len()));
        let proposals = proposals.chain([(tx.hash, tx.body.proposal_procedures.len())]);
        for (transaction_id, index) in proposals.flat_map(|(id, n)| (0..n).map(move |i| (id, i))) {
            let id = GovActionId {
                transaction_id,
                action_index: index as u32,
            };
            let Some(proposal) = gov.proposals.get(&id) else {
                continue;
            };
            if let GovAction::UpdateCommittee { members_to_add, .. } =
                &proposal.procedure.gov_action
            {
                Arc::make_mut(self.derived.committee_members.get_or_insert_default())
                    .extend(members_to_add.keys().map(super::credential_to_hash));
            }
            Arc::make_mut(self.derived.active_proposals.get_or_insert_default())
                .insert(id, proposal.into());
        }
        if let Some(pots) = &mut self.derived.mir_pots {
            for cert in &tx.body.certificates {
                if let Certificate::MoveInstantaneousRewards { source, target } = cert {
                    // The certificate has been judged: only the state it leaves counts.
                    Arc::make_mut(pots).apply(source, target, self.pv);
                }
            }
        }
        let mut certs = tx
            .body
            .certificates
            .iter()
            .chain(subs.iter().flat_map(|s| &s.certificates));
        if certs.any(|c| {
            matches!(
                c,
                Certificate::CommitteeHotAuth { .. } | Certificate::CommitteeColdResign { .. }
            )
        }) {
            // The committee's own members only: a handful.
            self.derived = with_committee_keys(std::mem::take(&mut self.derived), gov);
        }
        // Every block a unit test applies checks the update against a rebuild.
        #[cfg(test)]
        tests::assert_same_derived(&self.derived, gov);
    }
}

/// What the rules for protocol parameter updates and MIR certificates read (Shelley to
/// Babbage).
///
/// Nothing is made up when the ledger does not have it. The Shelley genesis seeds `dsGenDelegs`
/// ([`LedgerState::seed_genesis_delegates_if_absent`]) and no certificate removes a key, so with
/// a genesis an empty map is the chain's own: then nobody may propose an update (`Ppup.hs`
/// L162-167) and no MIR certificate meets a quorum above 0, as in Haskell. A ledger that was
/// given no Shelley genesis does not know an empty map from a missing one, and has only default
/// epoch lengths and reserves, which say nothing about where its epochs end or what its pots
/// hold.
fn with_genesis_rules(mut ctx: ValidationContext, ls: &LedgerState) -> ValidationContext {
    let has_genesis = ls.genesis_config().is_some_and(|c| c.shelley.is_some());
    if has_genesis || !ls.genesis_delegates.is_empty() {
        let delegate_of = ls.genesis_delegates.iter().map(|(k, (d, _))| (*k, *d));
        ctx = ctx
            .with_genesis_delegates(ls.genesis_delegates.keys().copied().collect())
            .with_genesis_delegate_of(delegate_of.collect());
    }
    if has_genesis {
        ctx = ctx
            .with_clock(HeaderClock::of(ls))
            .with_mir_pots(MirPots::of(ls));
    }
    ctx
}

fn with_proposals(ctx: ValidationContext, gov: &GovernanceState) -> ValidationContext {
    let proposals = gov.proposals.iter();
    ctx.with_active_proposals(proposals.map(|(id, p)| (id.clone(), p.into())).collect())
        // Current members and those a live `UpdateCommittee` would add: GOVCERT accepts a hot
        // key from both (`isPotentialFutureMember`).
        .with_committee_members(gov.committee_auth_eligible_members())
}

fn with_committee_keys(ctx: ValidationContext, gov: &GovernanceState) -> ValidationContext {
    ctx.with_committee_resigned(gov.committee_resigned.keys().copied().collect())
        .with_committee_authorized_hot_keys(gov.committee_authorized_hot_keys())
        .with_committee_authorized_elected_hot_keys(gov.committee_authorized_elected_hot_keys())
        .with_committee_hot_key_registry(
            gov.committee_unresigned_hot_keys(),
            gov.committee_expiration.keys().copied().collect(),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eras::{EraRules, EraRulesImpl, RuleContext};
    use crate::state::{BlockValidationMode, DRepRegistration, PoolRegistration, ProposalState};
    use crate::validation::Contains;
    use dugite_crypto::keys::PaymentSigningKey;
    use dugite_primitives::address::{Address, EnterpriseAddress};
    use dugite_primitives::credentials::Credential;
    use dugite_primitives::era::Era;
    use dugite_primitives::hash::{Hash28, Hash32};
    use dugite_primitives::network::NetworkId;
    use dugite_primitives::protocol_params::ProtocolParameters;
    use dugite_primitives::time::EpochNo;
    use dugite_primitives::transaction::*;
    use dugite_primitives::value::Value;
    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::sync::OnceLock;

    pub(super) fn assert_same_derived(got: &ValidationContext, gov: &GovernanceState) {
        let want = with_committee_keys(with_proposals(ValidationContext::new(), gov), gov);
        macro_rules! same {
            ($($field:ident),* $(,)?) => {
                $(assert!(got.$field == want.$field, "{} differs", stringify!($field));)*
            };
        }
        same!(
            active_proposals,
            committee_members,
            committee_resigned,
            committee_authorized_hot_keys,
            committee_authorized_elected_hot_keys,
            committee_hot_key_by_cold,
            committee_enacted_cold,
        );
    }

    /// The registries of `ctx` hold what collecting them from scratch gives, for every key the
    /// tests use.
    fn assert_registries_are_the_rebuilt_ones(ctx: &ValidationContext, ls: &LedgerState) {
        let delegates_in = ctx.vote_delegations.as_ref().unwrap();
        for i in 0..=u8::MAX {
            let delegators = &ls.gov.governance.vote_delegations;
            let (got, want) = (
                delegates_in.contains(&key(i)),
                delegators.contains_key(&key(i)),
            );
            assert_eq!(got, want, "delegator {i}");
        }
        assert!(ctx.drep_registry.as_ref() == Some(&ls.gov.governance.dreps));
        assert_what_dijkstra_reads(ctx, ls);
    }

    /// The same for what a rule of Dijkstra reads: not the delegations to DReps, and of a DRep only
    /// its deposit.
    fn assert_what_dijkstra_reads(ctx: &ValidationContext, ls: &LedgerState) {
        let gov = &ls.gov.governance;
        let pools: HashSet<Hash28> = ls.certs.pool_params.keys().copied().collect();
        let dreps: HashSet<Hash32> = gov.dreps.keys().copied().collect();
        let vrf: HashMap<Hash32, u64> = ls
            .certs
            .vrf_key_hashes
            .iter()
            .map(|(k, n)| (*k, *n))
            .collect();
        let registry = ctx.registered_vrf_keys.as_ref().unwrap();
        assert_eq!(registry.occurrences.len(), vrf.len());
        for i in 0..=u8::MAX {
            let (k, h28, h32) = (key(i), hash(i), Hash32::from_bytes([i; 32]));
            let has_pool = ctx.registered_pools.as_ref().unwrap().contains(&h28);
            assert_eq!(has_pool, pools.contains(&h28), "pool {i}");
            let has_drep = ctx.registered_dreps.as_ref().unwrap().contains(&k);
            assert_eq!(has_drep, dreps.contains(&k), "DRep {i}");
            let deposit = ctx.drep_registry.as_ref().unwrap().get(&k);
            let deposit = deposit.map(|drep| drep.deposit);
            let held = gov.dreps.get(&k).map(|drep| drep.deposit);
            assert_eq!(deposit, held, "deposit of DRep {i}");
            assert_eq!(registry.occurrences.get(&h32), vrf.get(&h32), "VRF key {i}");
            let current = ls.certs.pool_params.get(&h28).map(|p| p.vrf_keyhash);
            assert_eq!(registry.current_vrf(&h28), current, "VRF key of pool {i}");
        }
        assert!(registry.future_pools == ls.certs.future_pool_params);
        assert!(registry.bls_keys == ls.certs.bls_key_hashes);
        assert!(registry.registered_since.is_empty());
        assert!(ctx.reward_accounts.as_ref() == Some(&ls.certs.reward_accounts));
        assert!(ctx.stake_key_deposits.as_ref() == Some(&ls.certs.stake_key_deposits));
        assert_same_derived(ctx, gov);
    }

    fn signer(i: u8) -> PaymentSigningKey {
        PaymentSigningKey::from_bytes(&[i; 32]).unwrap()
    }

    /// The hash of [`signer`]`(i)`'s key.
    fn hash(i: u8) -> Hash28 {
        static HASHES: OnceLock<Vec<Hash28>> = OnceLock::new();
        let of = |i| signer(i).verification_key().hash();
        HASHES.get_or_init(|| (0..=u8::MAX).map(of).collect())[usize::from(i)]
    }

    fn cred(i: u8) -> Credential {
        Credential::VerificationKey(hash(i))
    }

    fn key(i: u8) -> Hash32 {
        cred(i).to_typed_hash32()
    }

    fn account(i: u8) -> Vec<u8> {
        [&[0xE0][..], hash(i).as_bytes()].concat()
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
            operator: hash(operator),
            vrf_keyhash: Hash32::from_bytes([vrf; 32]),
            pledge: Lovelace(0),
            cost: Lovelace(1_000_000_000),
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

    /// Accounts 1-9, DReps 1-3 (DRep 1 delegated to by accounts 1-5), pool 0x60 and a one-member
    /// committee (cold key 0x40).
    fn ledger(era: Era) -> LedgerState {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = if era == Era::Dijkstra { 12 } else { 11 };
        for deposit in [
            &mut params.key_deposit,
            &mut params.pool_deposit,
            &mut params.drep_deposit,
        ] {
            *deposit = Lovelace(2);
        }
        let mut ls = LedgerState::new(params);
        ls.era = era;
        for i in 1..10 {
            let reward = if i == 1 { 5 } else { 0 };
            ls.certs.reward_accounts.insert(key(i), Lovelace(reward));
            ls.certs.stake_key_deposits.insert(key(i), 2);
        }
        let registration = PoolRegistration {
            pool_id: hash(0x60),
            vrf_keyhash: Hash32::from_bytes([9; 32]),
            pledge: Lovelace(0),
            cost: Lovelace(1_000_000_000),
            margin_numerator: 0,
            margin_denominator: 1,
            reward_account: account(1),
            owners: vec![],
            relays: vec![],
            metadata_url: None,
            metadata_hash: None,
            bls_key: None,
        };
        ls.certs.vrf_key_hashes.insert(registration.vrf_keyhash, 1);
        Arc::make_mut(&mut ls.certs.pool_params).insert(registration.pool_id, registration);
        let gov = Arc::make_mut(&mut ls.gov.governance);
        gov.committee_expiration.insert(key(0x40), EpochNo(500));
        for i in 1..4 {
            let registration = DRepRegistration {
                credential: cred(i),
                deposit: Lovelace(2),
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
        ls
    }

    fn live() -> GovActionId {
        GovActionId {
            transaction_id: Hash32::from_bytes([0x99; 32]),
            action_index: 0,
        }
    }

    type Edit = Box<dyn FnOnce(&mut TransactionBody)>;

    fn certs(certificates: Vec<Certificate>) -> Edit {
        Box::new(move |b| b.certificates = certificates)
    }

    fn steps() -> Vec<(&'static str, Edit)> {
        let (deposit, pool_hash) = (Lovelace(2), hash(0x60));
        let refund = deposit;
        let to = |i: u8| DRep::KeyHash(key(i));
        let vote = VotingProcedure {
            vote: Vote::Yes,
            anchor: None,
        };
        let new_member = BTreeMap::from([(cred(0x41), 400)]);
        vec![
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
                    pool_hash: hash(0x61),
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
        ]
    }

    fn apply(ls: &mut LedgerState, tx: &Transaction) {
        let params = ls.epochs.protocol_params.clone();
        let ctx = RuleContext {
            params: &params,
            current_slot: 10,
            current_epoch: ls.epoch,
            era: ls.era,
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
            tx_index: 0,
            conway_genesis: ls.conway_genesis_init.as_ref(),
            dijkstra_genesis: ls.dijkstra_genesis.as_deref(),
            max_lovelace_supply: ls.max_lovelace_supply,
            leios_max_key_age: ls.leios_max_key_age(),
        };
        EraRulesImpl::for_era(ls.era)
            .apply_valid_tx(
                tx,
                BlockValidationMode::ValidateAll,
                &ctx,
                &mut ls.utxo,
                &mut ls.certs,
                &mut ls.gov,
                &mut ls.epochs,
            )
            .unwrap();
    }

    /// Every kind of certificate, votes, proposals and withdrawals, one tx after another.
    fn after_each_step_the_context_is_the_rebuilt_one(
        mut ls: LedgerState,
        steps: Vec<(&'static str, Transaction)>,
    ) {
        let mut contexts = TxContexts::new(&ls);
        let next = |c: &TxContexts, ls: &LedgerState| {
            c.next(&ls.certs, &ls.gov.governance, ls.epochs.treasury)
        };
        assert_registries_are_the_rebuilt_ones(&next(&contexts, &ls), &ls);
        for (what, tx) in steps {
            println!("{what}");
            let before = (ls.certs.clone(), ls.gov.clone());
            // What the levels after a sub-transaction are judged in, before any is applied.
            let subs = tx.body.sub_transactions.iter();
            let judged = subs.fold(next(&contexts, &ls), |ctx, sub| {
                let level = crate::validation::dijkstra::as_transaction(sub, true);
                crate::validation::dijkstra::after(ctx, &level, &[], &ls.epochs.protocol_params)
            });
            apply(&mut ls, &tx);
            assert!(
                format!("{before:?}") != format!("{:?}", (&ls.certs, &ls.gov)),
                "{what} did something"
            );
            contexts.applied(&tx, &ls.gov.governance);
            if !tx.body.sub_transactions.is_empty() {
                assert_what_dijkstra_reads(&judged, &ls);
            }
            assert_registries_are_the_rebuilt_ones(&next(&contexts, &ls), &ls);
        }
    }

    fn numbered(n: usize, era: Era) -> Transaction {
        let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([n as u8 + 1; 32]));
        tx.era = era;
        tx.is_valid = true;
        tx
    }

    #[test]
    fn the_context_is_the_rebuilt_one_after_every_kind_of_tx() {
        let txs = steps().into_iter().enumerate().map(|(n, (what, edit))| {
            let mut tx = numbered(n, Era::Conway);
            edit(&mut tx.body);
            (what, tx)
        });
        after_each_step_the_context_is_the_rebuilt_one(ledger(Era::Conway), txs.collect());
    }

    /// The same as sub-transactions of Dijkstra txs.
    #[test]
    fn the_context_is_the_rebuilt_one_after_every_kind_of_sub_transaction() {
        let mut ls = ledger(Era::Dijkstra);
        let funds = TransactionOutput {
            address: Address::Enterprise(EnterpriseAddress {
                network: NetworkId::Testnet,
                payment: cred(1),
            }),
            value: Value::lovelace(1),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        };
        let txs = steps()
            .into_iter()
            .enumerate()
            .map(|(n, (what, edit))| {
                let mut body = TransactionBody::default();
                edit(&mut body);
                let mut tx = numbered(n, Era::Dijkstra);
                let input = TransactionInput {
                    transaction_id: tx.hash,
                    index: 9,
                };
                let id = Hash32::from_bytes([n as u8 + 101; 32]);
                tx.body.sub_transactions = vec![SubTransaction {
                    inputs: vec![input.clone()],
                    tx_id: id,
                    certificates: body.certificates,
                    voting_procedures: body.voting_procedures,
                    proposal_procedures: body.proposal_procedures,
                    withdrawals: body.withdrawals,
                    ..Default::default()
                }];
                ls.utxo.utxo_set.insert(input, funds.clone());
                (what, tx)
            })
            .collect();
        after_each_step_the_context_is_the_rebuilt_one(ls, txs);
    }

    #[test]
    fn a_phase2_invalid_tx_changes_nothing() {
        let ls = ledger(Era::Conway);
        let mut contexts = TxContexts::new(&ls);
        let mut tx = numbered(0, Era::Conway);
        tx.is_valid = false;
        tx.body.certificates = vec![Certificate::CommitteeColdResign {
            cold_credential: cred(0x40),
            anchor: None,
        }];
        contexts.applied(&tx, &ls.gov.governance);
        let ctx = contexts.next(&ls.certs, &ls.gov.governance, ls.epochs.treasury);
        assert_registries_are_the_rebuilt_ones(&ctx, &ls);
    }
}
