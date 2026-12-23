//! What the checkpoints of the `LedgerSeq` cost and save on a ledger of mainnet's size, with real
//! blocks: time to rebuild a state, to store a checkpoint, to apply the block after it, and the
//! memory they hold. A measurement, run by hand in release:
//! `cargo nextest run --release -p dugite-ledger --test checkpoint_cost --run-ignored only --no-capture`
//!
//! This file is its own binary because it replaces the global allocator.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::hint::black_box;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

#[path = "common/cert_block.rs"]
mod cert_block;
use cert_block::*;
use dugite_ledger::ledger_seq::LedgerSeq;
use dugite_ledger::state::reward_pulser::RewardEntry;
use dugite_ledger::state::{BlockValidationMode, PendingRewardUpdate};
use dugite_ledger::LedgerState;
use dugite_primitives::address::{Address, BaseAddress};
use dugite_primitives::credentials::Credential;
use dugite_primitives::network::NetworkId;
use dugite_primitives::transaction::*;
use dugite_primitives::value::Lovelace;

struct Counting;

/// Bytes ever allocated, and bytes ever freed.
static ALLOCATED: AtomicUsize = AtomicUsize::new(0);
static FREED: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call is forwarded to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATED.fetch_add(layout.size(), Ordering::Relaxed);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        FREED.fetch_add(layout.size(), Ordering::Relaxed);
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const ACCOUNTS: u32 = 1_400_000;
const K: u64 = 2160;
const TXS_PER_BLOCK: u32 = 100;
/// Blocks after the window is full.
const AT_TIP: u32 = 310;

fn held() -> usize {
    ALLOCATED.load(Ordering::Relaxed) - FREED.load(Ordering::Relaxed)
}

fn mib(bytes: usize) -> f64 {
    bytes as f64 / f64::from(1 << 20)
}

/// Milliseconds and allocated MiB of `f`.
fn cost<T>(f: impl FnOnce() -> T) -> (T, f64, f64) {
    let (bytes, start) = (ALLOCATED.load(Ordering::Relaxed), Instant::now());
    let value = f();
    let ms = start.elapsed().as_secs_f64() * 1000.0;
    let allocated = ALLOCATED.load(Ordering::Relaxed) - bytes;
    (value, ms, mib(allocated))
}

fn staked(i: u32, account: u32, lovelace: u64) -> TransactionOutput {
    let mut out = output(i, lovelace);
    out.address = Address::Base(BaseAddress {
        network: NetworkId::Testnet,
        payment: cred(i),
        stake: Credential::VerificationKey(id("account", account)),
    });
    out
}

/// Transaction `i` spends an output of one account and pays two others.
fn payment(i: u32) -> Transaction {
    tx(i, &[], 0, |body| {
        let half = body.outputs[0].value.coin.0 / 2;
        let to = |n: u32| 1 + (i * 7 + n) % (ACCOUNTS - 1);
        body.outputs = vec![staked(i, to(1), half), staked(i, to(2), half)];
    })
}

struct Applied {
    apply: (f64, f64),
    push: (f64, f64),
}

