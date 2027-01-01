//! Endorser blocks with invalid transactions that a quorum has certified all the same.
//!
//! cardano-node applies them without validation (`applyEndorserBlockNoValidation`, cardano-ledger
//! 12.0.1 `Dijkstra/Block.hs` L149-170), and the ledger goes on from what the rules make of them
//! then. Each case first shows that the transaction is invalid, and why. What has to come out was
//! read from the rules. A cardano-node 12.0.1 that followed a private chain with such endorser
//! blocks had the same ledger after them; the cases here are smaller than those.

#[path = "common/dijkstra_world.rs"]
mod dijkstra_world;

use dijkstra_world::*;
use dugite_ledger::eras::endorser_block::EndorserBlockSource;
use dugite_ledger::ledger_seq::{apply_delta_to_state, LedgerDelta};
use dugite_ledger::state::ledger_view::EndorsedState;
use dugite_ledger::state::snapshot_format::LedgerStateSnapshot;
use dugite_ledger::state::{BlockValidationMode, DRepRegistration, EbAnnouncement, LedgerState};
use dugite_primitives::address::{Address, BaseAddress};
use dugite_primitives::block::{
    Block, DijkstraBlockCerts, EbReferencesAnnouncement, LeiosCert, LeiosHeaderFields,
};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::leios::{EndorserBlock, LeiosPoint};
use dugite_primitives::network::NetworkId;
use dugite_primitives::time::{EpochNo, SlotNo};
use dugite_primitives::transaction::*;
use dugite_primitives::value::Lovelace;
use std::collections::BTreeMap;
use std::sync::Arc;

const KEY_DEPOSIT: u64 = 2 * ADA;

fn id(seed: u8) -> Hash32 {
    key_cred(seed).to_typed_hash32()
}

fn endorser_block(transactions: Vec<Transaction>) -> EndorserBlock {
    EndorserBlock {
        hash: Hash32::from_bytes([0xeb; 32]),
        size: 40,
        transactions_size: 600,
        transactions,
    }
}

fn announce(ledger: &mut LedgerState, endorser_block: &EndorserBlock) {
    ledger.last_eb_announcement = Some(EbAnnouncement {
        announcement: EbReferencesAnnouncement {
            hash: endorser_block.hash,
            size: endorser_block.size,
        },
        issuer: key_hash(OPERATOR),
        slot: SlotNo(1),
        header_hash: Hash32::from_bytes([1; 32]),
        is_applied: false,
    });
}

/// Everything but the UTxO set.
fn without_utxo(state: &LedgerState) -> Vec<u8> {
    let mut view = LedgerStateSnapshot::from(state);
    view.utxo_set = Default::default();
    view.diff_seq = Default::default();
    bincode::serialize(&view).unwrap()
}

fn outputs(state: &LedgerState) -> BTreeMap<TransactionInput, TransactionOutput> {
    state.utxo.utxo_set.iter().into_iter().collect()
}

fn apply(ledger: &mut LedgerState, transactions: Vec<Transaction>) {
    let endorser_block = endorser_block(transactions);
    announce(ledger, &endorser_block);
    let before = outputs(ledger);

    // The forger has the same state, and sees the same outputs.
    let copy = EndorsedState::of(ledger, &endorser_block).unwrap();
    let diff = ledger
        .apply_certified_endorser_block(&endorser_block)
        .unwrap();
    assert!(ledger.last_eb_announcement.unwrap().is_applied);
    let view = dugite_ledger::state::ledger_view::LedgerView::endorsed(ledger, &copy).unwrap();
    let after = outputs(ledger);
    for input in before.keys().chain(after.keys()) {
        use dugite_ledger::UtxoLookup;
        assert_eq!(view.lookup(input).as_ref(), after.get(input), "{input:?}");
    }
    let forger = view.state();
    assert_eq!(forger.certs.unusual, ledger.certs.unusual);
    assert_eq!(forger.certs.reward_accounts, ledger.certs.reward_accounts);
    assert_eq!(forger.certs.delegations, ledger.certs.delegations);
    assert!(*forger.gov.governance == *ledger.gov.governance);
    assert_eq!(forger.utxo.epoch_fees, ledger.utxo.epoch_fees);

    // The difference leads back.
    let mut undone = after;
    for (input, output) in diff.deletes {
        assert!(undone.insert(input, output).is_none());
    }
    for (input, _) in diff.inserts {
        assert!(undone.remove(&input).is_some());
    }
    assert_eq!(undone, before);

    // A node that starts again has the same stake.
    let held = ledger.certs.stake_distribution.stake_map.clone();
    ledger.rebuild_stake_distribution();
    assert_eq!(ledger.certs.stake_distribution.stake_map, held);
}

/// `edit` makes a transaction that is refused before a vote for the reason `why`. Returned is the
/// world after the endorser block with it, in which nothing was validated.
fn certified(why: &str, edit: impl FnOnce(&mut World)) -> World {
    let mut world = World::new(Era::Dijkstra);
    world.params().key_deposit = Lovelace(KEY_DEPOSIT);
    edit(&mut world);
    world.finish();
    let refused = format!("{:?}", world.before_a_vote(None).unwrap_err());
    assert!(refused.contains(why), "{refused}, not {why}");
    let tx = world.tx.clone();
    apply(&mut world.ledger, vec![tx]);
    if world.tx.is_valid {
        assert_eq!(world.ledger.utxo.epoch_fees, Lovelace(FEE));
        assert!(!world.ledger.utxo.utxo_set.contains(&txin(FUND)));
        assert!(world.ledger.utxo.utxo_set.contains(&made_by(&world.tx, 0)));
    }
    world
}

fn made_by(tx: &Transaction, index: u32) -> TransactionInput {
    TransactionInput {
        transaction_id: tx.hash,
        index,
    }
}

fn staked(seed: u8, lovelace: u64) -> TransactionOutput {
    let mut output = output(key_cred(PAYER), lovelace);
    output.address = Address::Base(BaseAddress {
        network: NetworkId::Mainnet,
        payment: key_cred(PAYER),
        stake: key_cred(seed),
    });
    output
}

fn stake(ledger: &LedgerState, seed: u8) -> Option<u64> {
    let stake = ledger.certs.stake_distribution.stake_map.get(&id(seed));
    stake.map(|coin| coin.0)
}

