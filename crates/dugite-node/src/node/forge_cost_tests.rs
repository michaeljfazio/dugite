//! What selecting a full block costs on a ledger of mainnet's size, per kind of transaction.
//!
//! A pool filled with cheap txs that change certificate or governance state must not make the
//! forger miss its slot. Run by hand, in release:
//! `cargo nextest run --release -p dugite-node --run-ignored only -E 'test(_cost_on_a_mainnet)' --no-capture`

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use dugite_ledger::state::{DRepRegistration, PoolRegistration, ProposalState};
use dugite_ledger::LedgerState;
use dugite_primitives::address::{Address, BaseAddress, EnterpriseAddress};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::time::{EpochNo, SlotNo};
use dugite_primitives::transaction::*;
use dugite_primitives::value::{AssetName, Lovelace, Value};

use super::forge_snapshot::forge_snapshot;
use super::forge_snapshot::tests::{block_on, slot_config, with_tip_in_epoch_4};
use super::mempool_capacity_tests::{output, params, txin, CONWAY, FUND};

type Key = dugite_crypto::keys::PaymentSigningKey;

const ACCOUNTS: u32 = 1_400_000;
const POOL_DELEGATIONS: u32 = 1_300_000;
const DREP_DELEGATIONS: u32 = 800_000;
const LARGEST_DREP: u32 = 300_000;
const DREPS: u32 = 1_500;
const POOLS: u32 = 3_000;
const PROPOSALS: u32 = 50;
const VOTES_PER_PROPOSAL: u32 = 300;
/// Submitters, each with its own funds, reward account and DRep.
const KEYS: u32 = 600;
/// `maxBlockBodySize` less the framing the node reserves.
const BODY: usize = 90_112 - 1024;
const FEE: u64 = 1_000_000;
const DEPOSIT: u64 = 2_000_000;
const REWARD: u64 = 5_000_000;

fn key(i: u32) -> Key {
    let mut seed = [0x5A; 32];
    seed[..4].copy_from_slice(&i.to_be_bytes());
    Key::from_bytes(&seed).unwrap()
}

fn cred(i: u32) -> Credential {
    Credential::VerificationKey(key(i).verification_key().hash())
}

fn account(i: u32) -> Vec<u8> {
    let mut a = vec![0xE0];
    a.extend_from_slice(key(i).verification_key().hash().as_bytes());
    a
}

fn hash28(i: u32, tag: u8) -> Hash28 {
    dugite_primitives::hash::blake2b_224(&[&i.to_be_bytes()[..], &[tag]].concat())
}

fn anchor() -> Anchor {
    Anchor {
        url: "https://a.io".into(),
        data_hash: Hash32::from_bytes([0x11; 32]),
    }
}

fn proposal(i: u32) -> ProposalProcedure {
    ProposalProcedure {
        deposit: Lovelace(DEPOSIT),
        return_addr: account(i),
        gov_action: GovAction::InfoAction,
        anchor: anchor(),
    }
}

fn live_proposal(i: u32) -> GovActionId {
    GovActionId {
        transaction_id: hash28(i, 0x99).to_hash32_padded(),
        action_index: 0,
    }
}

/// How much there is of each thing in a ledger.
#[derive(Clone, Copy, Debug)]
pub(super) struct Size {
    pub accounts: u32,
    pub pool_delegations: u32,
    pub drep_delegations: u32,
    pub largest_drep: u32,
    pub dreps: u32,
    pub pools: u32,
    pub proposals: u32,
    pub votes_per_proposal: u32,
}

/// Assumed, and not read from the chain.
pub(super) const MAINNET: Size = Size {
    accounts: ACCOUNTS,
    pool_delegations: POOL_DELEGATIONS,
    drep_delegations: DREP_DELEGATIONS,
    largest_drep: LARGEST_DREP,
    dreps: DREPS,
    pools: POOLS,
    proposals: PROPOSALS,
    votes_per_proposal: VOTES_PER_PROPOSAL,
};

/// The DRep of delegator `d`: the first `largest_drep` on DRep 0, the rest falling off as 1/n.
fn drep_of(size: &Size, d: u32) -> u32 {
    if d < size.largest_drep {
        return 0;
    }
    let rest = size.drep_delegations - size.largest_drep;
    let x = f64::from(d - size.largest_drep) / f64::from(rest);
    (f64::from(size.dreps - 1).powf(x) as u32).clamp(1, size.dreps - 1)
}

fn mainnet_sized_ledger() -> LedgerState {
    ledger_of(&MAINNET)
}