fn next(ls: &mut LedgerState, seq: &mut LedgerSeq, number: u32) -> Applied {
    let txs = (0..TXS_PER_BLOCK).map(|n| payment(number * TXS_PER_BLOCK + n));
    let block = next_block(ls, txs.collect());
    let (delta, ms, allocated) =
        cost(|| ls.apply_block_with_delta(&block, BlockValidationMode::ValidateAll));
    let apply = (ms, allocated);
    let delta = delta.expect("the block applies");
    let ((), ms, allocated) = cost(|| seq.push(delta));
    let push = (ms, allocated);
    Applied { apply, push }
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

#[test]
#[ignore = "a measurement on 1.4M accounts, meaningful in release only"]
fn checkpoint_cost_on_a_mainnet_sized_ledger() {
    let mut ls = ledger(Size {
        submitters: 20,
        accounts: ACCOUNTS,
        drep_delegations: 800_000,
        largest_drep: 300_000,
        dreps: 1_500,
        pools: 3_000,
        proposals: 50,
    });
    // The per-account maps that are not persistent: a clone of the state copies them whole.
    let accounts: Vec<_> = ls.certs.reward_accounts.keys().copied().collect();
    let stake = &mut ls.certs.stake_distribution.stake_map;
    stake.extend(accounts.iter().map(|a| (*a, Lovelace(FUND))));
    let scripts = accounts.iter().take(accounts.len() / 10).copied();
    ls.certs.script_stake_credentials.extend(scripts);
    let last = K as u32 + AT_TIP;
    for i in 0..=last * TXS_PER_BLOCK {
        ls.utxo
            .utxo_set
            .insert(funds(i), staked(i, 1 + i % (ACCOUNTS - 1), FUND));
    }
    let epoch = ls.epoch;

    let mut seq = LedgerSeq::with_defaults(ls.clone_without_utxos(), K);
    seq.set_catchup_mode(true);
    for number in 0..K as u32 {
        next(&mut ls, &mut seq, number);
    }
    assert_eq!(seq.len() as u64, K, "a full window");
    let (state, ms, _) = cost(|| seq.state_at_index(K as usize - 2));
    println!("COST rebuild without a checkpoint, 2159 deltas: {ms:.1} ms");
    drop(black_box(state));

    seq.set_catchup_mode(false);
    let before = held();
    let (mut plain, mut stored, mut after) = (Vec::new(), Vec::new(), Vec::new());
    // What the blocks themselves leave behind (the ledger gains outputs), per block.
    let (mut early, mut growth) = (0, 0.0);
    for number in K as u32..last {
        let since = number - K as u32;
        let applied = next(&mut ls, &mut seq, number);
        match since {
            0 => println!(
                "COST first checkpoint after catching up: push {:.1} ms, {:.1} MiB allocated",
                applied.push.0, applied.push.1
            ),
            100 | 200 | 300 => stored.push(applied),
            1 | 101 | 201 | 301 => after.push(applied),
            _ => plain.push(applied),
        }
        match since {
            1 => early = held(),
            99 => growth = (mib(held()) - mib(early)) / 98.0,
            _ => {}
        }
        if since == 0 || since == 200 {
            // Nothing to apply here: a rebuild of the newest state is the copy alone.
            let (state, ms, allocated) = cost(|| seq.tip_state());
            println!("COST copy of a checkpoint: {ms:.1} ms, {allocated:.1} MiB allocated");
            drop(black_box(state));
            println!(
                "COST memory with {} checkpoint(s) more: {:.1} MiB",
                since / 100 + 1,
                mib(held()) - mib(before) - growth * f64::from(since)
            );
        }
        if since == 299 {
            let (state, ms, _) = cost(|| seq.state_at_index(K as usize - 2));
            println!("COST rebuild an interval after a checkpoint: {ms:.1} ms");
            drop(black_box(state));
        }
    }
    assert_eq!(ls.epoch, epoch, "no epoch boundary among the blocks");
    type Part = fn(&Applied) -> f64;
    let parts: [(&str, Part); 4] = [
        ("apply ms", |a| a.apply.0),
        ("apply MiB allocated", |a| a.apply.1),
        ("push ms", |a| a.push.0),
        ("push MiB allocated", |a| a.push.1),
    ];
    for (name, blocks) in [
        ("any other block", &plain),
        ("block that stores a checkpoint", &stored),
        ("block after it", &after),
    ] {
        for (part, get) in parts {
            let values: Vec<f64> = blocks.iter().map(get).collect();
            let worst = values.iter().copied().fold(0.0, f64::max);
            println!(
                "COST {name} (n={}), {part}: median {:.2}, worst {worst:.2}",
                values.len(),
                median(values)
            );
        }
    }

    // A window anchored anew at the tip also carries the reward update of the last boundary.
    let entry = RewardEntry {
        is_member: true,
        pool_id: id("pool", 0),
        amount: 1,
    };
    ls.epochs.last_applied_rupd = Some(PendingRewardUpdate {
        rewards: accounts.iter().map(|a| (*a, Lovelace(1))).collect(),
        raw_rewards: accounts
            .iter()
            .map(|a| (*a, vec![entry.clone()]))
            .collect::<HashMap<_, _>>(),
        ..Default::default()
    });
    let seq = LedgerSeq::with_defaults(ls.clone_without_utxos(), K);
    let (state, ms, allocated) = cost(|| seq.tip_state());
    println!("COST copy with an applied reward update: {ms:.1} ms, {allocated:.1} MiB allocated");
    drop(black_box(state));
}
