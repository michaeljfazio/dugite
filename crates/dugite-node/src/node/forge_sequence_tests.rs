//! A forged block's txs are judged in order, each against the ledger state the ones before it
//! leave: `computeSnapshot` = `reapplyTxs` over the ticked state (ouroboros-consensus
//! `Mempool/Impl/Common.hs`), which threads the WHOLE ledger state, not the UTxO alone.
//!
//! Every pair here is two txs that are each valid at the tip and spend different inputs, so a
//! peer can put both in the pool, but the second is not valid after the first. Both go through
//! the node's own admission, then the production selection, and the forged block must apply
//! under the node's own ledger (#1702).

use std::collections::BTreeMap;

use dugite_ledger::state::DRepRegistration;
use dugite_ledger::LedgerState;
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::EpochNo;
use dugite_primitives::transaction::*;
use dugite_primitives::value::Lovelace;

use super::forge_snapshot::tests::{forge_and_apply, with_tip_in_epoch_4};
use super::mempool_capacity_tests::{fixture, ledger_with_funds, params, sk, CONWAY};
use super::mempool_capacity_tests::{key_address, output, txin, FUND};

type Key = dugite_crypto::keys::PaymentSigningKey;

const FEE: u64 = 1_000_000;
const DEPOSIT: u64 = 2_000_000;
const REWARD: u64 = 5_000_000;

fn other_key() -> Key {
    Key::from_bytes(&[8u8; 32]).unwrap()
}

fn cred(key: &Key) -> Credential {
    Credential::VerificationKey(key.verification_key().hash())
}

/// The testnet reward account of `key`.
fn account(key: &Key) -> Vec<u8> {
    let mut a = vec![0xE0];
    a.extend_from_slice(key.verification_key().hash().as_bytes());
    a
}

fn small_deposits(pv: u64) -> ProtocolParameters {
    let mut p = params();
    p.protocol_version_major = pv;
    p.key_deposit = Lovelace(DEPOSIT);
    p.pool_deposit = Lovelace(DEPOSIT);
    p.drep_deposit = Lovelace(DEPOSIT);
    p.gov_action_deposit = Lovelace(DEPOSIT);
    p
}

/// Register the fixture key as a stake account holding `reward`, its vote delegated.
fn register_account(ls: &mut LedgerState, reward: u64) {
    let c = cred(&sk()).to_typed_hash32();
    ls.certs.reward_accounts.insert(c, Lovelace(reward));
    ls.certs.stake_key_deposits.insert(c, DEPOSIT);
    ls.certs.total_stake_key_deposits += DEPOSIT;
    std::sync::Arc::make_mut(&mut ls.gov.governance)
        .vote_delegations
        .insert(c, DRep::Abstain);
}

fn register_drep(ls: &mut LedgerState) {
    let credential = cred(&sk());
    std::sync::Arc::make_mut(&mut ls.gov.governance)
        .dreps
        .insert(
            credential.to_typed_hash32(),
            DRepRegistration {
                credential,
                deposit: Lovelace(DEPOSIT),
                anchor: None,
                registered_epoch: EpochNo(1),
                drep_expiry: EpochNo(100),
                active: true,
                delegs: Default::default(),
            },
        );
}

fn anchor() -> Anchor {
    Anchor {
        url: "https://example.com".into(),
        data_hash: Hash32::from_bytes([0x11; 32]),
    }
}

fn info_proposal() -> ProposalProcedure {
    ProposalProcedure {
        deposit: Lovelace(DEPOSIT),
        return_addr: account(&sk()),
        gov_action: GovAction::InfoAction,
        anchor: anchor(),
    }
}

fn live_proposal_id() -> GovActionId {
    GovActionId {
        transaction_id: Hash32::from_bytes([0x99; 32]),
        action_index: 0,
    }
}

fn add_live_proposal(ls: &mut LedgerState) {
    std::sync::Arc::make_mut(&mut ls.gov.governance)
        .proposals
        .insert(
            live_proposal_id(),
            dugite_ledger::state::ProposalState {
                procedure: info_proposal(),
                proposed_epoch: EpochNo(3),
                expires_epoch: EpochNo(100),
                yes_votes: 0,
                no_votes: 0,
                abstain_votes: 0,
                submission_index: 0,
            },
        );
}