/// An output that is there from the start, and its stake.
fn fund(ledger: &mut LedgerState, tag: u8, output: TransactionOutput) {
    ledger.utxo.utxo_set.insert(txin(tag), output);
    ledger.rebuild_stake_distribution();
}

#[test]
fn a_withdrawal_takes_from_the_accounts_that_there_are() {
    let world = certified("ithdraw", |w| {
        w.balanced = false;
        w.withdraw(5);
    });
    assert_eq!(world.balance(), None);

    let world = certified("ithdraw", |w| {
        w.balanced = false;
        w.staker(true);
        w.withdraw(BALANCE + 5);
    });
    assert_eq!(world.balance(), Some(5u64.wrapping_neg()));

    // A part of the balance, and under the address on the other network.
    let world = certified("ithdraw", |w| {
        w.balanced = false;
        w.staker(true);
        let of = account(STAKER, 0);
        w.body().withdrawals.insert(of, Lovelace(7));
        w.withdraw(5);
    });
    assert_eq!(world.balance(), Some(BALANCE - 12));
}

#[test]
fn a_direct_deposit_goes_to_the_accounts_that_there_are() {
    let world = certified("DirectDeposit", |w| {
        let deposits = &mut w.body().direct_deposits;
        deposits.insert(account(STAKER, 1), Lovelace(5));
    });
    assert_eq!(world.balance(), None);

    let world = certified("DirectDeposit", |w| {
        w.staker(false);
        w.balanced = false;
        let deposits = &mut w.body().direct_deposits;
        deposits.insert(account(STAKER, 0), Lovelace(u64::MAX));
        deposits.insert(account(STAKER, 1), Lovelace(3));
    });
    assert_eq!(world.balance(), Some(BALANCE + 2));
}

fn proposal(gov_action: GovAction) -> ProposalProcedure {
    ProposalProcedure {
        deposit: Lovelace(3),
        return_addr: account(STAKER, 1),
        gov_action,
        anchor: Anchor {
            url: "https://example.org".into(),
            data_hash: Hash32::ZERO,
        },
    }
}

fn no_confidence(previous: Option<GovActionId>) -> GovAction {
    GovAction::NoConfidence {
        prev_action_id: previous,
    }
}

fn action(transaction_id: Hash32, action_index: u32) -> GovActionId {
    GovActionId {
        transaction_id,
        action_index,
    }
}

/// `proposalsAddAction` drops a proposal whose previous action is neither the root nor proposed,
/// and takes any other, whatever its deposit, its return account or its contents.
#[test]
fn a_proposal_without_its_previous_action_is_left_out() {
    let unknown = action(Hash32::from_bytes([9; 32]), 0);
    let world = certified("InvalidPrevGovActionId", |w| {
        w.balanced = false;
        let of = w.tx.hash;
        w.body().proposal_procedures = vec![
            proposal(no_confidence(Some(unknown.clone()))),
            proposal(no_confidence(None)),
            proposal(no_confidence(Some(action(of, 1)))),
            // The child of one that was left out.
            proposal(no_confidence(Some(action(of, 0)))),
            proposal(GovAction::InfoAction),
            // Another purpose than that of the action it names.
            proposal(GovAction::HardForkInitiation {
                prev_action_id: Some(action(of, 1)),
                protocol_version: (13, 0),
            }),
            // It cannot follow the present version.
            proposal(GovAction::HardForkInitiation {
                prev_action_id: None,
                protocol_version: (99, 0),
            }),
        ];
    });
    let governance = &world.ledger.gov.governance;
    // Each of the seven counts, with the deposit of the parameters.
    let of_all = 7 * world.ledger.epochs.protocol_params.gov_action_deposit.0;
    let held = governance.proposals.values();
    let held: u64 = held.map(|p| p.procedure.deposit.0).sum();
    let deposits = world.ledger.certs.unusual.deposits;
    assert_eq!(deposits, i128::from(of_all) - i128::from(held));
    let indices = |ids: Vec<&GovActionId>| ids.iter().map(|i| i.action_index).collect::<Vec<_>>();
    assert_eq!(
        indices(governance.proposals.keys().collect()),
        [1, 2, 4, 6],
        "the proposals"
    );
    let order = governance.proposals.values().map(|p| p.submission_index);
    assert_eq!(order.collect::<Vec<_>>(), [0, 1, 2, 3]);
    let kept = &governance.proposals[&action(world.tx.hash, 1)];
    assert_eq!(kept.procedure.deposit, Lovelace(3));
}

fn known_drep(w: &mut World, seed: u8) {
    let drep = DRepRegistration {
        credential: key_cred(seed),
        deposit: Lovelace(500),
        anchor: None,
        registered_epoch: EpochNo(0),
        drep_expiry: EpochNo(20),
        active: true,
        delegs: Default::default(),
    };
    Arc::make_mut(&mut w.ledger.gov.governance)
        .dreps
        .insert(id(seed), drep);
}

const YES: VotingProcedure = VotingProcedure {
    vote: Vote::Yes,
    anchor: None,
};

#[test]
fn votes_of_strangers_and_on_nothing_are_left_out() {
    let world = certified("VotersDoNotExist", |w| {
        known_drep(w, STAKER);
        let of = w.tx.hash;
        let votes = BTreeMap::from([
            (action(of, 0), YES),
            (action(Hash32::from_bytes([9; 32]), 0), YES),
        ]);
        let cold = id(0x21);
        let gov = Arc::make_mut(&mut w.ledger.gov.governance);
        gov.committee_hot_keys.insert(cold, id(0x22));
        let body = w.body();
        body.proposal_procedures = vec![proposal(GovAction::InfoAction)];
        for voter in [
            Voter::DRep(key_cred(STAKER)),
            Voter::DRep(key_cred(OWNER)),
            Voter::StakePool(key_hash(OPERATOR).to_hash32_padded()),
            Voter::ConstitutionalCommittee(key_cred(0x22)),
            Voter::ConstitutionalCommittee(key_cred(0x21)),
        ] {
            body.voting_procedures.insert(voter, votes.clone());
        }
    });
    let votes = &world.ledger.gov.governance.votes_by_action;
    assert_eq!(votes.len(), 1);
    let voters: Vec<_> = votes[&action(world.tx.hash, 0)].keys().cloned().collect();
    assert_eq!(
        voters,
        [
            Voter::ConstitutionalCommittee(key_cred(0x22)),
            Voter::DRep(key_cred(STAKER)),
        ]
    );
}

