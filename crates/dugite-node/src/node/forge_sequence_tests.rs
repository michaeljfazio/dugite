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

use super::era_tag_tests::{Harness, EPOCH_LENGTH};
use super::forge_snapshot::tests::{block_on, forge_and_apply, with_tip_in_epoch_4};
use super::mempool_capacity_tests::{fixture, ledger_with_funds, params, sk, CONWAY};
use super::mempool_capacity_tests::{key_address, output, txin, FUND};

type Key = dugite_crypto::keys::PaymentSigningKey;

const FEE: u64 = 1_000_000;
const DEPOSIT: u64 = 2_000_000;
const REWARD: u64 = 5_000_000;

pub(super) fn other_key() -> Key {
    Key::from_bytes(&[8u8; 32]).unwrap()
}

pub(super) fn cred(key: &Key) -> Credential {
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

pub(super) fn register_drep(ls: &mut LedgerState) {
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
    signed_bytes(tx, keys)
}

/// The wire bytes of `tx`, signed by `keys`.
fn signed_bytes(mut tx: Transaction, keys: &[Key]) -> Vec<u8> {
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

/// The payment of [`tx_bytes`] with a metadatum.
fn metadata_tx_bytes(i: u32) -> Vec<u8> {
    let decode = |bytes: &[u8]| dugite_serialization::decode_transaction(CONWAY, bytes).unwrap();
    let mut tx = decode(&tx_bytes(i, 0, &[], |_| {}));
    // Encoded from the fields from here on.
    (tx.raw_cbor, tx.raw_body_cbor, tx.raw_witness_cbor) = (None, None, None);
    tx.auxiliary_data = Some(AuxiliaryData {
        metadata: [(1, TransactionMetadatum::Int(1))].into(),
        native_scripts: vec![],
        plutus_v1_scripts: vec![],
        plutus_v2_scripts: vec![],
        plutus_v3_scripts: vec![],
        plutus_v4_scripts: Vec::new(),
        raw_cbor: None,
    });
    let on_wire = decode(&dugite_serialization::encode_transaction(&tx));
    let metadata = on_wire.auxiliary_data.unwrap().raw_cbor.unwrap();
    tx.body.auxiliary_data_hash = Some(dugite_primitives::hash::blake2b_256(&metadata));
    signed_bytes(tx, &[sk()])
}

fn certs(cs: Vec<Certificate>) -> impl FnOnce(&mut TransactionBody) {
    move |b| b.certificates = cs
}

/// `first` and `second` are each valid at the tip. Once `first` is pooled, admission refuses
/// `second`. With both in the pool all the same, forge, and require the node's own ledger to
/// apply the block. The block holds `first` alone, and the pool still holds both.
fn only_the_first_is_forged(mut ls: LedgerState, first: Vec<u8>, second: Vec<u8>) {
    let slot = with_tip_in_epoch_4(&mut ls);
    let f = fixture(ls);
    let judge = |bytes| {
        dugite_network::TxValidator::validate_tx(&f.validator, CONWAY, bytes).map_err(Box::new)
    };
    judge(&second).expect("the second is valid at the tip");
    let first = f.submit_n2c(&first).expect("the first is valid at the tip");
    judge(&second).expect_err("the second is not valid after the first");
    let second = {
        let tx = dugite_serialization::decode_transaction(CONWAY, &second).expect("decodes");
        let hash = tx.hash;
        f.mempool.add_tx(hash, tx, second.len()).expect("pooled");
        hash
    };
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

pub(super) fn pool_registration(operator: &Key, vrf: u8) -> Certificate {
    Certificate::PoolRegistration(PoolParams {
        operator: operator.verification_key().hash(),
        vrf_keyhash: Hash32::from_bytes([vrf; 32]),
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
        bls_key: None,
    })
}

/// From protocol version 11 a VRF key belongs to one pool (`VRFKeyHashAlreadyRegistered`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_pools_registering_one_vrf_key() {
    tokio::task::block_in_place(|| {
        let ls = ledger(11);
        let pool = |operator: &Key| pool_registration(operator, 0x77);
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

/// Put `txs` in the pool (each is valid only after the ones before it, which admission refuses:
/// it judges against the tip alone) and forge: the block holds all of them. The judge is block
/// application, which accepts them in this order and refuses each without the one before it.
fn all_are_forged(mut ls: LedgerState, txs: Vec<Vec<u8>>) {
    let slot = with_tip_in_epoch_4(&mut ls);
    let pool = dugite_mempool::Mempool::new(dugite_mempool::MempoolConfig::default());
    let txs: Vec<Transaction> = txs
        .iter()
        .map(|bytes| {
            let tx = dugite_serialization::decode_transaction(CONWAY, bytes).unwrap();
            pool.add_tx(tx.hash, tx.clone(), bytes.len())
                .expect("pooled");
            tx
        })
        .collect();
    let applies = |txs: Vec<Transaction>| {
        let mode = dugite_ledger::state::BlockValidationMode::ValidateAll;
        ls.clone().apply_block(&block_on(&ls, slot, txs), mode)
    };
    applies(txs.clone()).expect("block application accepts them in order");
    for skipped in 0..txs.len() - 1 {
        let mut rest = txs.clone();
        rest.remove(skipped);
        assert!(applies(rest).is_err(), "tx {skipped} is needed");
    }
    let (forged, verdict) = forge_and_apply(&pool, &ls, slot);
    verdict.expect("the node's own ledger applies the block it forged");
    let all: Vec<Hash32> = txs.iter().map(|tx| tx.hash).collect();
    assert_eq!(forged, all);
}

const LESS_DEPOSIT: i64 = -(DEPOSIT as i64);

fn withdrawal(b: &mut TransactionBody) {
    b.withdrawals = BTreeMap::from([(account(&sk()), Lovelace(REWARD))]);
}

/// The pools an earlier tx registered.
#[test]
fn a_delegation_to_a_pool_registered_before_it_is_forged() {
    let mut ls = ledger(10);
    register_account(&mut ls, 0);
    let delegation = Certificate::StakeDelegation {
        credential: cred(&sk()),
        pool_hash: other_key().verification_key().hash(),
    };
    let registration = pool_registration(&other_key(), 0x71);
    let keys = [sk(), other_key()];
    all_are_forged(
        ls,
        vec![
            tx_bytes(0, LESS_DEPOSIT, &keys, certs(vec![registration])),
            tx_bytes(1, 0, &[sk()], certs(vec![delegation])),
        ],
    );
}

/// The parameters an earlier tx queued for a pool: a second re-registration frees the VRF key the
/// first one claimed (`updateFutureVRFKeyHash`), so another pool can take it.
#[test]
fn a_pool_taking_the_vrf_key_a_re_registration_gave_up_is_forged() {
    let third = Key::from_bytes(&[9u8; 32]).unwrap();
    let mut ls = ledger_with_funds(4, 0, 0, &small_deposits(11));
    register_account(&mut ls, 0);
    // The pool exists at the tip, with VRF key 0x70 and a first re-registration to 0x71 pending.
    let slot = with_tip_in_epoch_4(&mut ls);
    let keys = [sk(), other_key()];
    let setup = [0x70, 0x71].map(|vrf| {
        let delta = if vrf == 0x70 { LESS_DEPOSIT } else { 0 };
        let i = u32::from(vrf - 0x70);
        let certificate = pool_registration(&other_key(), vrf);
        let bytes = tx_bytes(i, delta, &keys, certs(vec![certificate]));
        dugite_serialization::decode_transaction(CONWAY, &bytes).unwrap()
    });
    let block = block_on(&ls, slot - 1, setup.to_vec());
    ls.apply_block(
        &block,
        dugite_ledger::state::BlockValidationMode::ValidateAll,
    )
    .expect("the pool is set up");
    let again = pool_registration(&other_key(), 0x72);
    let taker = pool_registration(&third, 0x71);
    all_are_forged(
        ls,
        vec![
            tx_bytes(2, 0, &keys, certs(vec![again])),
            tx_bytes(3, LESS_DEPOSIT, &[sk(), third], certs(vec![taker])),
        ],
    );
}

/// As above with nothing pending at the tip: the claim that is given up is itself an earlier
/// tx's, so it is only in the queued parameters that tx left.
#[test]
fn a_pool_taking_a_vrf_key_claimed_and_given_up_in_the_block_is_forged() {
    let third = Key::from_bytes(&[9u8; 32]).unwrap();
    let mut ls = ledger_with_funds(4, 0, 0, &small_deposits(11));
    register_account(&mut ls, 0);
    let slot = with_tip_in_epoch_4(&mut ls);
    let pool = dugite_mempool::Mempool::new(dugite_mempool::MempoolConfig::default());
    let keys = [sk(), other_key()];
    let steps = [
        (other_key(), 0x70, LESS_DEPOSIT),
        (other_key(), 0x71, 0),
        (other_key(), 0x72, 0),
        (third.clone(), 0x71, LESS_DEPOSIT),
    ];
    let mut hashes = Vec::new();
    for (i, (operator, vrf, delta)) in steps.into_iter().enumerate() {
        let signers = if i == 3 {
            [sk(), third.clone()]
        } else {
            keys.clone()
        };
        let certificate = pool_registration(&operator, vrf);
        let bytes = tx_bytes(i as u32, delta, &signers, certs(vec![certificate]));
        let tx = dugite_serialization::decode_transaction(CONWAY, &bytes).unwrap();
        hashes.push(tx.hash);
        pool.add_tx(tx.hash, tx, bytes.len()).expect("pooled");
    }
    let (forged, verdict) = forge_and_apply(&pool, &ls, slot);
    verdict.expect("the node's own ledger applies the block it forged");
    assert_eq!(forged, hashes);
}

/// A DRep that leaves takes its delegators' DRep delegations with it, and from protocol version
/// 10 an account without one cannot withdraw.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_withdrawal_from_an_account_whose_drep_an_earlier_tx_deregisters() {
    tokio::task::block_in_place(|| {
        let mut ls = ledger(10);
        register_account(&mut ls, REWARD);
        register_drep(&mut ls);
        let key = cred(&sk()).to_typed_hash32();
        let gov = std::sync::Arc::make_mut(&mut ls.gov.governance);
        gov.vote_delegations.insert(key, DRep::KeyHash(key));
        gov.dreps.get_mut(&key).unwrap().delegs.insert(key);
        let leave = Certificate::UnregDRep {
            credential: cred(&sk()),
            refund: Lovelace(DEPOSIT),
        };
        only_the_first_is_forged(
            ls,
            tx_bytes(0, DEPOSIT as i64, &[sk()], certs(vec![leave])),
            tx_bytes(1, REWARD as i64, &[sk()], withdrawal),
        );
    })
}

/// The same rule the other way: the account delegates its vote, then withdraws.
#[test]
fn a_withdrawal_after_the_vote_delegation_it_needs_is_forged() {
    let mut ls = ledger(10);
    register_account(&mut ls, REWARD);
    std::sync::Arc::make_mut(&mut ls.gov.governance)
        .vote_delegations
        .remove(&cred(&sk()).to_typed_hash32());
    let delegation = Certificate::VoteDelegation {
        credential: cred(&sk()),
        drep: DRep::Abstain,
    };
    all_are_forged(
        ls,
        vec![
            tx_bytes(0, 0, &[sk()], certs(vec![delegation])),
            tx_bytes(1, REWARD as i64, &[sk()], withdrawal),
        ],
    );
}

/// The fixture key is the committee's one member.
fn seat_committee(ls: &mut LedgerState) {
    std::sync::Arc::make_mut(&mut ls.gov.governance)
        .committee_expiration
        .insert(cred(&sk()).to_typed_hash32(), EpochNo(100));
}

fn authorize_other_key() -> Certificate {
    Certificate::CommitteeHotAuth {
        cold_credential: cred(&sk()),
        hot_credential: cred(&other_key()),
    }
}

#[test]
fn a_vote_by_the_hot_key_an_earlier_tx_authorizes_is_forged() {
    let mut ls = ledger(10);
    seat_committee(&mut ls);
    add_live_proposal(&mut ls);
    let vote = |b: &mut TransactionBody| {
        let yes = VotingProcedure {
            vote: Vote::Yes,
            anchor: None,
        };
        b.voting_procedures.insert(
            Voter::ConstitutionalCommittee(cred(&other_key())),
            BTreeMap::from([(live_proposal_id(), yes)]),
        );
    };
    all_are_forged(
        ls,
        vec![
            tx_bytes(0, 0, &[sk()], certs(vec![authorize_other_key()])),
            tx_bytes(1, 0, &[sk(), other_key()], vote),
        ],
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hot_key_for_a_committee_member_an_earlier_tx_resigns() {
    tokio::task::block_in_place(|| {
        let mut ls = ledger(10);
        seat_committee(&mut ls);
        let resign = Certificate::CommitteeColdResign {
            cold_credential: cred(&sk()),
            anchor: None,
        };
        only_the_first_is_forged(
            ls,
            tx_bytes(0, 0, &[sk()], certs(vec![resign])),
            tx_bytes(1, 0, &[sk()], certs(vec![authorize_other_key()])),
        );
    })
}

/// A node that forges, its ledger holding two funding inputs and a rewarded account, and its
/// pool `txs`. Returns it with its tip.
async fn forging_node(txs: &[Vec<u8>]) -> (Harness, (u64, Hash32)) {
    ready_to_forge(Harness::new(10).await, 2, txs).await
}

/// `h`, forging, its ledger holding `inputs` funding inputs and a rewarded account, and its pool
/// `txs`. Returns it with its tip.
async fn ready_to_forge(mut h: Harness, inputs: u32, txs: &[Vec<u8>]) -> (Harness, (u64, Hash32)) {
    let tip = h.bootstrap(Era::Conway, 10).await;
    h.enable_forging().await;
    {
        let mut ls = h.node.ledger_state.write().await;
        for i in 0..inputs {
            let value = dugite_primitives::value::Value::lovelace(FUND);
            let funds = output(key_address(), value);
            ls.utxo.utxo_set.insert(txin(i, 0x10), funds);
        }
        register_account(&mut ls, REWARD);
    }
    for bytes in txs {
        let tx = dugite_serialization::decode_transaction(CONWAY, bytes).unwrap();
        h.node
            .mempool
            .add_tx(tx.hash, tx, bytes.len())
            .expect("pooled");
    }
    (h, tip)
}

/// Forge at each of `slots` until the node's tip moves off `tip`: the new tip's slot, hash and txs.
async fn forge_next(
    h: &mut Harness,
    slots: std::ops::Range<u64>,
    tip: (u64, Hash32),
) -> (u64, Hash32, Vec<Hash32>) {
    for slot in slots {
        h.node
            .try_forge_block_at(dugite_primitives::time::SlotNo(slot))
            .await;
        let now = h.ledger_tip_point().await;
        let hash = *now.hash().unwrap();
        if hash != tip.1 {
            let cbor = h.node.chain_db.read().await.get_block(&hash).unwrap();
            let block = h.decode(&cbor.expect("stored")).unwrap();
            let txs = block.transactions.iter().map(|tx| tx.hash).collect();
            return (slot, hash, txs);
        }
    }
    panic!("no forged block was adopted");
}

/// The node's own forge step, from the leader check to the ledger's verdict: of two withdrawals
/// of one balance the block holds the first, and the node adopts it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_node_forges_and_adopts_one_of_two_conflicting_withdrawals() {
    let txs = [0, 1].map(|i| tx_bytes(i, REWARD as i64, &[sk()], withdrawal));
    let (mut h, tip) = forging_node(&txs).await;
    let first = dugite_serialization::decode_transaction(CONWAY, &txs[0]).unwrap();
    let (_, _, forged) = forge_next(&mut h, tip.0 + 1..EPOCH_LENGTH - 1, tip).await;
    assert_eq!(forged, vec![first.hash]);
}

/// A block that is full of small txs is one the node adopts. The framing of the body counts too:
/// the entry of a tx in the map of metadata has a key of 3 bytes from index 256 on, so the body
/// is larger than the sum of the txs on the wire.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_block_full_of_txs_with_metadata_is_within_its_size() {
    let txs: Vec<_> = (0..460).map(metadata_tx_bytes).collect();
    // On the wire, 450 of them are exactly as large as a block body may be.
    let limit: usize = txs[..450].iter().map(Vec::len).sum();
    let mut h = Harness::new_with_genesis(10, 40, Default::default(), |genesis| {
        let from = "\"maxBlockBodySize\": 90112";
        assert!(genesis.contains(from));
        genesis.replace(from, &format!("\"maxBlockBodySize\": {limit}"))
    })
    .await;
    // The harness node's own pool holds 100 txs.
    h.node.mempool = std::sync::Arc::new(dugite_mempool::Mempool::new(Default::default()));
    h.node.pool_sync = h.node.pool_sync.of_pool(h.node.mempool.clone());
    let (mut h, tip) = ready_to_forge(h, 460, &txs).await;
    let ids = h.node.mempool.tx_hashes_ordered();
    assert_eq!(ids.len(), 460);

    let (_, hash, forged) = forge_next(&mut h, tip.0 + 1..EPOCH_LENGTH - 1, tip).await;

    let count = forged.len();
    assert!(count > 300, "{count}");
    assert_eq!(forged, ids[..count]);
    // The measure of each is `sizeTxF` (without the `isValid` byte) + 4, that of the block 1024
    // less than its limit. One more does not fit.
    let measure = |n: usize| txs[..n].iter().map(|tx| tx.len() + 3).sum::<usize>();
    assert!(measure(count) <= limit - 1024 && measure(count + 1) > limit - 1024);
    let cbor = h.node.chain_db.read().await.get_block(&hash).unwrap();
    let block = h.decode(&cbor.expect("stored")).unwrap();
    assert!(block.header.body_size <= limit as u64);
}

/// Only the measure of a block limits it, not a number of txs: all of 600 small ones go in when
/// they fit, and the node adopts the block.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_block_takes_every_small_tx_that_fits_its_size() {
    const COUNT: u32 = 600;
    let txs: Vec<_> = (0..COUNT)
        .map(|i| tx_bytes(i, 0, &[sk()], |_| {}))
        .collect();
    let mut h = Harness::new_with_genesis(10, 40, Default::default(), |genesis| {
        let (from, to) = (
            "\"maxBlockBodySize\": 90112",
            "\"maxBlockBodySize\": 200000",
        );
        assert!(genesis.contains(from));
        genesis.replace(from, to)
    })
    .await;
    // The harness node's own pool holds 100 txs.
    h.node.mempool = std::sync::Arc::new(dugite_mempool::Mempool::new(Default::default()));
    h.node.pool_sync = h.node.pool_sync.of_pool(h.node.mempool.clone());
    let (mut h, tip) = ready_to_forge(h, COUNT, &txs).await;
    let ids = h.node.mempool.tx_hashes_ordered();
    assert_eq!(ids.len(), COUNT as usize);

    let start = std::time::Instant::now();
    let (_, _, forged) = forge_next(&mut h, tip.0 + 1..EPOCH_LENGTH - 1, tip).await;
    println!("{COUNT} txs forged and adopted in {:?}", start.elapsed());

    assert_eq!(forged, ids);
    assert!(h.node.mempool.is_empty());
}

/// The epoch change pays the fixture account.
fn pay_at_the_boundary(ls: &mut LedgerState) {
    ls.epochs.pending_reward_update = Some(dugite_ledger::state::PendingRewardUpdate {
        rewards: [(cred(&sk()).to_typed_hash32(), Lovelace(REWARD))].into(),
        ..Default::default()
    });
}

/// Block application makes the epoch change before it judges the block's txs. A withdrawal of the
/// whole balance is valid at the tip and not after its account is paid, so the first block of the
/// epoch is forged without it, and applies. A payment is in it, and so is a withdrawal of what the
/// account has after the change, which the mempool refuses before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_block_of_an_epoch_takes_no_tx_the_epoch_change_invalidates() {
    tokio::task::block_in_place(|| {
        let mut ls = ledger(10);
        register_account(&mut ls, REWARD);
        pay_at_the_boundary(&mut ls);
        with_tip_in_epoch_4(&mut ls);
        let boundary = ls.first_slot_of_epoch(5);
        ls.tip.point = dugite_primitives::block::Point::Specific(
            dugite_primitives::time::SlotNo(boundary - 2),
            *ls.tip.point.hash().unwrap(),
        );
        let f = fixture(ls);
        let withdraw = tx_bytes(0, REWARD as i64, &[sk()], withdrawal);
        let withdraw = f.submit_n2c(&withdraw).expect("valid at the tip");
        let all_then = tx_bytes(1, 2 * REWARD as i64, &[sk()], |b| {
            withdrawal(b);
            b.withdrawals.values_mut().for_each(|all| all.0 *= 2);
        });
        f.submit_n2c(&all_then).expect_err("not valid at the tip");
        let decoded = dugite_serialization::decode_transaction(CONWAY, &all_then).unwrap();
        let all_then = decoded.hash;
        let pooled = f.mempool.add_tx(all_then, decoded, 300);
        pooled.expect("pooled all the same");
        let payment = tx_bytes(2, 0, &[sk()], |_| {});
        let payment = f.submit_n2c(&payment).expect("valid");
        let ls = f.validator.ledger.blocking_read();
        let (forged, verdict) = forge_and_apply(&f.mempool, &ls, boundary);
        verdict.expect("the node's own ledger applies the block it forged");
        assert_eq!(forged, vec![all_then, payment]);

        // One slot earlier it is still forged, and the pool keeps it either way.
        let (forged, verdict) = forge_and_apply(&f.mempool, &ls, boundary - 1);
        verdict.expect("the node's own ledger applies the block it forged");
        assert_eq!(forged, vec![withdraw, payment]);
        assert_eq!(f.mempool.len(), 3);
    })
}

/// A block that is not prepared has the whole time for its transactions, however long the epoch
/// change takes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_epoch_change_takes_no_time_from_the_transactions() {
    let payment = tx_bytes(0, 0, &[sk()], |_| {});
    let (mut h, tip) = forging_node(std::slice::from_ref(&payment)).await;
    let payment = dugite_serialization::decode_transaction(CONWAY, &payment).unwrap();
    let forger = h.node.forger();
    forger.select_for = std::time::Duration::from_secs(3);
    forger.tick_takes = std::time::Duration::from_secs(4);
    let (_, _, forged) = forge_next(&mut h, EPOCH_LENGTH..2 * EPOCH_LENGTH, tip).await;
    assert_eq!(forged, vec![payment.hash]);
}

/// The same through the node's own forge step: the block with the payment is adopted and the epoch
/// changes. The withdrawal has left the pool.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_node_fills_and_adopts_its_first_block_of_an_epoch() {
    let txs = [
        tx_bytes(0, REWARD as i64, &[sk()], withdrawal),
        tx_bytes(1, 0, &[sk()], |_| {}),
    ];
    let (mut h, tip) = forging_node(&txs).await;
    pay_at_the_boundary(&mut *h.node.ledger_state.write().await);
    let payment = dugite_serialization::decode_transaction(CONWAY, &txs[1]).unwrap();

    let (slot, hash, forged) = forge_next(&mut h, EPOCH_LENGTH..2 * EPOCH_LENGTH, tip).await;
    assert_eq!(forged, vec![payment.hash]);
    assert_eq!(h.ledger_epoch().await, 1);
    let account = cred(&sk()).to_typed_hash32();
    let ledger = h.node.ledger_state.clone();
    assert_eq!(
        ledger.read().await.certs.reward_accounts[&account],
        Lovelace(2 * REWARD)
    );

    let (_, _, forged) = forge_next(&mut h, slot + 1..2 * EPOCH_LENGTH, (slot, hash)).await;
    assert_eq!(forged, vec![]);
    assert!(h.node.mempool.is_empty());
}
