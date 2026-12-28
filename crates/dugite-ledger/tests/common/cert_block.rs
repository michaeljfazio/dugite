//! A Conway (PV 11) ledger of a chosen size, and signed transactions that a full
//! `apply_block(ValidateAll)` accepts on it.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::Arc;

use dugite_crypto::keys::PaymentSigningKey;
use dugite_ledger::state::{
    BlockValidationMode, DRepRegistration, LedgerError, PoolRegistration, ProposalState,
};
use dugite_ledger::LedgerState;
use dugite_primitives::address::{Address, EnterpriseAddress};
use dugite_primitives::block::*;
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224, blake2b_256, Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, EpochNo, SlotNo};
use dugite_primitives::transaction::*;
use dugite_primitives::value::{Lovelace, Value};

pub const DEPOSIT: u64 = 2_000_000;
pub const REWARD: u64 = 5_000_000;
pub const FUND: u64 = 1_000_000_000;
const FEE: u64 = 1_000_000;

/// How many of each registry the ledger holds. The first `submitters` accounts, DReps, pools
/// and committee members are held by keys that can sign ([`signer`]).
#[derive(Clone, Copy)]
pub struct Size {
    pub submitters: u32,
    pub accounts: u32,
    pub drep_delegations: u32,
    /// Of `drep_delegations`, those on DRep 0.
    pub largest_drep: u32,
    pub dreps: u32,
    pub pools: u32,
    pub proposals: u32,
}

impl Size {
    pub const fn uniform(n: u32) -> Self {
        Size {
            submitters: 20,
            accounts: n,
            drep_delegations: n,
            // What a DRep's departure clears is its own delegators, however many accounts
            // there are: only DRep 0 has more with a larger `n`.
            largest_drep: n - 20,
            dreps: n,
            pools: n,
            proposals: n,
        }
    }
}

fn signer(i: u32) -> PaymentSigningKey {
    let mut seed = [0x5A; 32];
    seed[..4].copy_from_slice(&i.to_be_bytes());
    PaymentSigningKey::from_bytes(&seed).unwrap()
}

pub fn id(tag: &str, i: u32) -> Hash28 {
    blake2b_224(&[tag.as_bytes(), &i.to_be_bytes()].concat())
}

pub fn key_hash(i: u32) -> Hash28 {
    signer(i).verification_key().hash()
}

pub fn cred(i: u32) -> Credential {
    Credential::VerificationKey(key_hash(i))
}

pub fn account(i: u32) -> Vec<u8> {
    [&[0xE0][..], key_hash(i).as_bytes()].concat()
}

pub fn vrf(i: u32) -> Hash32 {
    id("vrf", i).to_hash32_padded()
}

pub fn drep(i: u32) -> DRep {
    DRep::KeyHash(key_hash(i).to_hash32_padded())
}

pub fn live(i: u32) -> GovActionId {
    GovActionId {
        transaction_id: id("proposal", i).to_hash32_padded(),
        action_index: 0,
    }
}

pub fn proposal(gov_action: GovAction) -> ProposalProcedure {
    ProposalProcedure {
        deposit: Lovelace(DEPOSIT),
        return_addr: account(1),
        gov_action,
        anchor: Anchor {
            url: "https://a.io".into(),
            data_hash: Hash32::ZERO,
        },
    }
}

pub fn pool(operator: u32, vrf_keyhash: Hash32) -> Certificate {
    Certificate::PoolRegistration(PoolParams {
        operator: key_hash(operator),
        vrf_keyhash,
        pledge: Lovelace(0),
        cost: Lovelace(1_000_000_000),
        margin: Rational {
            numerator: 1,
            denominator: 10,
        },
        reward_account: account(operator),
        pool_owners: vec![key_hash(operator)],
        relays: vec![],
        pool_metadata: None,
        bls_key: None,
    })
}

pub fn funds(i: u32) -> TransactionInput {
    TransactionInput {
        transaction_id: id("funds", i).to_hash32_padded(),
        index: 0,
    }
}