/// Everything happens twice but for the outputs: they have the same names.
#[test]
fn the_same_body_twice_counts_twice() {
    let mut world = World::new(Era::Dijkstra);
    world.staker(false);
    known_drep(&mut world, OWNER);
    let deposits = &mut world.body().direct_deposits;
    deposits.insert(account(STAKER, 1), Lovelace(5));
    world.body().donation = Some(Lovelace(11));
    world.body().outputs.push(staked(STAKER, 70));
    let returns_to = account(STAKER, 1);
    let mut info = proposal(GovAction::InfoAction);
    info.return_addr = returns_to;
    info.deposit = world.ledger.epochs.protocol_params.gov_action_deposit;
    world.balanced = false;
    world.body().proposal_procedures = vec![info];
    world.finish();
    let first = world.tx.clone();
    let mut voting = first.clone();
    voting.hash = Hash32::from_bytes([0xC1; 32]);
    voting.body = TransactionBody {
        voting_procedures: BTreeMap::from([(
            Voter::DRep(key_cred(OWNER)),
            BTreeMap::from([(action(first.hash, 0), YES)]),
        )]),
        ..Default::default()
    };
    let mut second = first.clone();
    second.witness_set.vkey_witnesses.clear();

    apply(&mut world.ledger, vec![first.clone(), voting, second]);
    let ledger = &world.ledger;
    assert_eq!(ledger.utxo.epoch_fees, Lovelace(2 * FEE));
    assert_eq!(ledger.utxo.pending_donations, Lovelace(22));
    assert_eq!(world.balance(), Some(BALANCE + 10));
    // The new outputs are added to the stake, whether they are there or not.
    assert_eq!(stake(ledger, STAKER), Some(140));
    assert!(ledger.utxo.utxo_set.contains(&made_by(&first, 1)));
    // The second proposal replaces the first, whose votes were with it.
    let governance = &ledger.gov.governance;
    assert_eq!(governance.proposals.len(), 1);
    assert!(governance.votes_by_action.is_empty());

    // Spending the output leaves the stake of the one that never was.
    let mut spend = first.clone();
    spend.hash = Hash32::from_bytes([0xC2; 32]);
    spend.body = TransactionBody {
        inputs: vec![made_by(&first, 1)],
        ..Default::default()
    };
    apply(&mut world.ledger, vec![spend]);
    assert_eq!(stake(&world.ledger, STAKER), Some(70));
}

/// The fee is what the collateral has more than what goes back, whatever the transaction says.
#[test]
fn a_transaction_that_fails_pays_what_it_loses() {
    let fee = |found: bool, returned: u64| {
        let world = certified("Collateral mismatch", |w| {
            w.phase_2_invalid();
            w.body().total_collateral = Some(Lovelace(3 * ADA));
            w.body().collateral_return = Some(staked(STAKER, returned));
            w.staker(false);
            // Nothing else of it happens.
            w.balanced = false;
            w.withdraw(BALANCE + 1);
            w.sub(&[], |sub| {
                sub.direct_deposits.insert(account(STAKER, 1), Lovelace(1));
            });
            if !found {
                w.ledger.utxo.utxo_set.remove(&txin(COLLATERAL));
            }
        });
        assert_eq!(world.balance(), Some(BALANCE));
        let ledger = &world.ledger;
        assert!(ledger.utxo.utxo_set.contains(&txin(FUND)));
        assert!(ledger.utxo.utxo_set.contains(&txin(OF_SUB)));
        assert!(!ledger.utxo.utxo_set.contains(&txin(COLLATERAL)));
        assert!(ledger.utxo.utxo_set.contains(&made_by(&world.tx, 1)));
        assert_eq!(stake(ledger, STAKER), Some(returned));
        ledger.utxo.epoch_fees.0
    };
    let ada = i128::from(ADA);
    assert_eq!(fee(true, 4 * ADA), 6 * ada);
    assert_eq!(fee(true, 12 * ADA), -2 * ada);
    assert_eq!(fee(false, 4 * ADA), -4 * ada);
}

#[test]
fn a_delegation_needs_an_account() {
    let to_pool = || Certificate::StakeDelegation {
        credential: key_cred(STAKER),
        pool_hash: key_hash(OPERATOR),
    };
    let to_drep = || Certificate::VoteDelegation {
        credential: key_cred(STAKER),
        drep: DRep::KeyHash(key_hash(OWNER).to_hash32_padded()),
    };
    let to_both = || Certificate::StakeVoteDelegation {
        credential: key_cred(STAKER),
        pool_hash: key_hash(OPERATOR),
        drep: DRep::Abstain,
    };
    let world = certified("StakeKeyNotRegisteredDELEG", |w| {
        w.registered_pool();
        known_drep(w, OWNER);
        w.body().certificates = vec![to_pool(), to_drep(), to_both()];
        w.signers.push(STAKER);
    });
    let (certs, gov) = (&world.ledger.certs, &world.ledger.gov.governance);
    assert!(certs.delegations.is_empty() && certs.reward_accounts.is_empty());
    assert!(gov.vote_delegations.is_empty());
    assert!(gov.dreps[&id(OWNER)].delegs.is_empty());

    // And nothing but that: neither the pool nor the DRep has to exist.
    let world = certified("DelegateeStakePoolNotRegisteredDELEG", |w| {
        w.staker(false);
        w.body().certificates = vec![to_pool(), to_drep()];
        w.signers.push(STAKER);
    });
    let (certs, gov) = (&world.ledger.certs, &world.ledger.gov.governance);
    assert_eq!(
        certs.delegations.get(&id(STAKER)),
        Some(&key_hash(OPERATOR))
    );
    assert_eq!(certs.unusual.not_listed.len(), 1);
    let drep = DRep::KeyHash(key_hash(OWNER).to_hash32_padded());
    assert_eq!(gov.vote_delegations.get(&id(STAKER)), Some(&drep));
}