/// The `i`-th funding input spent to one output, paying [`FEE`], with `edit` applied and `delta`
/// lovelace more (refund, withdrawal) or less (deposit) on the output; signed by `keys`.
fn tx_bytes(i: u32, delta: i64, keys: &[Key], edit: impl FnOnce(&mut TransactionBody)) -> Vec<u8> {
    let value = (FUND - FEE).checked_add_signed(delta).unwrap();
    let mut body = TransactionBody {
        inputs: vec![txin(i, 0x10)],
        outputs: vec![output(
            key_address(),
            dugite_primitives::value::Value::lovelace(value),
        )],
        fee: Lovelace(FEE),
        ..Default::default()
    };
    edit(&mut body);
    let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
    tx.era = Era::Conway;
    tx.body = body;
    tx.is_valid = true;
    let id = dugite_serialization::decode_transaction(
        CONWAY,
        &dugite_serialization::encode_transaction(&tx),
    )
    .expect("decode")
    .hash;
    tx.witness_set.vkey_witnesses = keys
        .iter()
        .map(|k| VKeyWitness {
            vkey: k.verification_key().to_bytes().to_vec(),
            signature: k.sign(id.as_bytes()),
        })
        .collect();
    dugite_serialization::encode_transaction(&tx)
}

fn certs(cs: Vec<Certificate>) -> impl FnOnce(&mut TransactionBody) {
    move |b| b.certificates = cs
}

/// Admit `first` and `second` as a client would, forge, and require the node's own ledger to
/// apply the block. The block holds `first` alone, and the pool still holds both.
fn only_the_first_is_forged(mut ls: LedgerState, first: Vec<u8>, second: Vec<u8>) {
    let slot = with_tip_in_epoch_4(&mut ls);
    let f = fixture(ls);
    let first = f.submit_n2c(&first).expect("the first is valid at the tip");
    let second = f
        .submit_n2c(&second)
        .expect("the second is valid at the tip");
    assert_eq!(f.mempool.tx_hashes_ordered(), vec![first, second]);
    let ls = f.validator.ledger.blocking_read();
    let (forged, verdict) = forge_and_apply(&f.mempool, &ls, slot);
    verdict.expect("the node's own ledger applies the block it forged");
    assert_eq!(
        forged,
        vec![first],
        "the second does not apply after the first"
    );
    assert_eq!(f.mempool.len(), 2, "selection does not evict");
}

