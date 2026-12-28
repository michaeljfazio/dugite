//! Threading a tx through a block under assembly must cost what the tx touches, not what the
//! chain holds: the forger does it in its slot, for a block full of txs that anyone can send.
//!
//! Counted in bytes allocated, not in time. A persistent map copies one path per change, a few
//! KiB that grow with the logarithm of its size; a copied registry of 100 000 entries is
//! megabytes. This file is its own binary because it replaces the global allocator.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;

use dugite_ledger::state::block_sequence::BlockSequence;
use dugite_ledger::state::{DRepRegistration, PoolRegistration, ProposalState};
use dugite_ledger::utxo::UtxoSet;
use dugite_ledger::LedgerState;
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224, Hash28, Hash32};
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::EpochNo;
use dugite_primitives::transaction::*;
use dugite_primitives::value::Lovelace;

struct Counting;

thread_local!(static BYTES: Cell<usize> = const { Cell::new(0) });

// SAFETY: every call is forwarded to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = BYTES.try_with(|b| b.set(b.get() + layout.size()));
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn id(i: u32) -> Hash28 {
    blake2b_224(&i.to_be_bytes())
}

fn cred(i: u32) -> Credential {
    Credential::VerificationKey(id(i))
}

fn account(i: u32) -> Vec<u8> {
    [&[0xE0][..], id(i).as_bytes()].concat()
}

fn proposal() -> ProposalProcedure {
    ProposalProcedure {
        deposit: Lovelace(1),
        return_addr: account(1),
        gov_action: GovAction::InfoAction,
        anchor: Anchor {
            url: String::new(),
            data_hash: Hash32::ZERO,
        },
    }
}

fn live(i: u32) -> GovActionId {
    GovActionId {
        transaction_id: id(i).to_hash32_padded(),
        action_index: 0,
    }
}

/// `n` of everything: accounts (all delegated to DRep 0), DReps, pools (all retiring and
/// re-registered), proposals.
fn ledger(n: u32, params: &ProtocolParameters) -> LedgerState {
    let mut ls = LedgerState::new(params.clone());
    ls.era = Era::Conway;
    let gov = Arc::make_mut(&mut ls.gov.governance);
    let pools = Arc::make_mut(&mut ls.certs.pool_params);
    for i in 0..n {
        let key = cred(i).to_typed_hash32();
        ls.certs.reward_accounts.insert(key, Lovelace(5));
        ls.certs.stake_key_deposits.insert(key, 2);
        ls.certs.delegations.insert(key, id(0));
        let drep = DRep::KeyHash(cred(0).to_typed_hash32());
        gov.vote_delegations.insert(key, drep);
        let registration = DRepRegistration {
            credential: cred(i),
            deposit: Lovelace(1),
            anchor: None,
            registered_epoch: EpochNo(0),
            drep_expiry: EpochNo(20),
            active: true,
            delegs: Default::default(),
        };
        gov.dreps.insert(key, registration);
        let state = ProposalState {
            procedure: proposal(),
            proposed_epoch: EpochNo(0),
            expires_epoch: EpochNo(20),
            yes_votes: 0,
            no_votes: 0,
            abstain_votes: 0,
            submission_index: u64::from(i),
        };
        gov.proposals.insert(live(i), state);
        let pool = PoolRegistration {
            pool_id: id(i),
            vrf_keyhash: key,
            pledge: Lovelace(0),
            cost: Lovelace(0),
            margin_numerator: 0,
            margin_denominator: 1,
            reward_account: account(i),
            owners: vec![],
            relays: vec![],
            metadata_url: None,
            metadata_hash: None,
            bls_key: None,
        };
        ls.certs.vrf_key_hashes.insert(key, 1);
        ls.certs.pending_retirements.insert(id(i), EpochNo(9));
        ls.certs.future_pool_params.insert(id(i), pool.clone());
        pools.insert(id(i), pool);
    }
    let everyone = (0..n).map(|i| cred(i).to_typed_hash32()).collect();
    let largest = cred(0).to_typed_hash32();
    gov.dreps.get_mut(&largest).unwrap().delegs = everyone;
    ls
}

fn cert(c: Certificate) -> TransactionBody {
    TransactionBody {
        certificates: vec![c],
        ..Default::default()
    }
}

fn new_pool(i: u32) -> TransactionBody {
    cert(Certificate::PoolRegistration(PoolParams {
        operator: id(i),
        vrf_keyhash: id(i).to_hash32_padded(),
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
    }))
}

const MEASURED: u32 = 4;