/// A second registration makes a new account: the balance and the delegations are gone, and the
/// pool still lists the account.
#[test]
fn a_registration_makes_a_new_account() {
    let world = certified("StakeKeyRegisteredDELEG", |w| {
        w.registered_pool();
        known_drep(w, OWNER);
        w.staker(true);
        w.ledger
            .certs
            .delegations
            .insert(id(STAKER), key_hash(OPERATOR));
        w.balanced = false;
        w.body().certificates = vec![Certificate::ConwayStakeRegistration {
            credential: key_cred(STAKER),
            // Not what the parameters say.
            deposit: Lovelace(1),
        }];
        w.signers.push(STAKER);
    });
    let (certs, gov) = (&world.ledger.certs, &world.ledger.gov.governance);
    assert_eq!(world.balance(), Some(0));
    assert_eq!(
        certs.stake_key_deposits.get(&id(STAKER)),
        Some(&KEY_DEPOSIT)
    );
    assert_eq!(certs.total_stake_key_deposits, KEY_DEPOSIT);
    assert_eq!(certs.unusual.deposits, i128::from(KEY_DEPOSIT));
    assert!(certs.delegations.is_empty());
    assert!(gov.vote_delegations.is_empty());
    let listed: Vec<_> = certs.unusual.listed.iter().copied().collect();
    assert_eq!(listed, [(key_hash(OPERATOR), id(STAKER))]);
    assert!(certs.unusual.not_listed.is_empty());
}

/// A DRep too, which nobody delegates to then. The deposit is that of the parameters.
#[test]
fn a_registration_makes_a_new_drep() {
    let world = certified("ConwayDRepAlreadyRegistered", |w| {
        w.staker(false);
        known_drep(w, OWNER);
        let gov = Arc::make_mut(&mut w.ledger.gov.governance);
        gov.vote_delegations.insert(
            id(STAKER),
            DRep::KeyHash(key_hash(OWNER).to_hash32_padded()),
        );
        let known = gov.dreps.get_mut(&id(OWNER)).unwrap();
        known.delegs.insert(id(STAKER));
        known.deposit = Lovelace(3);
        w.params().drep_deposit = Lovelace(70);
        w.balanced = false;
        w.body().certificates = vec![Certificate::RegDRep {
            credential: key_cred(OWNER),
            deposit: Lovelace(1),
            anchor: None,
        }];
        w.signers.push(OWNER);
    });
    let (certs, gov) = (&world.ledger.certs, &world.ledger.gov.governance);
    let new = &gov.dreps[&id(OWNER)];
    assert_eq!(new.deposit, Lovelace(70));
    assert!(new.delegs.is_empty());
    assert_eq!(
        gov.vote_delegations.get(&id(STAKER)),
        Some(&DRep::KeyHash(key_hash(OWNER).to_hash32_padded())),
        "the account delegates still"
    );
    // 70 more, for a DRep that had 3 and has 70.
    assert_eq!(certs.unusual.deposits, 3);
}

/// `utxosDeposited` follows from the transactions until the next epoch, which sets it to what
/// there is.
#[test]
fn the_deposits_are_right_again_in_the_next_epoch() {
    let mut world = certified("StakeKeyNotRegisteredDELEG", |w| {
        w.balanced = false;
        w.deregister();
        let again = w.body().certificates[0].clone();
        w.sub(&[], |sub| sub.certificates.push(again));
    });
    let deposits = world.ledger.certs.unusual.deposits;
    assert_eq!(deposits, -2 * i128::from(KEY_DEPOSIT));
    next_epoch(&mut world.ledger);
    assert!(world.ledger.certs.unusual.is_empty());
}

#[test]
fn what_ends_has_to_be_there() {
    let world = certified("StakePoolNotRegisteredOnKeyPOOL", |w| {
        w.balanced = false;
        w.deregister();
        w.body().certificates.extend([
            Certificate::UnregDRep {
                credential: key_cred(OWNER),
                refund: Lovelace(5),
            },
            Certificate::UpdateDRep {
                credential: key_cred(OWNER),
                anchor: None,
            },
            Certificate::PoolRetirement {
                pool_hash: key_hash(OPERATOR),
                epoch: 1_000_000,
            },
        ]);
    });
    let (certs, gov) = (&world.ledger.certs, &world.ledger.gov.governance);
    assert!(certs.reward_accounts.is_empty() && certs.stake_key_deposits.is_empty());
    assert!(gov.dreps.is_empty());
    assert_eq!(certs.unusual.deposits, -i128::from(KEY_DEPOSIT + 5));
    // `psRetiring` takes a pool that is not registered.
    let retiring = certs.pending_retirements.get(&key_hash(OPERATOR));
    assert_eq!(retiring, Some(&EpochNo(1_000_000)));
}

#[test]
fn one_authorization_of_a_member_replaces_the_other() {
    let cold = Credential::VerificationKey(key_hash(0x21));
    let hot = key_cred(0x22);
    for resigns_last in [false, true] {
        let world = certified("is not a current CC member", |w| {
            let mut certificates = vec![
                Certificate::CommitteeColdResign {
                    cold_credential: cold.clone(),
                    anchor: None,
                },
                Certificate::CommitteeHotAuth {
                    cold_credential: cold.clone(),
                    hot_credential: hot.clone(),
                },
            ];
            if resigns_last {
                certificates.reverse();
            }
            w.body().certificates = certificates;
            w.signers.push(0x21);
        });
        let governance = &world.ledger.gov.governance;
        let authorized = governance.committee_authorized_hot_keys();
        assert_eq!(authorized.contains(&id(0x22)), !resigns_last);
        assert_eq!(
            governance.committee_resigned.len(),
            usize::from(resigns_last)
        );
    }
}

/// An input that is not there brings nothing, and the outputs are there all the same.
#[test]
fn what_is_not_there_is_passed_over() {
    let world = certified("BadInputsUTxO", |w| {
        w.body().inputs.push(txin(0x77));
        w.body().outputs.push(staked(STAKER, 9));
    });
    assert_eq!(stake(&world.ledger, STAKER), Some(9));

    // Two that spend the same: the second finds nothing.
    let mut world = World::new(Era::Dijkstra);
    world.finish();
    fund(&mut world.ledger, 0x30, staked(STAKER, 50));
    world.body().inputs = vec![txin(0x30)];
    let first = world.tx.clone();
    let mut second = first.clone();
    second.hash = Hash32::from_bytes([0xC1; 32]);
    apply(&mut world.ledger, vec![first.clone(), second.clone()]);
    let ledger = &world.ledger;
    assert_eq!(stake(ledger, STAKER), None);
    assert_eq!(ledger.utxo.epoch_fees, Lovelace(2 * FEE));
    for tx in [first, second] {
        assert!(ledger.utxo.utxo_set.contains(&made_by(&tx, 0)));
    }
}