pub fn output(i: u32, lovelace: u64) -> TransactionOutput {
    TransactionOutput {
        address: Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Testnet,
            payment: cred(i),
        }),
        value: Value::lovelace(lovelace),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

/// Transaction `i`: spends its own funds, takes `delta` more out of deposits and rewards, is
/// signed by submitter `i` and by `with`.
pub fn tx(
    i: u32,
    with: &[u32],
    delta: i64,
    edit: impl FnOnce(&mut TransactionBody),
) -> Transaction {
    let hash = blake2b_256(&i.to_be_bytes());
    let mut t = Transaction::empty_with_hash(hash);
    t.era = Era::Conway;
    t.is_valid = true;
    t.body.inputs = vec![funds(i)];
    let value = (FUND - FEE).checked_add_signed(delta).unwrap();
    t.body.outputs = vec![output(i, value)];
    t.body.fee = Lovelace(FEE);
    edit(&mut t.body);
    let sign = |k: &u32| VKeyWitness {
        vkey: signer(*k).verification_key().to_bytes().to_vec(),
        signature: signer(*k).sign(hash.as_bytes()),
    };
    t.witness_set.vkey_witnesses = [i].iter().chain(with).map(sign).collect();
    t
}

pub fn certs(i: u32, with: &[u32], delta: i64, certificates: Vec<Certificate>) -> Transaction {
    tx(i, with, delta, |b| b.certificates = certificates)
}

/// Submitter `i` has account `i` (holding [`REWARD`], delegated to DRep 0), DRep `i`, pool `i`
/// with [`vrf`]`(i)` and the committee cold key `i`. The 20 after the last have funds only.
pub fn ledger(size: Size) -> LedgerState {
    let mut p = ProtocolParameters::mainnet_defaults();
    p.protocol_version_major = 11;
    p.key_deposit = Lovelace(DEPOSIT);
    p.pool_deposit = Lovelace(DEPOSIT);
    p.drep_deposit = Lovelace(DEPOSIT);
    p.gov_action_deposit = Lovelace(DEPOSIT);
    p.committee_min_size = 0;
    let mut ls = LedgerState::new(p);
    ls.era = Era::Conway;
    ls.epoch = EpochNo(4);
    ls.tip = Tip {
        point: Point::Specific(SlotNo(ls.first_slot_of_epoch(4) + 5), Hash32::ZERO),
        block_number: BlockNo(10),
    };
    let holder = |tag: &str, i: u32| {
        if i < size.submitters {
            key_hash(i)
        } else {
            id(tag, i)
        }
    };
    let gov = Arc::make_mut(&mut ls.gov.governance);
    let mut delegs = vec![Vec::new(); size.dreps as usize];
    for a in 0..size.accounts {
        let key = holder("account", a).to_hash32_padded();
        ls.certs.reward_accounts.insert(key, Lovelace(REWARD));
        ls.certs.stake_key_deposits.insert(key, DEPOSIT);
        ls.certs
            .delegations
            .insert(key, holder("pool", a % size.pools));
        if a < size.drep_delegations {
            // The rest fall off as 1/n over the other DReps.
            let d = if a < size.largest_drep {
                0
            } else {
                let x = f64::from(a - size.largest_drep)
                    / f64::from(size.drep_delegations - size.largest_drep);
                (f64::from(size.dreps - 1).powf(x) as u32).clamp(1, size.dreps - 1)
            };
            let to = DRep::KeyHash(holder("drep", d).to_hash32_padded());
            gov.vote_delegations.insert(key, to);
            delegs[d as usize].push(key);
        }
    }
    ls.certs.total_stake_key_deposits = u64::from(size.accounts) * DEPOSIT;
    for (i, delegs) in (0..).zip(delegs) {
        let credential = Credential::VerificationKey(holder("drep", i));
        let registration = DRepRegistration {
            credential: credential.clone(),
            deposit: Lovelace(DEPOSIT),
            anchor: None,
            registered_epoch: EpochNo(1),
            drep_expiry: EpochNo(100),
            active: true,
            delegs: delegs.into_iter().collect(),
        };
        gov.dreps.insert(credential.to_typed_hash32(), registration);
    }
    for i in 0..size.submitters {
        gov.committee_expiration
            .insert(cred(i).to_typed_hash32(), EpochNo(400));
    }
    for i in 0..size.proposals {
        let state = ProposalState {
            procedure: proposal(GovAction::InfoAction),
            proposed_epoch: EpochNo(3),
            expires_epoch: EpochNo(100),
            yes_votes: 0,
            no_votes: 0,
            abstain_votes: 0,
            submission_index: u64::from(i),
        };
        gov.proposals.insert(live(i), state);
    }
    let pools = Arc::make_mut(&mut ls.certs.pool_params);
    for i in 0..size.pools {
        let pool_id = holder("pool", i);
        ls.certs.vrf_key_hashes.insert(vrf(i), 1);
        ls.certs.pool_deposits.insert(pool_id, DEPOSIT);
        let registration = PoolRegistration {
            pool_id,
            vrf_keyhash: vrf(i),
            pledge: Lovelace(0),
            cost: Lovelace(1_000_000_000),
            margin_numerator: 1,
            margin_denominator: 10,
            reward_account: account(0),
            owners: vec![],
            relays: vec![],
            metadata_url: None,
            metadata_hash: None,
            bls_key: None,
        };
        pools.insert(pool_id, registration);
    }
    for i in 0..size.submitters + 20 {
        ls.utxo.utxo_set.insert(funds(i), output(i, FUND));
    }
    ls
}