fn ledger(pv: u64) -> LedgerState {
    ledger_with_funds(3, 0, 0, &small_deposits(pv))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_full_withdrawals_from_one_account() {
    tokio::task::block_in_place(|| {
        let mut ls = ledger(10);
        register_account(&mut ls, REWARD);
        let withdraw = |b: &mut TransactionBody| {
            b.withdrawals = BTreeMap::from([(account(&sk()), Lovelace(REWARD))]);
        };
        only_the_first_is_forged(
            ls,
            tx_bytes(0, REWARD as i64, &[sk()], withdraw),
            tx_bytes(1, REWARD as i64, &[sk()], withdraw),
        );
    })
}

/// One certificate, in two txs: valid once.
fn the_same_certificate_twice(ls: LedgerState, delta: i64, cert: Certificate) {
    only_the_first_is_forged(
        ls,
        tx_bytes(0, delta, &[sk()], certs(vec![cert.clone()])),
        tx_bytes(1, delta, &[sk()], certs(vec![cert])),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_deregistrations_of_one_stake_key() {
    tokio::task::block_in_place(|| {
        let mut ls = ledger(10);
        register_account(&mut ls, 0);
        let cert = Certificate::ConwayStakeDeregistration {
            credential: cred(&sk()),
            refund: Lovelace(DEPOSIT),
        };
        the_same_certificate_twice(ls, DEPOSIT as i64, cert);
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_registrations_of_one_stake_key() {
    tokio::task::block_in_place(|| {
        let cert = Certificate::ConwayStakeRegistration {
            credential: cred(&sk()),
            deposit: Lovelace(DEPOSIT),
        };
        the_same_certificate_twice(ledger(10), -(DEPOSIT as i64), cert);
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_registrations_of_one_drep() {
    tokio::task::block_in_place(|| {
        let cert = Certificate::RegDRep {
            credential: cred(&sk()),
            deposit: Lovelace(DEPOSIT),
            anchor: None,
        };
        the_same_certificate_twice(ledger(10), -(DEPOSIT as i64), cert);
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_deregistrations_of_one_drep() {
    tokio::task::block_in_place(|| {
        let mut ls = ledger(10);
        register_drep(&mut ls);
        let cert = Certificate::UnregDRep {
            credential: cred(&sk()),
            refund: Lovelace(DEPOSIT),
        };
        the_same_certificate_twice(ls, DEPOSIT as i64, cert);
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_vote_by_a_drep_an_earlier_tx_deregisters() {
    tokio::task::block_in_place(|| {
        let mut ls = ledger(10);
        register_drep(&mut ls);
        add_live_proposal(&mut ls);
        let unreg = Certificate::UnregDRep {
            credential: cred(&sk()),
            refund: Lovelace(DEPOSIT),
        };
        only_the_first_is_forged(
            ls,
            tx_bytes(0, DEPOSIT as i64, &[sk()], certs(vec![unreg])),
            tx_bytes(1, 0, &[sk()], |b| {
                b.voting_procedures.insert(
                    Voter::DRep(cred(&sk())),
                    BTreeMap::from([(
                        live_proposal_id(),
                        VotingProcedure {
                            vote: Vote::Yes,
                            anchor: None,
                        },
                    )]),
                );
            }),
        );
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_proposal_refunding_an_account_an_earlier_tx_deregisters() {
    tokio::task::block_in_place(|| {
        let mut ls = ledger(10);
        register_account(&mut ls, 0);
        let dereg = Certificate::ConwayStakeDeregistration {
            credential: cred(&sk()),
            refund: Lovelace(DEPOSIT),
        };
        only_the_first_is_forged(
            ls,
            tx_bytes(0, DEPOSIT as i64, &[sk()], certs(vec![dereg])),
            tx_bytes(1, -(DEPOSIT as i64), &[sk()], |b| {
                b.proposal_procedures = vec![info_proposal()];
            }),
        );
    })
}

/// From protocol version 11 a VRF key belongs to one pool (`VRFKeyHashAlreadyRegistered`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_pools_registering_one_vrf_key() {
    tokio::task::block_in_place(|| {
        let ls = ledger(11);
        let pool = |operator: &Key| {
            Certificate::PoolRegistration(PoolParams {
                operator: operator.verification_key().hash(),
                vrf_keyhash: Hash32::from_bytes([0x77; 32]),
                pledge: Lovelace(0),
                cost: Lovelace(1_000_000_000),
                margin: Rational {
                    numerator: 1,
                    denominator: 10,
                },
                reward_account: account(&sk()),
                pool_owners: vec![sk().verification_key().hash()],
                relays: vec![],
                pool_metadata: None,
            })
        };
        let delta = -(DEPOSIT as i64);
        only_the_first_is_forged(
            ls,
            tx_bytes(0, delta, &[sk()], certs(vec![pool(&sk())])),
            tx_bytes(
                1,
                delta,
                &[sk(), other_key()],
                certs(vec![pool(&other_key())]),
            ),
        );
    })
}

/// The other direction: a tx that is valid only AFTER an earlier one. Haskell admits and forges
/// the pair (an account is emptied, then deregistered). dugite's admission still judges the
/// second against the tip alone, so it is put in the pool directly here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deregistration_after_the_withdrawal_that_empties_the_account_is_forged() {
    let mut ls = ledger(10);
    register_account(&mut ls, REWARD);
    let slot = with_tip_in_epoch_4(&mut ls);
    let pool = dugite_mempool::Mempool::new(dugite_mempool::MempoolConfig::default());
    let withdraw = tx_bytes(0, REWARD as i64, &[sk()], |b| {
        b.withdrawals = BTreeMap::from([(account(&sk()), Lovelace(REWARD))]);
    });
    let dereg = Certificate::ConwayStakeDeregistration {
        credential: cred(&sk()),
        refund: Lovelace(DEPOSIT),
    };
    let dereg = tx_bytes(1, DEPOSIT as i64, &[sk()], certs(vec![dereg]));
    let mut hashes = vec![];
    for bytes in [withdraw, dereg] {
        let tx = dugite_serialization::decode_transaction(CONWAY, &bytes).unwrap();
        hashes.push(tx.hash);
        pool.add_tx(tx.hash, tx, bytes.len()).expect("pooled");
    }
    let (forged, verdict) = forge_and_apply(&pool, &ls, slot);
    verdict.expect("the node's own ledger applies the block it forged");
    assert_eq!(forged, hashes, "the second applies after the first");
}