/// A block had the transaction before. ouroboros-consensus does not load its outputs
/// (`endorserBlockKeys`): they cannot be spent before it, and if they are spent after it they
/// stay in the set.
#[test]
fn outputs_from_before_are_not_loaded() {
    let spend = |tx: &Transaction| {
        let mut spend = tx.clone();
        spend.hash = Hash32::from_bytes([0xC1; 32]);
        spend.body = TransactionBody {
            inputs: vec![made_by(tx, 1)],
            ..Default::default()
        };
        spend
    };
    for (order, left) in [([0, 1], 7), ([1, 0], 14)] {
        let mut world = World::new(Era::Dijkstra);
        world.body().outputs.push(staked(STAKER, 7 * ADA));
        world.finish();
        let tx = world.tx.clone();
        world.block().unwrap();
        assert_eq!(stake(&world.ledger, STAKER), Some(7 * ADA));
        let both = [tx.clone(), spend(&tx)];
        apply(&mut world.ledger, order.map(|i| both[i].clone()).to_vec());
        assert!(world.ledger.utxo.utxo_set.contains(&made_by(&tx, 1)));
        // 7 from before and 7 for the second time, less 7 if the spending one found them.
        assert_eq!(stake(&world.ledger, STAKER), Some(left * ADA), "{order:?}");
    }
}

/// Sub-transactions come first, each with the effect of a transaction but without a fee.
#[test]
fn a_sub_transaction_is_not_judged_either() {
    let world = certified("WithdrawalsExceedAccountBalance", |w| {
        w.balanced = false;
        w.staker(false);
        w.sub(&[STAKER], |sub| {
            sub.withdrawals
                .insert(account(STAKER, 1), Lovelace(BALANCE + 1));
            sub.withdrawals.insert(account(OWNER, 1), Lovelace(1));
            sub.donation = Some(Lovelace(4));
            sub.inputs.push(txin(0x77));
        });
        let deposits = &mut w.body().direct_deposits;
        deposits.insert(account(STAKER, 1), Lovelace(3));
    });
    assert_eq!(world.balance(), Some(2));
    assert_eq!(world.ledger.utxo.pending_donations, Lovelace(4));
    let utxo = &world.ledger.utxo.utxo_set;
    assert!(!utxo.contains(&txin(OF_SUB)));
}

/// On valid transactions the result is that of `ApplyOnly`.
#[test]
fn valid_transactions_have_the_effect_that_they_always_have() {
    type Edit = fn(&mut World);
    let edits: [(&str, Edit); 9] = [
        ("plain", |_| {}),
        ("withdrawal", |w| {
            w.staker(true);
            w.withdraw(BALANCE);
        }),
        ("deregistration", |w| {
            w.staker(true);
            w.withdraw(BALANCE);
            w.deregister();
        }),
        ("registration and delegation", |w| {
            w.registered_pool();
            let deposit = w.ledger.epochs.protocol_params.key_deposit;
            w.signers.push(STAKER);
            w.body().certificates = vec![
                Certificate::ConwayStakeRegistration {
                    credential: key_cred(STAKER),
                    deposit,
                },
                Certificate::StakeVoteDelegation {
                    credential: key_cred(STAKER),
                    pool_hash: key_hash(OPERATOR),
                    drep: DRep::Abstain,
                },
            ];
        }),
        ("pool", |w| {
            w.registered_pool();
            w.register(costlier());
            w.signers.push(OWNER);
        }),
        ("direct deposit", |w| {
            w.staker(false);
            let deposits = &mut w.body().direct_deposits;
            deposits.insert(account(STAKER, 1), Lovelace(5));
        }),
        ("script", |w| w.mint_with_v3(true)),
        ("failing script", |w| w.phase_2_invalid()),
        ("sub-transaction", |w| {
            w.staker(false);
            w.sub(&[], |sub| {
                sub.direct_deposits.insert(account(STAKER, 1), Lovelace(1));
                sub.outputs.push(staked(STAKER, 2 * ADA));
            });
        }),
    ];
    for (what, edit) in edits {
        let mut world = World::new(Era::Dijkstra);
        edit(&mut world);
        world.finish();
        assert_eq!(world.before_a_vote(None), Ok(()), "{what}");
        let endorser_block = endorser_block(vec![world.tx.clone()]);
        let mut judged = world.ledger.clone();
        announce(&mut judged, &endorser_block);
        judged
            .apply_endorser_block(&endorser_block, BlockValidationMode::ApplyOnly)
            .unwrap();
        apply(&mut world.ledger, vec![world.tx]);
        assert!(
            without_utxo(&world.ledger) == without_utxo(&judged),
            "{what}"
        );
        assert_eq!(outputs(&world.ledger), outputs(&judged), "{what}");
        assert!(world.ledger.certs.unusual.is_empty(), "{what}");
    }
}

#[test]
fn an_endorser_block_has_to_be_the_announced_one() {
    let mut world = World::new(Era::Dijkstra);
    world.finish();
    let ledger = &mut world.ledger;
    let mut block = endorser_block(vec![world.tx.clone()]);
    let untouched = without_utxo(ledger);
    let refusal = ledger.apply_certified_endorser_block(&block).unwrap_err();
    assert_eq!(refusal, "EbWasNotAnnounced");
    assert!(without_utxo(ledger) == untouched);
    announce(ledger, &block);
    block.size += 1;
    let refusal = ledger.apply_certified_endorser_block(&block).unwrap_err();
    assert!(refusal.contains("EbAnnouncementSizeMismatch"), "{refusal}");
    block.size -= 1;
    ledger.apply_certified_endorser_block(&block).unwrap();
    let refusal = ledger.apply_certified_endorser_block(&block).unwrap_err();
    assert_eq!(refusal, "EbAlreadyApplied");
}