type Kind = (&'static str, fn(u32) -> TransactionBody);

const KINDS: [Kind; 10] = [
    ("withdrawal", |i| {
        let mut b = TransactionBody::default();
        b.withdrawals.insert(account(i), Lovelace(5));
        b
    }),
    ("vote delegation away from the largest DRep", |i| {
        cert(Certificate::VoteDelegation {
            credential: cred(i),
            drep: DRep::Abstain,
        })
    }),
    ("stake deregistration", |i| {
        cert(Certificate::ConwayStakeDeregistration {
            credential: cred(i),
            refund: Lovelace(2),
        })
    }),
    ("DRep update", |i| {
        cert(Certificate::UpdateDRep {
            credential: cred(i),
            anchor: None,
        })
    }),
    ("DRep unregistration", |i| {
        cert(Certificate::UnregDRep {
            credential: cred(i),
            refund: Lovelace(1),
        })
    }),
    ("the largest DRep leaving", |i| {
        cert(Certificate::UnregDRep {
            credential: cred(if i == MEASURED { 0 } else { i }),
            refund: Lovelace(1),
        })
    }),
    ("vote", |i| {
        let yes = VotingProcedure {
            vote: Vote::Yes,
            anchor: None,
        };
        let mut b = TransactionBody::default();
        b.voting_procedures
            .insert(Voter::DRep(cred(i)), [(live(i), yes)].into());
        b
    }),
    ("proposal", |_| TransactionBody {
        proposal_procedures: vec![proposal()],
        ..Default::default()
    }),
    ("new pool", |i| new_pool(1_000_000 + i)),
    ("pool re-registration", new_pool),
];

/// Bytes allocated by the context and the acceptance of the last tx of [`MEASURED`] of a kind
/// (the first ones pay for the one copy of the state that a block makes).
fn bytes_per_accept(
    ls: &LedgerState,
    params: &ProtocolParameters,
    kind: &str,
    body: impl Fn(u32) -> TransactionBody,
) -> usize {
    let mut seq = BlockSequence::new(ls, params, 10);
    let mut spent = 0;
    for i in 1..=MEASURED {
        let mut tx = Transaction::empty_with_hash(id(2_000_000 + i).to_hash32_padded());
        tx.era = Era::Conway;
        tx.is_valid = true;
        tx.body = body(i);
        let before = BYTES.with(Cell::get);
        drop(seq.context(&tx));
        seq.accept(&tx, &UtxoSet::new()).expect(kind);
        spent = BYTES.with(Cell::get) - before;
    }
    spent
}

#[test]
fn accepting_a_tx_copies_as_much_with_1k_as_with_100k_of_everything() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 11;
    let (small, large) = (ledger(1_000, &params), ledger(100_000, &params));
    // Less than one byte per entry of the large ledger, and room for the extra levels of the
    // persistent maps.
    const EXTRA: usize = 64 * 1024;
    let mut over = Vec::new();
    for kind in KINDS {
        let at_1k = bytes_per_accept(&small, &params, kind.0, kind.1);
        let at_100k = bytes_per_accept(&large, &params, kind.0, kind.1);
        println!("{}: {at_1k} B with 1k, {at_100k} B with 100k", kind.0);
        assert!(at_1k > 0, "{} is measured", kind.0);
        if at_100k > at_1k + EXTRA {
            over.push(format!("{}: {at_1k} B -> {at_100k} B", kind.0));
        }
    }
    assert!(over.is_empty(), "work grows with the chain: {over:#?}");
}

/// What undoing a tx needs of a pool is copied once per pool, not once per certificate: a tx can
/// retire one pool hundreds of times, and a pool's owners and relays are its operator's choice.
#[test]
fn many_certificates_of_one_large_pool_copy_it_once() {
    const OWNERS: u32 = 10_000;
    const CERTIFICATES: usize = 450;
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 11;
    let mut ls = ledger(10, &params);
    let large = Arc::make_mut(&mut ls.certs.pool_params)
        .get_mut(&id(0))
        .unwrap();
    large.owners = (0..OWNERS).map(id).collect();
    let one_copy = std::mem::size_of_val(&large.owners[..]);
    let retired = |times: usize| {
        let retirement = Certificate::PoolRetirement {
            pool_hash: id(0),
            epoch: 3,
        };
        bytes_per_accept(&ls, &params, "retirements", |_| TransactionBody {
            certificates: vec![retirement.clone(); times],
            ..Default::default()
        })
    };
    let (once, often) = (retired(1), retired(CERTIFICATES));
    println!("retirements of a {one_copy} B pool: {once} B for 1, {often} B for {CERTIFICATES}");
    assert!(once > one_copy, "the pool is copied to undo the tx");
    assert!(often < once + one_copy, "{once} B -> {often} B");
}