/// Apply `transactions` as the next block, fully validated.
pub fn apply(ls: &mut LedgerState, transactions: Vec<Transaction>) -> Result<(), LedgerError> {
    let block = next_block(ls, transactions);
    ls.apply_block(&block, BlockValidationMode::ValidateAll)
}

/// The next block with `transactions`. Its header is not a valid Praos header: only the ledger
/// reads this block.
pub fn next_block(ls: &LedgerState, transactions: Vec<Transaction>) -> Block {
    let Point::Specific(slot, prev_hash) = ls.tip.point.clone() else {
        panic!("a tip")
    };
    let number = ls.tip.block_number.0 + 1;
    Block {
        header: BlockHeader {
            header_hash: blake2b_256(&number.to_be_bytes()),
            prev_hash,
            issuer_vkey: vec![],
            vrf_vkey: vec![],
            vrf_result: VrfOutput {
                output: vec![],
                proof: vec![],
            },
            nonce_vrf_output: vec![],
            nonce_vrf_proof: vec![],
            header_protocol: HeaderProtocol::Praos,
            leios: None,
            block_number: BlockNo(number),
            slot: SlotNo(slot.0 + 1),
            epoch_nonce: Hash32::ZERO,
            body_size: 0,
            body_hash: Hash32::ZERO,
            operational_cert: OperationalCert {
                hot_vkey: vec![],
                sequence_number: 0,
                kes_period: 0,
                sigma: vec![],
            },
            protocol_version: ProtocolVersion {
                major: 11,
                minor: 0,
            },
            kes_signature: vec![],
        },
        transactions,
        era: Era::Conway,
        raw_cbor: None,
        byron: None,
        dijkstra: None,
    }
}

pub fn yes() -> VotingProcedure {
    VotingProcedure {
        vote: Vote::Yes,
        anchor: None,
    }
}

pub fn ballot(
    voter: Voter,
    action: GovActionId,
) -> BTreeMap<Voter, BTreeMap<GovActionId, VotingProcedure>> {
    [(voter, [(action, yes())].into())].into()
}

fn vote_delegation(i: u32) -> Transaction {
    let (credential, drep) = (cred(i), DRep::Abstain);
    certs(
        i,
        &[],
        0,
        vec![Certificate::VoteDelegation { credential, drep }],
    )
}