/// An account that has registered again is listed by its pool and delegates to none; one that
/// delegates to a pool before it exists is listed by none.
fn two_kinds_of_delegators() -> World {
    let mut world = World::new(Era::Dijkstra);
    world.registered_pool();
    world.staker(false);
    let certs = &mut world.ledger.certs;
    for seed in [STAKER, OWNER, 0x31] {
        certs.reward_accounts.insert(id(seed), Lovelace(0));
        certs.delegations.insert(id(seed), key_hash(OPERATOR));
    }
    fund(&mut world.ledger, 0x31, staked(STAKER, 1_000));
    fund(&mut world.ledger, 0x32, staked(OWNER, 100));
    fund(&mut world.ledger, 0x33, staked(0x31, 10));
    let to = |pool| Certificate::StakeVoteDelegation {
        credential: key_cred(0x31),
        pool_hash: pool,
        drep: DRep::Abstain,
    };
    world.balanced = false;
    world.body().certificates = vec![
        Certificate::ConwayStakeRegistration {
            credential: key_cred(STAKER),
            deposit: Lovelace(KEY_DEPOSIT),
        },
        // `unDelegReDelegStakePool`: the old pool no longer lists it.
        to(key_hash(0x41)),
    ];
    world.finish();
    world.before_a_vote(None).unwrap_err();
    let tx = world.tx.clone();
    apply(&mut world.ledger, vec![tx]);
    world
}

/// The stake of a pool is that of the accounts that it lists (`mkStakePoolSnapShot`), and the
/// total that of all accounts that delegate (`sumAllActiveStake`).
#[test]
fn a_pool_has_the_stake_of_those_that_it_lists() {
    let mut world = two_kinds_of_delegators();
    // Registered again, and delegates to another pool: the first one lists it still.
    let mut second = pool();
    second.operator = key_hash(0x42);
    world.registered_as(&second);
    let delegate = Certificate::StakeDelegation {
        credential: key_cred(STAKER),
        pool_hash: second.operator,
    };
    let mut tx = world.tx.clone();
    tx.hash = Hash32::from_bytes([0xC1; 32]);
    tx.body = TransactionBody {
        certificates: vec![delegate],
        ..Default::default()
    };
    apply(&mut world.ledger, vec![tx]);

    let ledger = &mut world.ledger;
    let mut unusual = ledger.certs.unusual.clone();
    unusual.deposits = 0;
    ledger.recompute_snapshot_pool_stakes();
    next_epoch(ledger);
    let mark = ledger.epochs.snapshots.mark.as_ref().unwrap();
    let of = |seed| mark.pool_stake.get(&key_hash(seed)).map(|stake| stake.0);
    // STAKER's 1000 count for both, OWNER's 100 for the first.
    assert_eq!(of(OPERATOR), Some(1_100));
    assert_eq!(of(0x42), Some(1_000));
    assert_eq!(of(0x41), None);
    assert_eq!(mark.total_active_stake(), 1_110);
    assert_eq!(mark.pool_num_delegators[&key_hash(OPERATOR)], 2);
    assert_eq!(mark.pool_num_delegators[&key_hash(0x42)], 1);
    let owners = &mark.pool_self_delegated_owners;
    assert_eq!(owners[&key_hash(OPERATOR)], [key_hash(OWNER)]);
    assert_eq!(ledger.certs.unusual, unusual);

    // A new start does not change it.
    let stakes = mark.pool_stake.clone();
    ledger.recompute_snapshot_pool_stakes();
    let mark = ledger.epochs.snapshots.mark.as_ref().unwrap();
    assert_eq!(mark.pool_stake, stakes);
    let bytes = without_utxo(ledger);
    let read: LedgerStateSnapshot = bincode::deserialize(&bytes).unwrap();
    let read = LedgerState::from(read);
    assert_eq!(read.certs.unusual, unusual);
    let read = read.epochs.snapshots.mark.unwrap();
    assert_eq!(read.pool_stake, stakes);
    assert_eq!(read.total_active_stake(), 1_110);
}

fn next_epoch(ledger: &mut LedgerState) {
    let epoch = ledger.epoch.0 + 1;
    let block = first_block_of_next_epoch(ledger);
    ledger
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .unwrap();
    assert_eq!(ledger.epoch.0, epoch);
}

fn first_block_of_next_epoch(ledger: &mut LedgerState) -> Block {
    ledger.shelley_transition_epoch = 0;
    let era = ledger.era;
    let mut tx = World::new(era).tx;
    tx.body = Default::default();
    let mut block = block_of(vec![tx]);
    block.transactions.clear();
    let epoch = ledger.epoch.0 + 1;
    block.header.slot = SlotNo(epoch * ledger.epoch_length + 1);
    block.header.block_number.0 = ledger.tip.block_number.0 + 1;
    block.header.prev_hash = ledger.tip.point.hash().copied().unwrap_or(Hash32::ZERO);
    block.header.header_hash = Hash32::from_bytes([epoch as u8 + 1; 32]);
    block
}

/// The pool of a retirement for an epoch that is over never retires, and the announcement stays,
/// also where the boundary is applied again as a delta.
#[test]
fn a_retirement_in_the_past_stays() {
    let mut ledger = World::new(Era::Dijkstra).ledger;
    let retirements = [
        (key_hash(OPERATOR), EpochNo(0)),
        (key_hash(OWNER), EpochNo(1)),
    ];
    ledger.certs.pending_retirements.extend(retirements);
    let block = first_block_of_next_epoch(&mut ledger);
    let mut restored = ledger.clone();
    let delta = ledger
        .apply_block_with_delta(&block, BlockValidationMode::ApplyOnly)
        .unwrap();
    apply_delta_to_state(&mut restored, &delta);
    for ledger in [ledger, restored] {
        assert_eq!(ledger.epoch, EpochNo(1));
        let left: Vec<_> = ledger.certs.pending_retirements.into_iter().collect();
        assert_eq!(left, [(key_hash(OPERATOR), EpochNo(0))]);
    }
}