pub(super) fn ledger_of(size: &Size) -> LedgerState {
    let mut p = params();
    p.protocol_version_major = 11;
    p.key_deposit = Lovelace(DEPOSIT);
    p.pool_deposit = Lovelace(DEPOSIT);
    p.drep_deposit = Lovelace(DEPOSIT);
    p.gov_action_deposit = Lovelace(DEPOSIT);
    let mut ls = LedgerState::new(p.clone());
    ls.epochs.protocol_params = p;
    let drep_cred = |i: u32| {
        if i < KEYS {
            cred(i)
        } else {
            Credential::VerificationKey(hash28(i, 0xD0))
        }
    };
    let dreps: Vec<Credential> = (0..size.dreps).map(drep_cred).collect();
    let gov = std::sync::Arc::make_mut(&mut ls.gov.governance);
    let mut delegs = vec![Vec::new(); size.dreps as usize];
    for a in 0..size.accounts {
        let c = if a < KEYS {
            cred(a).to_typed_hash32()
        } else {
            hash28(a, 0xAC).to_hash32_padded()
        };
        ls.certs.reward_accounts.insert(c, Lovelace(REWARD));
        ls.certs.stake_key_deposits.insert(c, DEPOSIT);
        if a < size.pool_delegations {
            ls.certs.delegations.insert(c, hash28(a % size.pools, 0x90));
        }
        if a < size.drep_delegations {
            let d = drep_of(size, a) as usize;
            let Credential::VerificationKey(h) = &dreps[d] else {
                unreachable!()
            };
            gov.vote_delegations
                .insert(c, DRep::KeyHash(h.to_hash32_padded()));
            delegs[d].push(c);
        }
    }
    ls.certs.total_stake_key_deposits = u64::from(size.accounts) * DEPOSIT;
    for (credential, delegs) in dreps.iter().zip(delegs) {
        gov.dreps.insert(
            credential.to_typed_hash32(),
            DRepRegistration {
                credential: credential.clone(),
                deposit: Lovelace(DEPOSIT),
                anchor: Some(anchor()),
                registered_epoch: EpochNo(1),
                drep_expiry: EpochNo(100),
                active: true,
                delegs: delegs.into_iter().collect(),
            },
        );
    }
    for i in 0..size.proposals {
        gov.proposals.insert(
            live_proposal(i),
            ProposalState {
                procedure: proposal(i),
                proposed_epoch: EpochNo(3),
                expires_epoch: EpochNo(100),
                yes_votes: 0,
                no_votes: 0,
                abstain_votes: 0,
                submission_index: u64::from(i),
            },
        );
        let votes =
            (0..size.votes_per_proposal).map(|v| (Voter::DRep(dreps[v as usize].clone()), yes()));
        gov.votes_by_action
            .insert(live_proposal(i), votes.collect());
    }
    let pools = std::sync::Arc::make_mut(&mut ls.certs.pool_params);
    for i in 0..size.pools {
        let vrf_keyhash = hash28(i, 0x77).to_hash32_padded();
        ls.certs.vrf_key_hashes.insert(vrf_keyhash, 1);
        ls.certs.pool_deposits.insert(hash28(i, 0x90), DEPOSIT);
        let reg = PoolRegistration {
            pool_id: hash28(i, 0x90),
            vrf_keyhash,
            pledge: Lovelace(0),
            cost: Lovelace(170_000_000),
            margin_numerator: 1,
            margin_denominator: 50,
            reward_account: account(i % KEYS),
            owners: vec![hash28(i, 0xAC)],
            relays: vec![Relay::SingleHostName {
                port: Some(3001),
                dns_name: format!("relay{i}.example.com"),
            }],
            metadata_url: Some("https://example.com/pool.json".into()),
            metadata_hash: Some(vec![0; 32]),
            bls_key: None,
        };
        pools.insert(reg.pool_id, reg);
    }
    for i in 0..KEYS {
        let out = output(address(i), Value::lovelace(FUND));
        ls.utxo.utxo_set.insert(txin(i, 0x10), out);
    }
    ls
}

/// The same with stake, and with the epochs behind it that rewards need, a few slots before the
/// end of an epoch in which the pools made blocks. The blocks here are empty, and one comes every
/// `every` slots of the last epoch.
pub(super) fn ledger_before_an_epoch_change(size: &Size, every: u64) -> LedgerState {
    use dugite_ledger::BlockValidationMode::ApplyOnly;
    let mut ls = ledger_of(size);
    with_tip_in_epoch_4(&mut ls);
    ls.epochs.reserves = Lovelace(6_500_000_000_000_000);
    ls.epochs.treasury = Lovelace(1_700_000_000_000_000);
    let accounts: Vec<Hash32> = ls.certs.reward_accounts.keys().copied().collect();
    let stake = 30_000_000_000_000_000 / u64::from(size.accounts);
    for account in accounts {
        let spread = u64::from(account.as_bytes()[0]) * (stake / 256);
        let stake = Lovelace(stake / 2 + spread);
        ls.certs.stake_distribution.stake_map.insert(account, stake);
    }
    let (mut number, mut prev) = (10, *ls.tip.point.hash().unwrap());
    let mut apply = |ls: &mut LedgerState, slot: u64| {
        number += 1;
        let mut block = super::mempool_state_tests::block(slot, number, prev, &[]);
        block.era = ls.era_at_slot_after_tick(slot);
        prev = block.header.header_hash;
        ls.apply_block(&block, ApplyOnly).unwrap();
    };
    for epoch in 4..=7 {
        let (first, next) = (
            ls.first_slot_of_epoch(epoch),
            ls.first_slot_of_epoch(epoch + 1),
        );
        if epoch > 4 {
            apply(&mut ls, first);
        }
        let pools = (0..size.pools).map(|i| (hash28(i, 0x90), 21_600 / u64::from(size.pools) + 1));
        ls.consensus.epoch_blocks_by_pool = std::sync::Arc::new(pools.collect());
        ls.consensus.epoch_block_count = 21_600;
        let every = if epoch == 7 {
            every
        } else {
            (next - first) / 10
        };
        let mut slot = first + every;
        while slot < next {
            apply(&mut ls, slot);
            slot += every;
        }
    }
    // Some pools end with the epoch.
    for i in 0..size.pools.min(5) {
        ls.certs
            .pending_retirements
            .insert(hash28(i, 0x90), EpochNo(8));
    }
    ls
}

