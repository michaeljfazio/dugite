//! SPO voting stake in RATIFY includes proposal deposits (#1762).
//!
//! cardano-ledger rev 8af7a3a915a2, `Conway/Governance/DRepPulser.hs` L221-228
//! (`computeDRepDistr`, folded over the pulser's frozen `dpAccounts`):
//!
//! ```haskell
//! addToPoolDistr accountState mProposalDeposit distr = fromMaybe distr $ do
//!   stakePool <- accountState ^. stakePoolDelegationAccountStateL
//!   proposalDeposit <- mProposalDeposit
//!   ips <- Map.lookup stakePool $ distr ^. vspdIndividualStakeL
//!   pure $
//!     distr
//!       & vspdIndividualStakeL %~ Map.insert stakePool (ips <> proposalDeposit)
//!       & vspdTotalVotingStakeL %~ \t -> unsafeNonZero (unNonZero t <> fromCompact proposalDeposit)
//! ```
//!
//! The base is the mark SNAP built at the same boundary (`Conway/Rules/Epoch.hs`
//! L297, L376); accounts, pool delegations and proposals are those left by the
//! boundary's POOLREAP, enactment and HARDFORK (`Conway/Governance.hs` L486-517).
//! `spoAcceptedRatio` (`Conway/Rules/Ratify.hs` L197-227) divides
//! `yes / (total - abstain)`.
//!
//! Every test here goes through `LedgerState::apply_block`: certificates, votes
//! and proposals arrive in transactions, and the epoch boundaries are the
//! production ones. An action voted on in epoch 1 is decided by the pulser frozen
//! at the 1->2 boundary and enacts at 2->3.

use dugite_ledger::state::{BlockValidationMode, LedgerState, VotingStakePoolDistr};
use dugite_primitives::address::{Address, BaseAddress, EnterpriseAddress};
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, EpochNo, SlotNo};
use dugite_primitives::transaction::{
    Anchor, Certificate, DRep, GovAction, GovActionId, OutputDatum, PoolParams, ProposalProcedure,
    ProtocolParamUpdate, Rational, Transaction, TransactionBody, TransactionInput,
    TransactionOutput, TransactionWitnessSet, Vote, Voter, VotingProcedure,
};
use dugite_primitives::value::{Lovelace, Value};
use std::collections::BTreeMap;

const ADA: u64 = 1_000_000;
const DEPOSIT: u64 = 100_000 * ADA;
const KEY_DEPOSIT: u64 = 2 * ADA;
const EPOCH_LENGTH: u64 = 1000;

fn pool_a() -> Hash28 {
    Hash28::from_bytes([0xA0; 28])
}

fn pool_b() -> Hash28 {
    Hash28::from_bytes([0xB0; 28])
}

fn key(tag: u8) -> Credential {
    Credential::VerificationKey(Hash28::from_bytes([tag; 28]))
}

fn script(tag: u8) -> Credential {
    Credential::Script(Hash28::from_bytes([tag; 28]))
}

/// The account the proposal deposit is returned to.
fn ret() -> Credential {
    key(0x77)
}

fn reward_account(c: &Credential) -> Vec<u8> {
    let (header, hash) = match c {
        Credential::VerificationKey(h) => (0xe1u8, h),
        Credential::Script(h) => (0xf1u8, h),
    };
    let mut out = vec![header];
    out.extend_from_slice(hash.as_bytes());
    out
}

fn output(address: Address, coin: u64) -> TransactionOutput {
    TransactionOutput {
        address,
        value: Value::lovelace(coin),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

fn enterprise(coin: u64) -> TransactionOutput {
    output(
        Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Mainnet,
            payment: key(0x01),
        }),
        coin,
    )
}

fn staked(stake: Credential, coin: u64) -> TransactionOutput {
    output(
        Address::Base(BaseAddress {
            network: NetworkId::Mainnet,
            payment: key(0x01),
            stake,
        }),
        coin,
    )
}

fn header(slot: u64, number: u64, pv: u64, prev: Hash32) -> BlockHeader {
    let mut hash = [0u8; 32];
    hash[..8].copy_from_slice(&number.to_be_bytes());
    hash[31] = 1;
    BlockHeader {
        header_hash: Hash32::from_bytes(hash),
        prev_hash: prev,
        issuer_vkey: vec![],
        vrf_vkey: vec![],
        vrf_result: VrfOutput {
            output: vec![],
            proof: vec![],
        },
        nonce_vrf_output: vec![],
        nonce_vrf_proof: vec![],
        header_protocol: dugite_primitives::block::HeaderProtocol::Praos,
        leios: None,
        block_number: BlockNo(number),
        slot: SlotNo(slot),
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
            major: pv,
            minor: 0,
        },
        kes_signature: vec![],
    }
}

/// What one transaction carries besides its input.
#[derive(Default)]
struct Tx {
    outputs: Vec<TransactionOutput>,
    certs: Vec<Certificate>,
    proposals: Vec<ProposalProcedure>,
    votes: Vec<(Voter, GovActionId, Vote)>,
}

struct Chain {
    ledger: LedgerState,
    pv: u64,
    blocks: u64,
    txs: u64,
}