/// The stake of an account, of a pool and of a DRep are `Word64`s, and the total is an `Integer`.
/// The fees of an epoch are one too, and may be less than nothing.
#[test]
fn sums_go_past_their_ends_as_in_cardano_node() {
    let mut world = World::new(Era::Dijkstra);
    world.registered_pool();
    for seed in [STAKER, OWNER] {
        let certs = &mut world.ledger.certs;
        certs.reward_accounts.insert(id(seed), Lovelace(0));
        certs.delegations.insert(id(seed), key_hash(OPERATOR));
        let gov = Arc::make_mut(&mut world.ledger.gov.governance);
        gov.vote_delegations.insert(id(seed), DRep::Abstain);
    }
    fund(&mut world.ledger, 0x31, staked(STAKER, 1_000));
    world.phase_2_invalid();
    let returned = output(key_cred(PAYER), 12 * ADA);
    world.body().collateral_return = Some(returned);
    world.finish();
    let failing = world.tx.clone();
    let mut withdrawing = failing.clone();
    withdrawing.hash = Hash32::from_bytes([0xC1; 32]);
    withdrawing.is_valid = true;
    withdrawing.body = TransactionBody {
        withdrawals: BTreeMap::from([
            (account(STAKER, 1), Lovelace(3)),
            (account(OWNER, 1), Lovelace(5)),
        ]),
        ..Default::default()
    };
    apply(&mut world.ledger, vec![failing, withdrawing]);
    let ledger = &mut world.ledger;
    let fees = -2 * i128::from(ADA);
    assert_eq!(ledger.utxo.epoch_fees.0, fees);
    next_epoch(ledger);
    let snapshots = &ledger.epochs.snapshots;
    assert_eq!(snapshots.ss_fee.0, fees);
    let mark = snapshots.mark.as_ref().unwrap();
    // 1000 - 3 and -5, of which 992 is the sum modulo 2^64.
    assert_eq!(mark.pool_stake[&key_hash(OPERATOR)], Lovelace(992));
    let total = 992 + (1u128 << 64);
    assert_eq!(mark.total_active_stake(), total);
    let pulsing = ledger.gov.governance.pulsing_snapshot().unwrap();
    assert_eq!(pulsing.drep_abstain, 992);
    assert_eq!(pulsing.pool_distr.individual[&key_hash(OPERATOR)], 992);
    assert_eq!(pulsing.pool_distr.total, total);
    let (stake, of) =
        ledger.pool_distribution_for_slot(ledger.epoch_length * 2 + 1, &key_hash(OPERATOR));
    assert_eq!((stake, of), (992, total));

    // What the fees lack comes out of the expansion, and nothing is lost over the boundaries.
    let pots = |ledger: &LedgerState| {
        let accounts = ledger.certs.reward_accounts.values();
        let accounts = accounts.fold(0u64, |sum, balance| sum.wrapping_add(balance.0));
        let held = u128::from(ledger.epochs.reserves.0) + u128::from(ledger.epochs.treasury.0);
        (held as i128 + ledger.utxo.epoch_fees.0 + i128::from(accounts as i64)) as u64
    };
    let before = pots(ledger);
    let blocks = [(key_hash(OPERATOR), 5)].into();
    ledger.epochs.snapshots.bprev_blocks_by_pool = Arc::new(blocks);
    ledger.epochs.rupd_pulser_started = true;
    let reserves = ledger.epochs.reserves;
    next_epoch(ledger);
    assert!(
        ledger.epochs.reserves < reserves,
        "control: there was an expansion"
    );
    assert_eq!(ledger.utxo.epoch_fees, Lovelace(0));
    assert_eq!(pots(ledger), before);
}

/// POOLREAP ends the delegation of every account that the pool lists, to whatever pool it is, and
/// not that of one that it does not list (`Shelley/Rules/PoolReap.hs` L205-217).
#[test]
fn a_pool_that_retires_ends_the_delegations_of_those_that_it_lists() {
    let mut world = two_kinds_of_delegators();
    let mut second = pool();
    second.operator = key_hash(0x42);
    world.registered_as(&second);
    // The pool that 0x31 delegates to exists now. It starts with nobody.
    let mut third = pool();
    third.operator = key_hash(0x41);
    world.registered_as(&third);
    let ledger = &mut world.ledger;
    ledger.certs.delegations.insert(id(STAKER), key_hash(0x42));
    for seed in [OPERATOR, 0x41] {
        let retiring = &mut ledger.certs.pending_retirements;
        retiring.insert(key_hash(seed), EpochNo(ledger.epoch.0 + 1));
        ledger.certs.pool_deposits.insert(key_hash(seed), ADA);
    }
    next_epoch(ledger);
    let certs = &ledger.certs;
    assert_eq!(certs.pool_params.len(), 1);
    let left: Vec<_> = certs.delegations.iter().collect();
    assert_eq!(left, [(&id(0x31), &key_hash(0x41))]);
    // The second pool lists STAKER still.
    let listed: Vec<_> = certs.unusual.listed.iter().copied().collect();
    assert_eq!(listed, [(key_hash(0x42), id(STAKER))]);
    assert_eq!(certs.unusual.not_listed.len(), 1);
}

/// After a switch of fork the state comes from the deltas.
#[test]
fn a_delta_has_what_is_unusual() {
    let mut world = World::new(Era::Dijkstra);
    world.body().outputs.push(staked(STAKER, 70));
    world.finish();
    let first = world.tx.clone();
    let mut again = first.clone();
    again.witness_set.vkey_witnesses.clear();
    let mut world = two_kinds_of_delegators();
    world.ledger.certs.unusual = Default::default();
    let before = world.ledger.clone();
    let block = endorser_block(vec![first, again]);
    announce(&mut world.ledger, &block);
    let mut restored = before;
    restored.last_eb_announcement = world.ledger.last_eb_announcement;
    let (delta, after) = certifying_delta(world.ledger, block);
    apply_delta_to_state(&mut restored, &delta);
    assert!(!after.certs.unusual.is_empty());
    assert_eq!(restored.certs.unusual, after.certs.unusual);
    assert_eq!(
        restored.certs.stake_distribution.stake_map,
        after.certs.stake_distribution.stake_map
    );
    assert_eq!(stake(&restored, STAKER), Some(1_140));
    assert!(without_utxo(&restored) == without_utxo(&after));
}