fn address(i: u32) -> Address {
    Address::Enterprise(EnterpriseAddress {
        network: NetworkId::Testnet,
        payment: cred(i),
    })
}

fn yes() -> VotingProcedure {
    VotingProcedure {
        vote: Vote::Yes,
        anchor: None,
    }
}

/// Submitter `i`'s tx: one input, one output, one signature, and `edit`.
fn tx(i: u32, delta: i64, edit: impl FnOnce(&mut TransactionBody)) -> (Transaction, usize) {
    let value = (FUND - FEE).checked_add_signed(delta).unwrap();
    let mut t = Transaction::empty_with_hash(Hash32::ZERO);
    t.era = Era::Conway;
    t.is_valid = true;
    t.body.inputs = vec![txin(i, 0x10)];
    t.body.outputs = vec![output(address(i), Value::lovelace(value))];
    t.body.fee = Lovelace(FEE);
    edit(&mut t.body);
    let decode = |t: &Transaction| {
        let bytes = dugite_serialization::encode_transaction(t);
        let size = bytes.len();
        (
            dugite_serialization::decode_transaction(CONWAY, &bytes).unwrap(),
            size,
        )
    };
    let id = decode(&t).0.hash;
    t.witness_set.vkey_witnesses = vec![VKeyWitness {
        vkey: key(i).verification_key().to_bytes().to_vec(),
        signature: key(i).sign(id.as_bytes()),
    }];
    decode(&t)
}

fn cert(i: u32, delta: i64, c: Certificate) -> (Transaction, usize) {
    tx(i, delta, |b| b.certificates = vec![c])
}

fn payment(i: u32) -> (Transaction, usize) {
    tx(i, 0, |_| {})
}

fn withdrawal(i: u32) -> (Transaction, usize) {
    tx(i, REWARD as i64, |b| {
        b.withdrawals = BTreeMap::from([(account(i), Lovelace(REWARD))]);
    })
}

fn vote_delegation(i: u32) -> (Transaction, usize) {
    let credential = cred(i);
    cert(
        i,
        0,
        Certificate::VoteDelegation {
            credential,
            drep: DRep::Abstain,
        },
    )
}

fn drep_update(i: u32) -> (Transaction, usize) {
    let credential = cred(i);
    cert(
        i,
        0,
        Certificate::UpdateDRep {
            credential,
            anchor: None,
        },
    )
}

fn drep_unregistration(i: u32) -> (Transaction, usize) {
    let (credential, refund) = (cred(i), Lovelace(DEPOSIT));
    cert(
        i,
        DEPOSIT as i64,
        Certificate::UnregDRep { credential, refund },
    )
}

fn stake_deregistration_of_a_withdrawn_account(i: u32) -> (Transaction, usize) {
    tx(i, (REWARD + DEPOSIT) as i64, |b| {
        b.withdrawals = BTreeMap::from([(account(i), Lovelace(REWARD))]);
        let (credential, refund) = (cred(i), Lovelace(DEPOSIT));
        b.certificates = vec![Certificate::ConwayStakeDeregistration { credential, refund }];
    })
}

fn vote(i: u32) -> (Transaction, usize) {
    tx(i, 0, |b| {
        let ballot = BTreeMap::from([(live_proposal(i % PROPOSALS), yes())]);
        b.voting_procedures.insert(Voter::DRep(cred(i)), ballot);
    })
}

fn new_proposal(i: u32) -> (Transaction, usize) {
    tx(i, -(DEPOSIT as i64), |b| {
        b.proposal_procedures = vec![proposal(i)]
    })
}