impl Chain {
    /// A chain at the start of epoch 1 with a one-member committee.
    fn new(pv: u64) -> Self {
        let fifty_one = Rational {
            numerator: 51,
            denominator: 100,
        };
        let zero = Rational {
            numerator: 0,
            denominator: 1,
        };
        let mut p = ProtocolParameters::mainnet_defaults();
        p.protocol_version_major = pv;
        p.protocol_version_minor = 0;
        p.gov_action_deposit = Lovelace(DEPOSIT);
        p.gov_action_lifetime = 6;
        p.key_deposit = Lovelace(KEY_DEPOSIT);
        p.committee_min_size = 0;
        p.committee_max_term_length = 1000;
        for t in [
            &mut p.pvt_motion_no_confidence,
            &mut p.pvt_committee_normal,
            &mut p.pvt_committee_no_confidence,
            &mut p.pvt_hard_fork,
            &mut p.pvt_pp_security_group,
        ] {
            *t = fifty_one.clone();
        }
        // No DReps on this chain: only the SPO side decides.
        for t in [
            &mut p.dvt_pp_network_group,
            &mut p.dvt_pp_economic_group,
            &mut p.dvt_pp_technical_group,
            &mut p.dvt_pp_gov_group,
            &mut p.dvt_hard_fork,
            &mut p.dvt_no_confidence,
            &mut p.dvt_committee_normal,
            &mut p.dvt_committee_no_confidence,
        ] {
            *t = zero.clone();
        }

        let mut ledger = LedgerState::new(p.clone());
        ledger.set_epoch_length(EPOCH_LENGTH, 10);
        ledger.shelley_transition_epoch = 0;
        ledger.byron_epoch_length = 0;
        ledger.era = Era::Conway;
        ledger.epoch = EpochNo(1);
        ledger.epochs.protocol_params = p.clone();
        ledger.epochs.prev_protocol_params = p;
        ledger.epochs.prev_protocol_version_major = pv;
        // No monetary expansion, so balances move only where a test moves them.
        ledger.epochs.reserves = Lovelace(0);
        {
            let gov = std::sync::Arc::make_mut(&mut ledger.gov.governance);
            gov.committee_expiration
                .insert(key(0xC0).to_typed_hash32(), EpochNo(900));
            gov.committee_hot_keys
                .insert(key(0xC0).to_typed_hash32(), key(0xC1).to_typed_hash32());
            gov.committee_threshold = Some(Rational {
                numerator: 1,
                denominator: 1,
            });
        }
        Self {
            ledger,
            pv,
            blocks: 0,
            txs: 0,
        }
    }

    /// Apply one block at `slot` carrying `t`; returns the transaction's hash.
    fn block(&mut self, slot: u64, t: Tx) -> Hash32 {
        self.txs += 1;
        self.blocks += 1;
        let mut id = [0x5a; 32];
        id[..8].copy_from_slice(&self.txs.to_be_bytes());
        let hash = Hash32::from_bytes(id);
        id[31] = 0x11;
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes(id),
            index: 0,
        };
        self.ledger
            .utxo
            .utxo_set
            .insert(input.clone(), enterprise(100_000_000 * ADA));

        let mut voting_procedures: BTreeMap<Voter, BTreeMap<GovActionId, VotingProcedure>> =
            BTreeMap::new();
        for (voter, action, vote) in t.votes {
            voting_procedures
                .entry(voter)
                .or_default()
                .insert(action, VotingProcedure { vote, anchor: None });
        }
        let tx = Transaction {
            era: Era::Conway,
            hash,
            body: TransactionBody {
                inputs: vec![input],
                outputs: t.outputs,
                fee: Lovelace(0),
                ttl: None,
                certificates: t.certs,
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
                voting_procedures,
                proposal_procedures: t.proposals,
                treasury_value: None,
                donation: None,
                sub_transactions: vec![],
                starting_account_balance_intervals: Vec::new(),
                required_top_level_guards: Vec::new(),
                account_balance_intervals: vec![],
                direct_deposits: BTreeMap::new(),
                guards: vec![],
            },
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
            raw_cbor: None,
            raw_body_cbor: None,
            raw_witness_cbor: None,
        };
        self.apply(slot, vec![tx]);
        hash
    }

    fn apply(&mut self, slot: u64, transactions: Vec<Transaction>) {
        let prev = self
            .ledger
            .tip
            .point
            .hash()
            .copied()
            .unwrap_or(Hash32::ZERO);
        let block = Block {
            header: header(slot, self.blocks, self.pv, prev),
            transactions,
            era: Era::Conway,
            raw_cbor: None,
            byron: None,
            dijkstra: None,
        };
        self.ledger
            .apply_block(&block, BlockValidationMode::ApplyOnly)
            .expect("block applies");
    }

    /// Cross into `epoch` with an empty block.
    fn enter(&mut self, epoch: u64) {
        self.blocks += 1;
        self.apply(epoch * EPOCH_LENGTH + 1, vec![]);
        assert_eq!(self.ledger.epoch, EpochNo(epoch));
    }

    fn frozen(&self) -> &VotingStakePoolDistr {
        &self
            .ledger
            .gov
            .governance
            .pulsing_snapshot()
            .expect("a pulser is frozen")
            .pool_distr
    }

    /// `(pool A, pool B, total)` of the frozen distribution, in ADA.
    fn frozen_ada(&self) -> (u64, u64, u64) {
        let d = self.frozen();
        let of = |p: &Hash28| d.individual.get(p).copied().unwrap_or(0) / ADA;
        let total = u64::try_from(d.total).unwrap() / ADA;
        (of(&pool_a()), of(&pool_b()), total)
    }

    fn pv_major(&self) -> u64 {
        self.ledger.epochs.protocol_params.protocol_version_major
    }
}

fn pool(id: Hash28) -> Certificate {
    pool_paying(id, &key(0x99))
}