/// An endorser block leaves amounts that no valid one does. A later block with a valid transaction
/// goes on with them as cardano-node does: an account is a `Word64`, the fees are an `Integer`.
#[test]
fn a_later_valid_transaction_goes_on_with_absurd_amounts() {
    let mut world = World::new(Era::Dijkstra);
    world.staker(false);
    let staker = key_cred(STAKER).to_typed_hash32();
    let accounts = &mut world.ledger.certs.reward_accounts;
    accounts.insert(staker, Lovelace(u64::MAX - 1));
    let deposits = &mut world.body().direct_deposits;
    deposits.insert(account(STAKER, 1), Lovelace(5));
    world.finish();
    world.block().unwrap();
    assert_eq!(world.balance(), Some(3));

    let mut world = World::new(Era::Dijkstra);
    world.phase_2_invalid();
    let more = txin(0xCC);
    for input in [world.tx.body.collateral[0].clone(), more.clone()] {
        let of_payer = output(key_cred(PAYER), u64::MAX);
        world.ledger.utxo.utxo_set.insert(input, of_payer);
    }
    world.body().collateral.push(more);
    world.finish();
    world.block().unwrap();
    assert_eq!(world.ledger.utxo.epoch_fees.0, 2 * i128::from(u64::MAX));
}

/// Two outputs whose stake adds up to 2^64 leave the credential without an entry, and an output
/// spent then is its new stake (`keepOrDeleteCompact`). So the order counts: first what a
/// transaction makes, then what it spends, by name.
#[test]
fn stake_is_subtracted_only_from_what_there_is() {
    const X: u64 = 50 * ADA;
    let mut world = certified("Value not conserved", |w| {
        w.balanced = false;
        let outputs = &mut w.body().outputs;
        outputs.extend([X, X.wrapping_neg()].map(|coin| staked(STAKER, coin)));
    });
    assert_eq!(stake(&world.ledger, STAKER), None);
    assert!(world.ledger.certs.unusual.is_empty());
    let (x, rest) = (made_by(&world.tx, 1), made_by(&world.tx, 2));

    // In another endorser block.
    let mut ledger = world.ledger.clone();
    let mut both = world.tx.clone();
    both.hash = Hash32::from_bytes([0xC1; 32]);
    both.body.inputs = vec![rest, x.clone()];
    both.body.outputs = vec![staked(STAKER, 7)];
    apply(&mut ledger, vec![both.clone()]);
    // 7 - X + X, which is no entry only without the 7.
    assert_eq!(stake(&ledger, STAKER), Some(7));

    // Without the 7, the first by name is the new stake, and the other is subtracted from it:
    // X - (2^64 - X). In the order of the list it would be -2X.
    both.body.outputs.clear();
    let mut ledger = world.ledger.clone();
    apply(&mut ledger, vec![both.clone()]);
    assert_eq!(stake(&ledger, STAKER), Some(2 * X), "endorser block");
    let mut ledger = world.ledger.clone();
    let block = block_of(vec![both]);
    ledger
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .unwrap();
    assert_eq!(stake(&ledger, STAKER), Some(2 * X), "ordinary block");

    // In an ordinary block, with something for the same credential, as an output or as what
    // comes back of the collateral.
    for is_valid in [true, false] {
        let mut next = World::new(Era::Dijkstra);
        let input = next.tx.body.inputs[0].clone();
        let funds = next.ledger.utxo.utxo_set.lookup(&input).unwrap();
        next.ledger = world.ledger.clone();
        // The endorser block has spent it.
        next.ledger.utxo.utxo_set.insert(input, funds);
        if is_valid {
            next.body().inputs = vec![x.clone()];
            next.body().outputs.push(staked(STAKER, 2 * ADA));
        } else {
            next.phase_2_invalid();
            next.body().collateral = vec![x.clone()];
            next.body().collateral_return = Some(staked(STAKER, 2 * ADA));
        }
        // `x` has the name of the other one.
        next.tx.hash = Hash32::from_bytes([0xC2; 32]);
        next.finish();
        next.block().unwrap();
        let left = (2 * ADA).wrapping_sub(X);
        assert_eq!(stake(&next.ledger, STAKER), Some(left), "{is_valid}");
        assert!(next.ledger.certs.unusual.is_empty());
    }

    // And without.
    let mut next = World::new(Era::Dijkstra);
    std::mem::swap(&mut next.ledger, &mut world.ledger);
    next.body().inputs = vec![x];
    next.finish();
    let mut restored = next.ledger.clone();
    let block = block_of(vec![next.tx.clone()]);
    let mode = BlockValidationMode::ValidateAll;
    let delta = next.ledger.apply_block_with_delta(&block, mode).unwrap();
    assert_eq!(stake(&next.ledger, STAKER), Some(X));
    // Another order of the same changes.
    apply_delta_to_state(&mut restored, &delta);
    assert_eq!(stake(&restored, STAKER), Some(X));
    assert_eq!(restored.certs.unusual, next.ledger.certs.unusual);
    // And the start, which adds up the outputs.
    next.ledger.rebuild_stake_distribution();
    assert_eq!(stake(&next.ledger, STAKER), Some(X));
}

#[derive(Debug)]
struct Source(EndorserBlock);

impl EndorserBlockSource for Source {
    fn endorser_block(&self, _: LeiosPoint) -> Result<Option<EndorserBlock>, String> {
        Ok(Some(self.0.clone()))
    }
}

/// A block that certifies `endorser_block`, on a ledger that announces it.
fn certifying_delta(
    mut ledger: LedgerState,
    endorser_block: EndorserBlock,
) -> (LedgerDelta, LedgerState) {
    ledger.set_endorser_blocks(Arc::new(Source(endorser_block)));
    let mut block = block_of(vec![World::new(Era::Dijkstra).tx]);
    block.transactions.clear();
    block.header.slot = SlotNo(20);
    block.header.leios = Some(Box::new(LeiosHeaderFields {
        body_cbor: vec![],
        contains_leios_cert: true,
        eb_announcement: None,
    }));
    block.dijkstra = Some(Box::new(DijkstraBlockCerts {
        leios: Some(LeiosCert {
            signers: vec![],
            signature: vec![],
        }),
        peras: None,
    }));
    let delta = ledger
        .apply_block_with_delta(&block, BlockValidationMode::ApplyOnly)
        .unwrap();
    (delta, ledger)
}