fn pool_registration(i: u32) -> (Transaction, usize) {
    let pool = PoolParams {
        operator: key(i).verification_key().hash(),
        vrf_keyhash: hash28(i, 0x78).to_hash32_padded(),
        pledge: Lovelace(0),
        cost: Lovelace(1_000_000_000),
        margin: Rational {
            numerator: 1,
            denominator: 10,
        },
        reward_account: account(i),
        pool_owners: vec![key(i).verification_key().hash()],
        relays: vec![],
        pool_metadata: None,
        bls_key: None,
    };
    cert(i, -(DEPOSIT as i64), Certificate::PoolRegistration(pool))
}

fn largest_drep_leaves_then_vote_delegations(i: u32) -> (Transaction, usize) {
    if i == 0 {
        drep_unregistration(0)
    } else {
        vote_delegation(i)
    }
}

/// One tx only: what the walk over the largest DRep's delegators costs by itself.
fn largest_drep_leaves_then_payments(i: u32) -> (Transaction, usize) {
    if i == 0 {
        drep_unregistration(0)
    } else {
        payment(i)
    }
}

type Kind = (&'static str, fn(u32) -> (Transaction, usize));

const KINDS: [Kind; 11] = [
    ("payment", payment),
    ("withdrawal", withdrawal),
    ("vote delegation", vote_delegation),
    ("DRep update", drep_update),
    ("DRep unregistration", drep_unregistration),
    (
        "stake deregistration",
        stake_deregistration_of_a_withdrawn_account,
    ),
    ("vote", vote),
    ("proposal", new_proposal),
    ("pool registration", pool_registration),
    (
        "largest DRep + vote delegs",
        largest_drep_leaves_then_vote_delegations,
    ),
    ("largest DRep + payments", largest_drep_leaves_then_payments),
];

/// The bytes the process has allocated and not freed.
pub(super) fn heap_in_use() -> Option<usize> {
    #[cfg(target_os = "macos")]
    {
        let mut stats: libc::malloc_statistics_t = unsafe { std::mem::zeroed() };
        // SAFETY: a null zone means all zones, and `stats` is a valid place to write to.
        unsafe { libc::malloc_zone_statistics(std::ptr::null_mut(), &mut stats) };
        Some(stats.size_in_use)
    }
    #[cfg(not(target_os = "macos"))]
    None
}

fn median(mut v: Vec<Duration>) -> f64 {
    v.sort();
    v[v.len() / 2].as_secs_f64() * 1000.0
}

#[test]
#[ignore = "a measurement on 1.4M accounts, meaningful in release only"]
fn selection_cost_on_a_mainnet_sized_ledger() {
    let mut ls = mainnet_sized_ledger();
    let slot = with_tip_in_epoch_4(&mut ls);
    let basis = dugite_ledger::validation::Phase2Basis::of(&ls.epochs.protocol_params);
    let config = slot_config();
    let context = (0..5).map(|_| {
        let start = Instant::now();
        std::hint::black_box(ls.mempool_validation_context());
        start.elapsed()
    });
    println!(
        "COST tip context alone: {:.1} ms",
        median(context.collect())
    );
    for (name, make) in KINDS {
        let pool = dugite_mempool::Mempool::new(dugite_mempool::MempoolConfig {
            max_bytes: 1 << 20,
            ..Default::default()
        });
        let mut offered = 0;
        for i in 0..KEYS {
            let (t, size) = make(i);
            pool.add_tx(t.hash, t, size).expect("pooled");
            offered += size;
        }
        assert!(offered > BODY, "{name}: the pool fills the block");
        for count in [100, 500] {
            let mut forged = Vec::new();
            let mut times = Vec::new();
            for _ in 0..5 {
                let start = Instant::now();
                forged = forge_snapshot(
                    &pool,
                    &dugite_ledger::state::ledger_view::LedgerView::tip(&ls),
                    &config,
                    SlotNo(slot),
                    Some(&basis),
                    count,
                    &Default::default(),
                    &|| false,
                );
                times.push(start.elapsed());
            }
            let n = forged.len();
            let ids: Vec<_> = forged.iter().map(|t| t.hash).collect();
            assert_eq!(
                ids,
                pool.tx_hashes_ordered()[..n],
                "{name}: every tx is selected"
            );
            let mut after = ls.clone();
            let block = block_on(&ls, slot, forged);
            let start = Instant::now();
            after
                .apply_block(
                    &block,
                    dugite_ledger::state::BlockValidationMode::ValidateAll,
                )
                .expect("the forged block applies");
            let apply = start.elapsed().as_secs_f64() * 1000.0;
            println!(
                "COST {name:<28} n={n:<4} select={:>8.1} ms  block apply={apply:>8.1} ms",
                median(times)
            );
        }
    }
}

/// Per block of the window: this many outputs created and spent, a full mainnet block's order.
const BLOCK_OUTPUTS: u32 = 600;

/// `blocks` blocks on `ls`, which is at a slot before `slot`.
fn window_of(
    ls: &LedgerState,
    slot: u64,
    blocks: u32,
    catch_up: bool,
) -> dugite_ledger::ledger_seq::LedgerSeq {
    use dugite_ledger::ledger_seq::{LedgerDelta, LedgerSeq};
    use dugite_primitives::time::BlockNo;
    let staked = |block: u32, i: u32| {
        // Staked, so that it moves the stake of an account.
        let address = Address::Base(BaseAddress {
            network: NetworkId::Testnet,
            payment: cred(i),
            stake: Credential::VerificationKey(hash28(KEYS + block * BLOCK_OUTPUTS + i, 0xAC)),
        });
        let mut id = [0u8; 32];
        id[..4].copy_from_slice(&block.to_be_bytes());
        id[4..8].copy_from_slice(&i.to_be_bytes());
        let input = dugite_primitives::transaction::TransactionInput {
            transaction_id: Hash32::from_bytes(id),
            index: 0,
        };
        (input, output(address, Value::lovelace(FUND)))
    };
    let mut seq = LedgerSeq::with_defaults(ls.clone_without_utxos(), 2160);
    seq.set_catchup_mode(catch_up);
    for block in 0..blocks {
        let mut hash = [0xB0; 32];
        hash[..4].copy_from_slice(&block.to_be_bytes());
        let mut delta = LedgerDelta::new(
            SlotNo(slot + u64::from(block)),
            Hash32::from_bytes(hash),
            BlockNo(u64::from(block)),
        );
        let created = (0..BLOCK_OUTPUTS).map(|i| staked(block, i));
        delta.utxo_diff.inserts = created.collect();
        if let Some(previous) = block.checked_sub(1) {
            let spent = (0..BLOCK_OUTPUTS).map(|i| staked(previous, i));
            delta.utxo_diff.deletes = spent.collect();
        }
        seq.push(delta);
    }
    seq
}

/// What a slot battle pays for the state before the newest block: with a new checkpoint, an
/// interval after the last one, and at the bound of `LedgerSeq::state_before_newest`. Then what
/// that bound keeps out of the forge: a whole window without a checkpoint. A rollback right after
/// catching up, and the first checkpoint after it, still pay that.
#[test]
#[ignore = "a measurement on 1.4M accounts, meaningful in release only"]
fn parent_state_cost_on_a_mainnet_sized_ledger() {
    use dugite_ledger::state::ledger_view::ParentState;
    let mut ls = mainnet_sized_ledger();
    let slot = with_tip_in_epoch_4(&mut ls);
    // The per-account maps that are not persistent, so that every rebuild copies them.
    let accounts: Vec<_> = ls.certs.reward_accounts.keys().copied().collect();
    assert_eq!(accounts.len(), ACCOUNTS as usize);
    let stake = &mut ls.certs.stake_distribution.stake_map;
    stake.extend(accounts.iter().map(|a| (*a, Lovelace(REWARD))));
    let scripts = accounts.iter().take(accounts.len() / 10).copied();
    ls.certs.script_stake_credentials.extend(scripts);
    for (name, blocks, catch_up) in [
        ("1 delta", 2u32, false),
        ("99 deltas", 100, true),
        ("300 deltas", 301, true),
        ("2159 deltas, refused by the forge", 2160, true),
    ] {
        let seq = window_of(&ls, slot, blocks, catch_up);
        let times = (0..5).map(|_| {
            let start = Instant::now();
            let (elapsed, tip) = if blocks == 2160 {
                assert!(ParentState::rebuild(&seq).is_none(), "refused");
                let start = Instant::now();
                let state = std::hint::black_box(seq.state_at_index(blocks as usize - 2));
                (start.elapsed(), state.tip.point.slot())
            } else {
                let parent = std::hint::black_box(ParentState::rebuild(&seq));
                let elapsed = start.elapsed();
                let parent = parent.expect("a block to undo");
                (elapsed, parent.state().tip.point.slot())
            };
            assert_eq!(tip, Some(SlotNo(slot + u64::from(blocks) - 2)));
            elapsed
        });
        println!(
            "COST parent state, {name}: {:.1} ms",
            median(times.collect())
        );
    }
}

/// What a local client's acquisition costs, and for how long it keeps block apply and the
/// leadership check from the ledger. Before: the walk under the ledger's read lock, after
/// every block. Now: the copy under the lock, when a client asks, and the walk without it.
///
/// In both parts of an epoch: before the 4k/f mark, and after it, with the reward pulser half
/// way. There the first query for `nesRu` computes the reward update, which the build leaves
/// out. And with 1.4 M and 4 M credentials that hold stake (`stake_map` is copied whole, and
/// has entries for credentials that are not registered).
///
/// First an older block of a full window: its oldest state, one far from every checkpoint, and
/// the one before the tip; and the memory of one state and of four different ones.
#[test]
#[ignore = "a measurement on 1.4M accounts, meaningful in release only"]
fn acquire_cost_on_a_mainnet_sized_ledger() {
    use dugite_ledger::state::reward_pulser::{
        FreeVars, PulsingRewUpdate, RewardEntry, RewardFold, RewardSnapShot,
    };
    use dugite_ledger::state::{PendingRewardUpdate, StakeSnapshot};
    use std::sync::Arc;

    const K: u64 = 2160;
    let mut ls = mainnet_sized_ledger();
    let slot = with_tip_in_epoch_4(&mut ls);
    let delegations: HashMap<Hash32, Hash28> =
        ls.certs.delegations.iter().map(|(c, p)| (*c, *p)).collect();
    let stake: HashMap<Hash32, Lovelace> =
        delegations.keys().map(|c| (*c, Lovelace(FUND))).collect();
    let mut pool_stake: HashMap<Hash28, Lovelace> = HashMap::new();
    for pool in delegations.values() {
        *pool_stake.entry(*pool).or_insert(Lovelace(0)) += Lovelace(FUND);
    }
    let blocks: HashMap<Hash28, u64> = pool_stake.keys().map(|p| (*p, 7)).collect();
    let snapshot = StakeSnapshot {
        delegations: Arc::new(delegations.clone()),
        pool_stake,
        pool_params: ls.certs.pool_params.clone(),
        stake_distribution: Arc::new(stake),
        ..StakeSnapshot::empty(EpochNo(2))
    };
    ls.epochs.snapshots.mark = Some(snapshot.clone());
    ls.epochs.snapshots.set = Some(snapshot.clone());
    ls.epochs.snapshots.go = Some(snapshot);
    ls.epochs.snapshots.bprev_blocks_by_pool = Arc::new(blocks);
    ls.epochs.prev_protocol_params = ls.epochs.protocol_params.clone();
    ls.epochs.prev_protocol_version_major = 11;
    let accounts: Vec<Hash32> = ls.certs.reward_accounts.keys().copied().collect();
    let pulser = PulsingRewUpdate::Pulsing(Box::new(RewardSnapShot {
        fees: dugite_primitives::value::Pot(7),
        protocol_version: (11, 0),
        non_myopic: Default::default(),
        delta_r1: Lovelace(0),
        r: Lovelace(10_000_000_000_000),
        delta_t1: Lovelace(0),
        likelihoods: HashMap::new(),
        leaders: HashMap::new(),
        free_vars: FreeVars {
            addrs_rew: Some(Arc::new(accounts.iter().copied().collect())),
            total_stake: 30_000_000_000_000_000,
            prot_ver: (11, 0),
        },
    }));
    ls.epochs.rupd_monetary = Some(pulser.snapshot().monetary_step());
    ls.epochs.rupd_snapshot = Some(pulser);
    ls.epochs.rupd_pulses = 2 * K;
    ls.epochs.rupd_fold.exact_from_mark = true;
    ls.epochs.rupd_fold.fold = Some(RewardFold::new(&delegations));
    let entry = RewardEntry {
        is_member: true,
        pool_id: hash28(0, 0x90),
        amount: 1,
    };
    ls.epochs.last_applied_rupd = Some(PendingRewardUpdate {
        rewards: accounts.iter().map(|a| (*a, Lovelace(1))).collect(),
        raw_rewards: accounts.iter().map(|a| (*a, vec![entry.clone()])).collect(),
        ..Default::default()
    });
    let scripts = accounts.iter().take(accounts.len() / 10).copied();
    ls.certs.script_stake_credentials.extend(scripts);

    let constants = super::query::QueryConstants::new(None, String::new(), 2, K);
    let params = dugite_consensus::era_history::EraParams {
        epoch_size: 432_000,
        slot_length_ms: 1_000,
        safe_zone: 129_600,
        genesis_window: 129_600,
    };
    let eras = dugite_consensus::EraHistory::from_genesis(params.clone(), params, 0);
    let holders = &mut ls.certs.stake_distribution.stake_map;
    holders.extend(accounts.iter().map(|a| (*a, Lovelace(FUND))));
    let seq = window_of(&ls, slot, K as u32, false);
    for (name, before_tip) in [
        ("the oldest", K as usize),
        ("400 blocks back", 400),
        ("1 block back", 1),
    ] {
        let [mut locked, mut replay, mut walk] = [(); 3].map(|()| Vec::new());
        for _ in 0..5 {
            let start = Instant::now();
            let rebuild = seq.rebuild_before(before_tip);
            locked.push(start.elapsed());
            let start = Instant::now();
            let copy = rebuild.build();
            replay.push(start.elapsed());
            let start = Instant::now();
            std::hint::black_box(constants.state_of(&copy, 0, &eras));
            walk.push(start.elapsed());
        }
        println!(
            "COST acquire, {name}: under the ledger lock {:.1} ms; replay {:.1} ms; walk {:.1} ms",
            median(locked),
            median(replay),
            median(walk)
        );
    }

    // What a held state costs in memory: the first, and four of different blocks, which share
    // nothing with each other.
    let mut held = Vec::new();
    let empty = heap_in_use();
    for before_tip in [0, 1, 400, K as usize] {
        let start = Instant::now();
        let copy = seq.rebuild_before(before_tip).build();
        held.push(constants.state_of(&copy, 0, &eras));
        drop(copy);
        println!(
            "COST acquire, {} held: built in {:.1} ms; heap {}",
            held.len(),
            start.elapsed().as_secs_f64() * 1e3,
            match (empty, heap_in_use()) {
                (Some(empty), Some(now)) =>
                    format!("+{} MB", now.saturating_sub(empty) / 1_000_000),
                _ => "not measured on this system".to_string(),
            }
        );
    }
    drop(held);
    drop(seq);

    for total in [ACCOUNTS, 4_000_000] {
        let more = ACCOUNTS..total;
        let holders = &mut ls.certs.stake_distribution.stake_map;
        holders.extend(more.map(|i| (hash28(i, 0xEE).to_hash32_padded(), Lovelace(FUND))));
        for pulsing in [false, true] {
            let after_mark = (ls.epochs.rupd_snapshot.take(), ls.epochs.rupd_fold.clone());
            if pulsing {
                ls.epochs.rupd_snapshot = after_mark.0.clone();
            } else {
                ls.epochs.rupd_fold = Default::default();
            }
            let [mut whole, mut locked, mut walk, mut first, mut again] =
                [(); 5].map(|()| Vec::new());
            for _ in 0..5 {
                let start = Instant::now();
                let copy = std::hint::black_box(ls.clone_without_utxos());
                whole.push(start.elapsed());
                drop(copy);

                let start = Instant::now();
                let copy = ls.clone_for_queries();
                locked.push(start.elapsed());
                let start = Instant::now();
                let state = std::hint::black_box(constants.state_of(&copy, 0, &eras));
                drop(copy);
                walk.push(start.elapsed());

                for took in [&mut first, &mut again] {
                    let start = Instant::now();
                    let update = state.possible_reward_update.get(&state.snap_go);
                    took.push(start.elapsed());
                    let some = !matches!(
                        *update,
                        super::n2c_query::types::PossibleRewardUpdateSnapshot::SNothing
                    );
                    assert_eq!(some, pulsing, "control: nesRu");
                }
            }
            println!(
                "COST acquire, {total} stake holders, {}: under the ledger lock {:.1} ms (a whole \
                 copy would be {:.1} ms); walk without the lock {:.1} ms; first nesRu query \
                 {:.1} ms, second {:.3} ms",
                if pulsing {
                    "after the mark"
                } else {
                    "before the mark"
                },
                median(locked),
                median(whole),
                median(walk),
                median(first),
                median(again)
            );
            (ls.epochs.rupd_snapshot, ls.epochs.rupd_fold) = after_mark;
        }
    }
}

/// The passes over the UTxO store that a start makes: the address index and the stake
/// distribution one after the other, and both in one pass.
#[test]
#[ignore = "a measurement on 4M outputs, meaningful in release only"]
fn start_passes_cost_on_a_mainnet_sized_utxo_set() {
    use dugite_ledger::UtxoStore;
    for outputs in [1_400_000u32, 4_000_000] {
        let dir = tempfile::tempdir().unwrap();
        let open = || UtxoStore::open(dir.path().join("store")).unwrap();
        {
            let mut store = open();
            store.set_indexing_enabled(false);
            for i in 0..outputs {
                let mut value = Value::lovelace(FUND + u64::from(i));
                if i % 3 == 0 {
                    let asset = AssetName::new(i.to_be_bytes().to_vec()).unwrap();
                    let assets = BTreeMap::from([(asset, 1)]);
                    value.multi_asset.insert(hash28(i % 10_000, 0x01), assets);
                }
                let address = Address::Base(BaseAddress {
                    network: NetworkId::Testnet,
                    payment: Credential::VerificationKey(hash28(i / 2, 0x02)),
                    stake: Credential::VerificationKey(hash28(i % ACCOUNTS, 0xAC)),
                });
                store.insert(txin(i, 0x20), output(address, value));
            }
            store.save_snapshot("cost").unwrap();
        }
        // The one pass compares the stake with `stored`, as a start does with the snapshot's.
        let start = |one_pass: bool, stored: &HashMap<Hash32, Lovelace>| {
            let mut ledger = LedgerState::new(params());
            ledger.certs.stake_distribution.stake_map = stored.clone();
            // Opening reads the snapshot's files, not its entries.
            let mut store = open();
            store.restore_from_snapshot("cost").unwrap();
            let begin = Instant::now();
            let index = if one_pass {
                ledger.attach_utxo_store_and_rebuild_stake(store).unwrap();
                Duration::ZERO
            } else {
                ledger.attach_utxo_store(store).unwrap();
                let index = begin.elapsed();
                ledger.rebuild_stake_distribution();
                index
            };
            let took = begin.elapsed();
            assert_eq!(ledger.utxo.utxo_set.len(), outputs as usize);
            let stake = &ledger.certs.stake_distribution.stake_map;
            assert_eq!(stake.len(), ACCOUNTS.min(outputs) as usize);
            (index, took, stake.clone())
        };
        // One round to warm the file cache, then in turns.
        let stored = start(false, &HashMap::new()).2;
        let [mut index, mut two, mut one]: [Vec<Duration>; 3] = [(); 3].map(|()| Vec::new());
        for _ in 0..3 {
            let (first, both, _) = start(false, &stored);
            index.push(first);
            two.push(both);
            one.push(start(true, &stored).1);
        }
        println!(
            "COST start, {outputs} outputs: two passes {:.0} ms (the index {:.0} ms), one pass \
             with the comparison {:.0} ms",
            median(two),
            median(index),
            median(one)
        );
    }
}

/// The bytes of a Dijkstra mempool: two blocks of 64 512 bytes and two endorser blocks.
const DIJKSTRA_POOL: usize = 25_294_848;

/// What a full pass costs over a pool with the room for two endorser blocks: a sweep after a
/// block, a revalidation after a rollback, the selection for a block, and the copy that a client
/// or the fetching of an endorser block takes.
#[test]
#[ignore = "a measurement on a pool of 25 MB, meaningful in release only"]
fn revalidation_cost_of_a_dijkstra_sized_pool() {
    use super::forge_snapshot::sync_pool;
    let mut ls = mainnet_sized_ledger();
    let slot = with_tip_in_epoch_4(&mut ls);
    let basis = dugite_ledger::validation::Phase2Basis::of(&ls.epochs.protocol_params);
    let config = slot_config();
    let ms = |start: Instant| start.elapsed().as_secs_f64() * 1000.0;
    for datum in [0, 15_000] {
        let empty = heap_in_use();
        let room = dugite_mempool::TxMeasure {
            bytes: 12 * 1024 * 1024,
            ..Default::default()
        };
        let mut pp = ls.epochs.protocol_params.clone();
        pp.max_block_body_size = 65_536;
        let pool = std::sync::Arc::new(dugite_mempool::Mempool::new(Default::default()));
        pool.update_capacity_from_params(&pp, Era::Conway, room);
        assert_eq!(pool.capacity_measure().bytes, DIJKSTRA_POOL as u64);
        let mut slowest = Duration::ZERO;
        let mut i = 0;
        loop {
            let (t, size) = payment_with_datum(i, datum);
            let out = output(address(i), Value::lovelace(FUND));
            ls.utxo.utxo_set.insert(txin(i, 0x10), out);
            let start = Instant::now();
            if pool.add_tx(t.hash, t, size).is_err() {
                break;
            }
            slowest = slowest.max(start.elapsed());
            i += 1;
        }
        let heap = empty
            .zip(heap_in_use())
            .map(|(a, b)| b.saturating_sub(a) >> 20);
        println!("COST pool of {i} txs: {heap:?} MiB of heap (with their inputs), slowest insert {slowest:?}");

        for _ in 0..3 {
            let start = Instant::now();
            assert!(sync_pool(&pool, &ls, ls.era, slot, &config, false).is_empty());
            println!("COST sweep after a block {:>8.0} ms", ms(start));
        }
        let start = Instant::now();
        let copy = pool.snapshot();
        println!("COST copy of {} txs {:>8.0} ms", copy.txs.len(), ms(start));
        drop(copy);
        let start = Instant::now();
        let forged = forge_snapshot(
            &pool,
            &dugite_ledger::state::ledger_view::LedgerView::tip(&ls),
            &config,
            SlotNo(slot),
            Some(&basis),
            usize::MAX,
            &Default::default(),
            &|| false,
        );
        println!(
            "COST selection of {} txs {:>8.0} ms",
            forged.len(),
            ms(start)
        );
        let window = futures::executor::block_on(pool.begin_sync());
        let start = Instant::now();
        let gone = sync_pool(&pool, &ls, ls.era, slot, &config, false);
        println!("COST pass after a rollback {:>8.0} ms", ms(start));
        assert!(gone.is_empty());
        drop(window);
        // Every tx loses its input.
        for j in 0..i {
            ls.utxo.utxo_set.remove(&txin(j, 0x10));
        }
        let start = Instant::now();
        let gone = sync_pool(&pool, &ls, ls.era, slot, &config, false);
        println!(
            "COST sweep that removes {} {:>8.0} ms",
            gone.len(),
            ms(start)
        );
        assert!(pool.is_empty());
    }
}

/// A payment whose output has a datum of this many bytes, unless it is 0.
fn payment_with_datum(i: u32, bytes: usize) -> (Transaction, usize) {
    tx(i, 0, |b| {
        if bytes > 0 {
            b.outputs[0].datum = OutputDatum::InlineDatum {
                data: PlutusData::List(vec![PlutusData::Bytes(vec![7; 64]); bytes / 66]),
                raw_cbor: None,
            };
        }
    })
}