fn pool_paying(id: Hash28, reward: &Credential) -> Certificate {
    Certificate::PoolRegistration(PoolParams {
        operator: id,
        vrf_keyhash: Hash32::from_bytes([id.as_bytes()[0]; 32]),
        pledge: Lovelace(0),
        cost: Lovelace(0),
        margin: Rational {
            numerator: 0,
            denominator: 1,
        },
        reward_account: reward_account(reward),
        pool_owners: vec![],
        relays: vec![],
        pool_metadata: None,
        bls_key: None,
    })
}

fn register(credential: Credential) -> Certificate {
    Certificate::ConwayStakeRegistration {
        credential,
        deposit: Lovelace(KEY_DEPOSIT),
    }
}

fn deregister(credential: Credential) -> Certificate {
    Certificate::ConwayStakeDeregistration {
        credential,
        refund: Lovelace(KEY_DEPOSIT),
    }
}

fn delegate(credential: Credential, pool_hash: Hash28) -> Certificate {
    Certificate::StakeDelegation {
        credential,
        pool_hash,
    }
}

fn proposal(gov_action: GovAction, return_to: &Credential) -> ProposalProcedure {
    ProposalProcedure {
        deposit: Lovelace(DEPOSIT),
        return_addr: reward_account(return_to),
        gov_action,
        anchor: Anchor {
            url: "https://example.com".to_string(),
            data_hash: Hash32::ZERO,
        },
    }
}

fn hard_fork(major: u64) -> GovAction {
    GovAction::HardForkInitiation {
        prev_action_id: None,
        protocol_version: (major, 0),
    }
}

fn spo(p: Hash28) -> Voter {
    Voter::StakePool(p.to_hash32_padded())
}

/// Epoch 1: pool A holds `a` ADA and votes Yes, pool B holds `b` ADA and votes
/// No, the committee votes Yes. `ret_certs` sets up the return account, and
/// `proposals` are submitted with the first one voted on.
fn vote_in_epoch_1(
    c: &mut Chain,
    a: u64,
    b: u64,
    ret_certs: Vec<Certificate>,
    proposals: Vec<ProposalProcedure>,
) -> GovActionId {
    let mut certs = vec![
        pool(pool_a()),
        pool(pool_b()),
        register(key(0x0A)),
        delegate(key(0x0A), pool_a()),
        register(key(0x0B)),
        delegate(key(0x0B), pool_b()),
    ];
    certs.extend(ret_certs);
    let hash = c.block(
        EPOCH_LENGTH + 10,
        Tx {
            outputs: vec![staked(key(0x0A), a * ADA), staked(key(0x0B), b * ADA)],
            certs,
            proposals,
            ..Default::default()
        },
    );
    let action = GovActionId {
        transaction_id: hash,
        action_index: 0,
    };
    c.block(
        EPOCH_LENGTH + 20,
        Tx {
            votes: vec![
                (spo(pool_a()), action.clone(), Vote::Yes),
                (spo(pool_b()), action.clone(), Vote::No),
                (
                    Voter::ConstitutionalCommittee(key(0xC1)),
                    action.clone(),
                    Vote::Yes,
                ),
            ],
            ..Default::default()
        },
    );
    action
}

fn hf_chain(a: u64, b: u64, ret_certs: Vec<Certificate>) -> Chain {
    let mut c = Chain::new(9);
    vote_in_epoch_1(
        &mut c,
        a,
        b,
        ret_certs,
        vec![proposal(hard_fork(10), &ret())],
    );
    c
}

fn delegated_to(p: Hash28) -> Vec<Certificate> {
    vec![register(ret()), delegate(ret(), p)]
}

// ── The two directions ──────────────────────────────────────────────────────

/// 2,040,000 / 4,040,000 = 50.50% without the deposit, 2,140,000 / 4,140,000 =
/// 51.69% with it.
#[test]
fn a_deposit_in_the_yes_pool_ratifies_the_action() {
    let mut c = hf_chain(2_040_000, 2_000_000, delegated_to(pool_a()));
    c.enter(2);
    assert_eq!(c.frozen_ada(), (2_140_000, 2_000_000, 4_140_000));
    assert_eq!(c.pv_major(), 9);
    c.enter(3);
    assert_eq!(c.pv_major(), 10, "cardano-node enacts this hard fork");
}

/// 2,090,000 / 4,090,000 = 51.10% without the deposit, 2,090,000 / 4,190,000 =
/// 49.88% with it.
#[test]
fn a_deposit_in_the_no_pool_blocks_the_action() {
    let mut c = hf_chain(2_090_000, 2_000_000, delegated_to(pool_b()));
    c.enter(2);
    assert_eq!(c.frozen_ada(), (2_090_000, 2_100_000, 4_190_000));
    c.enter(3);
    assert_eq!(c.pv_major(), 9, "cardano-node does not enact this one");
}