fn drep_unregistration(i: u32) -> Transaction {
    let (credential, refund) = (cred(i), Lovelace(DEPOSIT));
    certs(
        i,
        &[],
        DEPOSIT as i64,
        vec![Certificate::UnregDRep { credential, refund }],
    )
}

/// One transaction of each kind, by submitter `i`.
pub type Kind = (&'static str, fn(u32) -> Transaction);

pub const KINDS: [Kind; 16] = [
    ("payment", |i| tx(i, &[], 0, |_| {})),
    ("withdrawal", |i| {
        tx(i, &[], REWARD as i64, |b| {
            b.withdrawals.insert(account(i), Lovelace(REWARD));
        })
    }),
    ("vote delegation", vote_delegation),
    ("stake delegation", |i| {
        let (credential, pool_hash) = (cred(i), key_hash(0));
        certs(
            i,
            &[],
            0,
            vec![Certificate::StakeDelegation {
                credential,
                pool_hash,
            }],
        )
    }),
    ("DRep update", |i| {
        let (credential, anchor) = (cred(i), None);
        certs(
            i,
            &[],
            0,
            vec![Certificate::UpdateDRep { credential, anchor }],
        )
    }),
    ("DRep unregistration", drep_unregistration),
    ("stake deregistration", |i| {
        tx(i, &[], (REWARD + DEPOSIT) as i64, |b| {
            b.withdrawals.insert(account(i), Lovelace(REWARD));
            let (credential, refund) = (cred(i), Lovelace(DEPOSIT));
            b.certificates = vec![Certificate::ConwayStakeDeregistration { credential, refund }];
        })
    }),
    ("vote", |i| {
        tx(i, &[], 0, |b| {
            b.voting_procedures = ballot(Voter::DRep(cred(i)), live(0))
        })
    }),
    ("proposal", |i| {
        tx(i, &[], -(DEPOSIT as i64), |b| {
            b.proposal_procedures = vec![proposal(GovAction::InfoAction)]
        })
    }),
    ("committee proposal", |i| {
        tx(i, &[], -(DEPOSIT as i64), |b| {
            b.proposal_procedures = vec![proposal(new_member(100 + i))]
        })
    }),
    ("pool registration", |i| {
        let operator = 1_000_000 + i;
        certs(
            i,
            &[operator],
            -(DEPOSIT as i64),
            vec![pool(operator, vrf(operator))],
        )
    }),
    ("pool re-registration", |i| {
        certs(i, &[], 0, vec![pool(i, vrf(2_000_000 + i))])
    }),
    ("pool retirement", |i| {
        let pool_hash = key_hash(i);
        certs(
            i,
            &[],
            0,
            vec![Certificate::PoolRetirement {
                pool_hash,
                epoch: 6,
            }],
        )
    }),
    ("committee hot key", |i| {
        certs(i, &[], 0, vec![hot_key(i, 200 + i)])
    }),
    ("committee resignation", |i| {
        let cold_credential = cred(i);
        certs(
            i,
            &[],
            0,
            vec![Certificate::CommitteeColdResign {
                cold_credential,
                anchor: None,
            }],
        )
    }),
    ("largest DRep, then vote delegations", |i| {
        if i == 0 {
            drep_unregistration(0)
        } else {
            vote_delegation(i)
        }
    }),
];

pub fn hot_key(cold: u32, hot: u32) -> Certificate {
    Certificate::CommitteeHotAuth {
        cold_credential: cred(cold),
        hot_credential: cred(hot),
    }
}

pub fn new_member(i: u32) -> GovAction {
    GovAction::UpdateCommittee {
        prev_action_id: None,
        members_to_remove: vec![],
        members_to_add: [(cred(i), 200)].into(),
        threshold: Rational {
            numerator: 1,
            denominator: 2,
        },
    }
}