/// The same margin decides every action type that pools vote on.
#[test]
fn the_deposit_counts_for_every_action_type_pools_vote_on() {
    let actions = || -> Vec<(&'static str, GovAction)> {
        vec![
            ("HardForkInitiation", hard_fork(11)),
            (
                "NoConfidence",
                GovAction::NoConfidence {
                    prev_action_id: None,
                },
            ),
            (
                "UpdateCommittee",
                GovAction::UpdateCommittee {
                    prev_action_id: None,
                    members_to_remove: vec![],
                    members_to_add: [(key(0xC5), 50u64)].into_iter().collect(),
                    threshold: Rational {
                        numerator: 1,
                        denominator: 2,
                    },
                },
            ),
            (
                "ParameterChange (security group)",
                GovAction::ParameterChange {
                    prev_action_id: None,
                    protocol_param_update: Box::new(ProtocolParamUpdate {
                        max_block_body_size: Some(80_000),
                        ..Default::default()
                    }),
                    policy_hash: None,
                },
            ),
        ]
    };
    for (yes, no, side, enacts) in [
        (2_040_000, 2_000_000, pool_a(), true),
        (2_090_000, 2_000_000, pool_b(), false),
    ] {
        for (name, action) in actions() {
            let mut c = Chain::new(10);
            let id = vote_in_epoch_1(
                &mut c,
                yes,
                no,
                delegated_to(side),
                vec![proposal(action, &ret())],
            );
            c.enter(2);
            let planned = &c.ledger.gov.governance.ratify_plan().unwrap().enacted;
            assert_eq!(planned.contains(&id), enacts, "{name}: the frozen plan");
            c.enter(3);
            let live = c.ledger.gov.governance.proposals.contains_key(&id);
            assert_eq!(live, !enacts, "{name}: enacted at the next boundary");
        }
    }
}

fn security_param_change() -> GovAction {
    GovAction::ParameterChange {
        prev_action_id: None,
        protocol_param_update: Box::new(ProtocolParamUpdate {
            max_block_body_size: Some(80_000),
            ..Default::default()
        }),
        policy_hash: None,
    }
}

/// Protocol version 9 has no other rule: `computeDRepDistr` is not gated on it. The two
/// directions for an action that is not a hard fork.
#[test]
fn the_deposit_counts_for_a_parameter_change_at_protocol_version_9() {
    for (yes, side, enacts) in [(2_040_000, pool_a(), true), (2_090_000, pool_b(), false)] {
        let mut c = Chain::new(9);
        let id = vote_in_epoch_1(
            &mut c,
            yes,
            2_000_000,
            delegated_to(side),
            vec![proposal(security_param_change(), &ret())],
        );
        c.enter(2);
        let planned = &c.ledger.gov.governance.ratify_plan().unwrap().enacted;
        assert_eq!(planned.contains(&id), enacts, "the frozen plan");
        c.enter(3);
        let size = c.ledger.epochs.protocol_params.max_block_body_size;
        assert_eq!(size == 80_000, enacts, "block body size {size}");
    }
}

// ── Pools that do not vote ──────────────────────────────────────────────────

/// Pool A votes Yes, pool B votes No unless `b` is `None`, and a third pool does not
/// vote; its reward account delegates to `default`. The deposit's return account
/// delegates to the third pool. Is `action` in the plan frozen at 1->2?
fn planned_with_a_silent_pool(
    pv: u64,
    action: GovAction,
    a: (u64, Vote),
    b: Option<u64>,
    silent: u64,
    default: DRep,
) -> bool {
    let silent_pool = Hash28::from_bytes([0xCC; 28]);
    let payee = key(0x9A);
    let mut c = Chain::new(pv);
    let mut certs = vec![
        pool(pool_a()),
        pool_paying(silent_pool, &payee),
        register(payee.clone()),
        Certificate::VoteDelegation {
            credential: payee,
            drep: default,
        },
        register(key(0x0A)),
        delegate(key(0x0A), pool_a()),
        register(key(0x0C)),
        delegate(key(0x0C), silent_pool),
        register(ret()),
        delegate(ret(), silent_pool),
    ];
    let mut outputs = vec![
        staked(key(0x0A), a.0 * ADA),
        staked(key(0x0C), silent * ADA),
    ];
    if let Some(b) = b {
        certs.extend([
            pool(pool_b()),
            register(key(0x0B)),
            delegate(key(0x0B), pool_b()),
        ]);
        outputs.push(staked(key(0x0B), b * ADA));
    }
    let transaction_id = c.block(
        EPOCH_LENGTH + 10,
        Tx {
            outputs,
            certs,
            proposals: vec![proposal(action, &ret())],
            ..Default::default()
        },
    );
    let id = GovActionId {
        transaction_id,
        action_index: 0,
    };
    let committee = Voter::ConstitutionalCommittee(key(0xC1));
    let mut votes = vec![
        (spo(pool_a()), id.clone(), a.1),
        (committee, id.clone(), Vote::Yes),
    ];
    if b.is_some() {
        votes.push((spo(pool_b()), id.clone(), Vote::No));
    }
    c.block(
        EPOCH_LENGTH + 20,
        Tx {
            votes,
            ..Default::default()
        },
    );
    c.enter(2);
    assert_eq!(
        c.frozen().individual.get(&silent_pool),
        Some(&((silent + 100_000) * ADA)),
        "the silent pool holds the deposit"
    );
    let plan = c.ledger.gov.governance.ratify_plan().unwrap();
    plan.enacted.contains(&id)
}

/// A pool that abstains by default takes the deposit out of the denominator with it:
/// 2,090,000 / 4,090,000 = 51.10% passes, and 2,090,000 / 4,190,000 = 49.88%, with the
/// deposit left in, would not. At protocol version 9 every silent pool abstains.
#[test]
fn a_deposit_in_a_pool_that_abstains_by_default_leaves_the_ratio_alone() {
    let a = (2_090_000, Vote::Yes);
    let b = Some(2_000_000);
    for (pv, default) in [(10, DRep::Abstain), (9, DRep::NoConfidence)] {
        assert!(
            planned_with_a_silent_pool(pv, security_param_change(), a.clone(), b, 500_000, default),
            "protocol version {pv}"
        );
    }
}

/// A pool whose default is no confidence votes Yes on `NoConfidence` with the deposit
/// (51.69% with it, 50.50% without), and No on everything else (49.88% with it, 51.10%
/// without).
#[test]
fn a_deposit_in_a_pool_with_a_no_confidence_default_votes_with_it() {
    let no_confidence = GovAction::NoConfidence {
        prev_action_id: None,
    };
    assert!(planned_with_a_silent_pool(
        10,
        no_confidence,
        (2_000_000, Vote::No),
        None,
        2_040_000,
        DRep::NoConfidence,
    ));
    assert!(!planned_with_a_silent_pool(
        10,
        security_param_change(),
        (2_090_000, Vote::Yes),
        None,
        2_000_000,
        DRep::NoConfidence,
    ));
}

// ── Whose default vote a silent pool casts ──────────────────────────────────
//
// `defaultStakePoolVote` (`Conway/Governance.hs` L573-581, called from
// `Conway/Rules/Ratify.hs` L220):
//
// ```haskell
// toDefaultVote $ do
//   spp <- Map.lookup poolId stakePools
//   accountState <- Map.lookup (unAccountId (spsAccountId spp)) (accounts ^. accountsMapL)
//   accountState ^. dRepDelegationAccountStateL
// ```
//
// `Nothing` at any step is `DefaultNo`. Pools and accounts are the pulser's own
// (`Conway/Governance/DRepPulser.hs` L419-420), frozen after the boundary's POOLREAP
// (`Conway/Governance.hs` L503, L517; `Conway/Rules/Epoch.hs` L293, L376). The boundary
// after it applies the result (`Epoch.hs` L301, L319).
//
// In these tests pool A holds 1,000,000 ADA and votes Yes, and the silent pool holds
// 2,000,000: the action passes with 1/1 if the silent pool abstains and fails with 1/3 if
// its silence is a No.

fn silent_pool() -> Hash28 {
    Hash28::from_bytes([0xCC; 28])
}

/// The silent pool's first reward account, and the one it moves to.
fn first_account() -> Credential {
    key(0x9A)
}

fn second_account() -> Credential {
    key(0x9B)
}

fn abstain_by_default(credential: Credential) -> Certificate {
    Certificate::VoteDelegation {
        credential,
        drep: DRep::Abstain,
    }
}

/// Protocol version 10, epoch 1: the two pools and their stake. `extra` sets up the
/// silent pool's reward accounts.
fn silent_pool_chain(extra: Vec<Certificate>) -> Chain {
    let mut c = Chain::new(10);
    let mut certs = vec![
        pool(pool_a()),
        register(key(0x0A)),
        delegate(key(0x0A), pool_a()),
        pool_paying(silent_pool(), &first_account()),
        register(key(0x0C)),
        delegate(key(0x0C), silent_pool()),
    ];
    certs.extend(extra);
    c.block(
        EPOCH_LENGTH + 10,
        Tx {
            outputs: vec![
                staked(key(0x0A), 1_000_000 * ADA),
                staked(key(0x0C), 2_000_000 * ADA),
            ],
            certs,
            ..Default::default()
        },
    );
    c
}

impl Chain {
    /// Apply `certs` in the running epoch.
    fn certify(&mut self, certs: Vec<Certificate>) {
        let slot = self.next_slot();
        self.block(
            slot,
            Tx {
                certs,
                ..Default::default()
            },
        );
    }

    /// Submit a change of the block body size to `size`; pool A and the committee vote Yes.
    /// The return account is not registered, so the deposit counts nowhere.
    fn propose_and_vote(&mut self, prev: Option<&GovActionId>, size: u64) -> GovActionId {
        let action = GovAction::ParameterChange {
            prev_action_id: prev.cloned(),
            protocol_param_update: Box::new(ProtocolParamUpdate {
                max_block_body_size: Some(size),
                ..Default::default()
            }),
            policy_hash: None,
        };
        let slot = self.next_slot();
        let transaction_id = self.block(
            slot,
            Tx {
                proposals: vec![proposal(action, &ret())],
                ..Default::default()
            },
        );
        let id = GovActionId {
            transaction_id,
            action_index: 0,
        };
        let committee = Voter::ConstitutionalCommittee(key(0xC1));
        let slot = self.next_slot();
        self.block(
            slot,
            Tx {
                votes: vec![
                    (spo(pool_a()), id.clone(), Vote::Yes),
                    (committee, id.clone(), Vote::Yes),
                ],
                ..Default::default()
            },
        );
        id
    }

    fn next_slot(&self) -> u64 {
        self.ledger.tip.point.slot().expect("a block was applied").0 + 1
    }

    /// Is `id` in the plan frozen at the last boundary?
    fn planned(&self, id: &GovActionId) -> bool {
        let plan = self.ledger.gov.governance.ratify_plan().unwrap();
        plan.enacted.contains(id)
    }

    fn body_size(&self) -> u64 {
        self.ledger.epochs.protocol_params.max_block_body_size
    }

    /// The frozen distribution holds the silent pool's stake: only its default vote can
    /// make the difference.
    fn assert_silent_stake_counts(&self) {
        let d = self.frozen();
        assert_eq!(d.individual.get(&silent_pool()), Some(&(2_000_000 * ADA)));
        assert_eq!(d.total, u128::from(3_000_000 * ADA));
    }
}

/// A re-registration waits in `psFutureStakePoolParams` (`Shelley/Rules/Pool.hs` L303-304)
/// until POOLREAP activates it (`Shelley/Rules/PoolReap.hs` L151-167), before the freeze.
/// The pool moves to another reward account in epoch 2: the boundary 2->3 applies what the
/// old account decided, 3->4 what the new one did.
#[test]
fn a_new_reward_account_decides_the_silence_one_boundary_later() {
    // From an account whose default is No to one that abstains.
    let mut c = silent_pool_chain(vec![
        register(first_account()),
        register(second_account()),
        abstain_by_default(second_account()),
    ]);
    let id = c.propose_and_vote(None, 80_000);
    c.enter(2);
    c.assert_silent_stake_counts();
    assert!(!c.planned(&id), "frozen at 1->2 with the old account");
    c.certify(vec![pool_paying(silent_pool(), &second_account())]);
    c.enter(3);
    assert_ne!(c.body_size(), 80_000, "2->3 applies the old account's No");
    c.assert_silent_stake_counts();
    assert!(c.planned(&id), "frozen at 2->3 with the new account");
    c.enter(4);
    assert_eq!(c.body_size(), 80_000, "3->4 applies the new one's Abstain");

    // The other way round, with a second action for the later boundary.
    let mut c = silent_pool_chain(vec![
        register(first_account()),
        abstain_by_default(first_account()),
        register(second_account()),
    ]);
    let first = c.propose_and_vote(None, 80_000);
    c.enter(2);
    c.assert_silent_stake_counts();
    assert!(c.planned(&first), "frozen at 1->2 with the old account");
    c.certify(vec![pool_paying(silent_pool(), &second_account())]);
    let second = c.propose_and_vote(Some(&first), 81_000);
    c.enter(3);
    assert_eq!(c.body_size(), 80_000, "2->3 applies the old one's Abstain");
    c.assert_silent_stake_counts();
    assert!(!c.planned(&second), "frozen at 2->3 with the new account");
    // Nothing but the new account's default holds the second action back.
    c.certify(vec![abstain_by_default(second_account())]);
    c.enter(4);
    assert_eq!(c.body_size(), 80_000, "3->4 applies the new account's No");
    assert!(c.planned(&second), "frozen at 3->4 after it delegated");
    c.enter(5);
    assert_eq!(c.body_size(), 81_000);
}

/// SNAP counts the pool's stake before POOLREAP takes the pool out of `psStakePools`
/// (`Conway/Rules/Epoch.hs` L290, L293, L297; `Shelley/Rules/PoolReap.hs` L223), and the
/// pulser holds the pools after it. So the stake of a pool reaped at the freezing boundary
/// is in the distribution, `Map.lookup poolId stakePools` is `Nothing`, and its silence is
/// a No although its reward account still abstains.
#[test]
fn the_silence_of_a_pool_reaped_at_the_freezing_boundary_is_a_no() {
    for retires in [false, true] {
        let mut c = silent_pool_chain(vec![
            register(first_account()),
            abstain_by_default(first_account()),
        ]);
        let id = c.propose_and_vote(None, 80_000);
        if retires {
            c.certify(vec![Certificate::PoolRetirement {
                pool_hash: silent_pool(),
                epoch: 2,
            }]);
        }
        c.enter(2);
        let registered = c.ledger.certs.pool_params.contains_key(&silent_pool());
        assert_eq!(registered, !retires);
        assert_eq!(
            c.ledger
                .gov
                .governance
                .vote_delegations
                .get(&first_account().to_typed_hash32()),
            Some(&DRep::Abstain),
            "the reward account abstains in both cases"
        );
        c.assert_silent_stake_counts();
        assert_eq!(c.planned(&id), !retires, "frozen at 1->2");
        c.enter(3);
        assert_eq!(c.body_size() == 80_000, !retires, "applied at 2->3");
        if retires {
            // The next mark has no stake for it, and pool A alone passes the action.
            assert_eq!(c.frozen().total, u128::from(1_000_000 * ADA));
            assert!(c.planned(&id), "frozen at 2->3");
            c.enter(4);
            assert_eq!(c.body_size(), 80_000, "applied at 3->4");
        }
    }
}

/// `ConwayUnRegCert` removes the account state and the DRep delegation in it
/// (`Conway/Rules/Deleg.hs` L243-244, `Conway/State/Account.hs` L335-338). An account
/// unregistered in epoch 2 still abstains at 2->3, whose decision was frozen before; from
/// then on the pool's silence is a No. Registering it again does not bring the delegation
/// back.
#[test]
fn an_unregistered_reward_account_makes_the_silence_a_no_from_the_next_freeze() {
    let mut c = silent_pool_chain(vec![
        register(first_account()),
        abstain_by_default(first_account()),
    ]);
    let first = c.propose_and_vote(None, 80_000);
    c.enter(2);
    c.assert_silent_stake_counts();
    assert!(c.planned(&first), "frozen at 1->2 with the account");
    c.certify(vec![deregister(first_account())]);
    let second = c.propose_and_vote(Some(&first), 81_000);
    c.enter(3);
    assert_eq!(c.body_size(), 80_000, "2->3 applies the frozen Abstain");
    c.assert_silent_stake_counts();
    assert!(!c.planned(&second), "frozen at 2->3 without the account");
    c.certify(vec![register(first_account())]);
    c.enter(4);
    assert_eq!(c.body_size(), 80_000, "3->4 applies the No");
    assert!(!c.planned(&second), "registered again, but not delegated");
    // Nothing but the missing delegation holds the second action back.
    c.certify(vec![abstain_by_default(first_account())]);
    c.enter(5);
    assert_eq!(c.body_size(), 80_000, "4->5 applies the No");
    assert!(c.planned(&second), "frozen at 4->5 after it delegated");
    c.enter(6);
    assert_eq!(c.body_size(), 81_000);
}

// ── Which accounts count ────────────────────────────────────────────────────

/// `stakePool <- accountState ^. stakePoolDelegationAccountStateL` is `Nothing`:
/// neither a pool nor the total changes.
#[test]
fn an_undelegated_return_account_adds_nothing() {
    let mut c = hf_chain(2_040_000, 2_000_000, vec![register(ret())]);
    c.enter(2);
    assert_eq!(c.frozen_ada(), (2_040_000, 2_000_000, 4_040_000));
    c.enter(3);
    assert_eq!(c.pv_major(), 9);
}

/// The fold runs over the registered accounts only.
#[test]
fn an_unregistered_return_account_adds_nothing() {
    // Never registered.
    let mut c = hf_chain(2_040_000, 2_000_000, vec![]);
    c.enter(2);
    assert_eq!(c.frozen_ada(), (2_040_000, 2_000_000, 4_040_000));

    // Delegated when the proposal was made, unregistered before the boundary.
    let mut c = hf_chain(2_040_000, 2_000_000, delegated_to(pool_a()));
    c.block(
        EPOCH_LENGTH + 30,
        Tx {
            certs: vec![deregister(ret())],
            ..Default::default()
        },
    );
    c.enter(2);
    assert_eq!(c.frozen_ada(), (2_040_000, 2_000_000, 4_040_000));
    c.enter(3);
    assert_eq!(c.pv_major(), 9);
}

/// POOLREAP runs between SNAP and the freeze. The reaped pool keeps the stake
/// SNAP gave it (and its vote), but the return account's delegation is gone by
/// the time the deposits are added.
#[test]
fn a_return_account_in_a_pool_reaped_at_the_boundary_adds_nothing() {
    let mut c = hf_chain(2_040_000, 2_000_000, delegated_to(pool_a()));
    c.block(
        EPOCH_LENGTH + 30,
        Tx {
            certs: vec![Certificate::PoolRetirement {
                pool_hash: pool_a(),
                epoch: 2,
            }],
            ..Default::default()
        },
    );
    c.enter(2);
    assert!(
        !c.ledger.certs.pool_params.contains_key(&pool_a()),
        "pool A was reaped at the 1->2 boundary"
    );
    assert_eq!(c.frozen_ada(), (2_040_000, 2_000_000, 4_040_000));
    c.enter(3);
    assert_eq!(c.pv_major(), 9);
}

/// A key credential and a script credential with the same 28 bytes are two
/// accounts: the deposit follows the return address's own kind.
#[test]
fn key_and_script_return_accounts_with_one_hash_are_not_conflated() {
    for (return_to, want) in [
        (key(0x77), (2_140_000, 2_000_000, 4_140_000)),
        (script(0x77), (2_040_000, 2_100_000, 4_140_000)),
    ] {
        let mut c = Chain::new(9);
        vote_in_epoch_1(
            &mut c,
            2_040_000,
            2_000_000,
            vec![
                register(key(0x77)),
                delegate(key(0x77), pool_a()),
                register(script(0x77)),
                delegate(script(0x77), pool_b()),
            ],
            vec![proposal(hard_fork(10), &return_to)],
        );
        c.enter(2);
        assert_eq!(c.frozen_ada(), want, "{return_to:?}");
    }
}

/// `proposalsDeposits` sums over ALL live proposals per return account. With one
/// deposit pool A has 2,060,000 / 4,060,000 = 50.74%, with two 2,160,000 /
/// 4,160,000 = 51.92%.
#[test]
fn deposits_of_several_proposals_with_one_return_account_add_up() {
    for (extra, want, pv) in [
        (0, (2_060_000, 2_000_000, 4_060_000), 9),
        (1, (2_160_000, 2_000_000, 4_160_000), 10),
    ] {
        let mut c = Chain::new(9);
        let mut proposals = vec![proposal(hard_fork(10), &ret())];
        proposals.extend((0..extra).map(|_| proposal(GovAction::InfoAction, &ret())));
        vote_in_epoch_1(
            &mut c,
            1_960_000,
            2_000_000,
            delegated_to(pool_a()),
            proposals,
        );
        c.enter(2);
        assert_eq!(c.frozen_ada(), want);
        c.enter(3);
        assert_eq!(c.pv_major(), pv, "{extra} extra proposals");
    }
}

/// With no active stake the total is seeded with 1 lovelace (`sumAllActiveStake`,
/// `nonZeroOr 1`) and the deposit is added to that, so the total is one more
/// than the only pool's stake. At a threshold of 1 that lovelace decides.
#[test]
fn the_total_of_a_distribution_without_stake_keeps_its_seed() {
    let mut c = Chain::new(9);
    c.ledger.epochs.protocol_params.pvt_hard_fork = Rational {
        numerator: 1,
        denominator: 1,
    };
    let certs = delegated_to(pool_a());
    vote_in_epoch_1(&mut c, 0, 0, certs, vec![proposal(hard_fork(10), &ret())]);
    c.enter(2);
    let d = c.frozen();
    assert_eq!(d.individual.get(&pool_a()), Some(&DEPOSIT));
    assert_eq!(d.individual.get(&pool_b()), Some(&0));
    assert_eq!(d.total, u128::from(DEPOSIT + 1));
    c.enter(3);
    assert_eq!(c.pv_major(), 9);
}

// ── When it is frozen ───────────────────────────────────────────────────────

/// Nothing done during epoch 2 reaches the decision frozen at 1->2: not a
/// re-delegation, not a new proposal, not a deregistration.
#[test]
fn mid_epoch_changes_do_not_reach_the_frozen_distribution() {
    let redelegate = vec![delegate(ret(), pool_b())];
    let unregister = vec![deregister(ret())];
    for (what, certs, proposals) in [
        ("re-delegated", redelegate, vec![]),
        ("unregistered", unregister, vec![]),
        (
            "new proposal for pool B",
            vec![register(key(0x78)), delegate(key(0x78), pool_b())],
            vec![
                proposal(GovAction::InfoAction, &key(0x78)),
                proposal(GovAction::InfoAction, &key(0x78)),
            ],
        ),
    ] {
        let mut c = hf_chain(2_040_000, 2_000_000, delegated_to(pool_a()));
        c.enter(2);
        let before = c.frozen().clone();
        c.block(
            2 * EPOCH_LENGTH + 10,
            Tx {
                certs,
                proposals,
                ..Default::default()
            },
        );
        assert_eq!(c.frozen(), &before, "{what}");
        c.enter(3);
        assert_eq!(c.pv_major(), 10, "{what}: decided at the 1->2 boundary");
    }
}

/// The next pulser does see them.
#[test]
fn a_re_delegation_counts_from_the_next_boundary() {
    let mut c = hf_chain(1_000_000, 2_000_000, delegated_to(pool_a()));
    c.enter(2);
    assert_eq!(c.frozen_ada(), (1_100_000, 2_000_000, 3_100_000));
    c.block(
        2 * EPOCH_LENGTH + 10,
        Tx {
            certs: vec![delegate(ret(), pool_b())],
            ..Default::default()
        },
    );
    c.enter(3);
    assert_eq!(c.frozen_ada(), (1_000_000, 2_100_000, 3_100_000));
}

/// A deposit returned at a boundary is counted nowhere by the pulser frozen
/// there: its proposal is gone from `dpProposals`, and SNAP ran before the
/// refund reached the balance. The next SNAP picks it up as balance.
#[test]
fn a_deposit_returned_at_the_boundary_is_not_counted_until_the_next_mark() {
    let mut c = hf_chain(2_040_000, 2_000_000, delegated_to(pool_a()));
    c.enter(2);
    assert_eq!(c.frozen_ada(), (2_140_000, 2_000_000, 4_140_000));
    c.enter(3);
    assert_eq!(c.pv_major(), 10);
    assert_eq!(
        c.ledger.certs.reward_accounts[&ret().to_typed_hash32()],
        Lovelace(DEPOSIT),
        "the enacted proposal's deposit is refunded at this boundary"
    );
    assert_eq!(c.frozen_ada(), (2_040_000, 2_000_000, 4_040_000));
    c.enter(4);
    assert_eq!(c.frozen_ada(), (2_140_000, 2_000_000, 4_140_000));
}

/// A node stopped and restarted inside epoch 2, after the delegation has moved,
/// still applies what was frozen at 1->2 and still reports it.
#[test]
fn the_frozen_distribution_survives_a_restart_mid_epoch() {
    let mut c = hf_chain(2_040_000, 2_000_000, delegated_to(pool_a()));
    c.enter(2);
    let before = c.frozen().clone();
    c.block(
        2 * EPOCH_LENGTH + 10,
        Tx {
            certs: vec![delegate(ret(), pool_b())],
            ..Default::default()
        },
    );

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger-snapshot.bin");
    c.ledger.save_snapshot(&path).unwrap();
    let loaded = LedgerState::load_snapshot(&path).expect("own snapshot loads");
    assert_eq!(
        loaded.gov.governance.drep_pulsing_state,
        c.ledger.gov.governance.drep_pulsing_state
    );
    c.ledger = loaded;

    assert_eq!(c.frozen(), &before);
    c.enter(3);
    assert_eq!(c.pv_major(), 10);
}

// ── Where it must not go ────────────────────────────────────────────────────

/// Leader election, rewards and the mark/set/go snapshots keep the stake
/// without deposits.
#[test]
fn deposits_do_not_leak_into_the_stake_snapshots() {
    let mut c = hf_chain(2_040_000, 2_000_000, delegated_to(pool_a()));
    for epoch in 2..=4 {
        // Keep the proposal alive: only the SPO side is under test.
        std::sync::Arc::make_mut(&mut c.ledger.gov.governance)
            .committee_threshold
            .take();
        c.enter(epoch);
        assert_eq!(c.frozen_ada(), (2_140_000, 2_000_000, 4_140_000));
        let s = &c.ledger.epochs.snapshots;
        let filled = [&s.mark, &s.set, &s.go];
        for snap in filled.into_iter().take(epoch as usize - 1) {
            let snap = snap.as_ref().expect("rotated in");
            assert_eq!(snap.pool_stake[&pool_a()], Lovelace(2_040_000 * ADA));
            assert_eq!(snap.pool_stake[&pool_b()], Lovelace(2_000_000 * ADA));
            assert!(
                !snap
                    .stake_distribution
                    .contains_key(&ret().to_typed_hash32()),
                "the return account has no active stake"
            );
        }
    }
    // Leader election in epoch 4 reads the set snapshot.
    let (stake, total) = c
        .ledger
        .pool_distribution_for_slot(4 * EPOCH_LENGTH + 5, &pool_a());
    assert_eq!(
        (stake, total),
        (2_040_000 * ADA, u128::from(4_040_000 * ADA)),
        "leader election stake"
    );
}
