//! Chains of unconfirmed transactions.
//!
//! Haskell validates each new tx against the mempool's own ledger state, the
//! chain's ledger with every mempool tx already applied (ouroboros-consensus
//! release-ouroboros-consensus-5.4.0.1 `Mempool/Impl/Common.hs` L137-143,
//! `validateNewTransaction` L383-399), so a tx spending an unconfirmed output
//! is admitted however deep the chain. The only bound is the capacity
//! (`Mempool/Update.hs` L423-425).
//!
//! With the depth cap gone, the pool's own limits bound a chain: at most
//! `max_transactions` txs, each at most `maxTxSize` bytes, `max_bytes` in all.
//! Every path a chain touches must stay linear in the pool's size; the last
//! test fills the whole pool with one chain and times each of them.

use dugite_ledger::utxo::{CompositeUtxoView, UtxoLookup, UtxoSet};
use dugite_mempool::{Mempool, MempoolConfig, MempoolError, MempoolRemoveReason};
use dugite_primitives::address::{Address, ByronAddress};
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{
    OutputDatum, Transaction, TransactionInput, TransactionOutput,
};
use dugite_primitives::value::{Lovelace, Value};
use std::collections::HashSet;
use std::time::{Duration, Instant};

fn hash(tag: u8, n: u32) -> Hash32 {
    let mut b = [0u8; 32];
    b[0] = tag;
    b[28..32].copy_from_slice(&n.to_be_bytes());
    Hash32::from_bytes(b)
}

fn output() -> TransactionOutput {
    TransactionOutput {
        address: Address::Byron(ByronAddress {
            payload: vec![0; 32],
        }),
        value: Value::lovelace(1_000_000),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

/// A tx with id `id` spending `input`, with one output.
fn tx_spending(id: Hash32, input: TransactionInput) -> Transaction {
    let mut tx = Transaction::empty_with_hash(id);
    tx.body.inputs = vec![input];
    tx.body.outputs = vec![output()];
    tx.body.fee = Lovelace(200_000);
    tx
}

fn out0(id: Hash32) -> TransactionInput {
    TransactionInput {
        transaction_id: id,
        index: 0,
    }
}

/// Admit a chain of `len` txs through `Mempool::add_tx`: tx 1 spends a
/// confirmed output, tx k spends output 0 of tx k-1. Returns the ids in order,
/// or the first refusal with its position.
fn admit_chain(
    mempool: &Mempool,
    tag: u8,
    len: u32,
    size: usize,
) -> Result<Vec<Hash32>, (u32, MempoolError)> {
    let mut ids = Vec::new();
    let mut input = out0(hash(0xff, u32::from(tag)));
    for n in 1..=len {
        let id = hash(tag, n);
        mempool
            .add_tx(id, tx_spending(id, input), size)
            .map_err(|e| (n, e))?;
        ids.push(id);
        input = out0(id);
    }
    Ok(ids)
}

/// RED on main at tx 6 (`VirtualChainTooDeep { depth: 5, max: 5 }`).
#[test]
fn an_eight_tx_chain_is_fully_admitted() {
    let mempool = Mempool::new(MempoolConfig::default());
    let ids = admit_chain(&mempool, 1, 8, 300).unwrap_or_else(|(n, e)| {
        panic!("chained tx {n} of 8 was refused: {e}");
    });
    assert_eq!(mempool.len(), 8);
    for id in &ids {
        assert!(mempool.contains(id));
    }
    // The forge takes them parent first.
    let block: Vec<Hash32> = mempool
        .get_txs_for_block(100, 1_000_000)
        .iter()
        .map(|t| t.hash)
        .collect();
    assert_eq!(block, ids);
}

/// Evicting the root of a chain evicts every descendant (their inputs are
/// gone), and every capacity counter returns to empty. Mining the root keeps
/// them: their input now resolves on-chain.
#[test]
fn a_removed_parent_evicts_all_descendants() {
    let mempool = Mempool::new(MempoolConfig::default());
    let ids = admit_chain(&mempool, 2, 8, 300).expect("chain admitted");
    let removed = mempool.remove_tx_with_reason(&ids[0], MempoolRemoveReason::Evicted);
    assert!(removed.is_some());
    for (i, id) in ids.iter().enumerate() {
        assert!(!mempool.contains(id), "tx {} survived its parent", i + 1);
    }
    assert_eq!(mempool.len(), 0);
    assert_eq!(mempool.total_bytes(), 0);
    assert_eq!(mempool.virtual_utxo_count(), 0);
    assert_eq!(mempool.claimed_inputs_count(), 0);

    // From the middle: only the descendants of the removed tx go.
    let ids = admit_chain(&mempool, 3, 8, 300).expect("chain admitted");
    mempool.remove_tx_with_reason(&ids[3], MempoolRemoveReason::Evicted);
    assert_eq!(mempool.len(), 3);
    assert!(ids[..3].iter().all(|id| mempool.contains(id)));

    // Mined: the children stay.
    mempool.remove_tx_with_reason(&ids[0], MempoolRemoveReason::Mined);
    assert_eq!(mempool.len(), 2);
    assert!(mempool.contains(&ids[1]) && mempool.contains(&ids[2]));
}

/// A tx whose parent is left out of a forged block (TTL expired at the forge
/// slot) is left out too: without its parent its input does not exist, and
/// the block would be invalid.
#[test]
fn a_child_of_a_tx_left_out_of_a_block_is_left_out_too() {
    let mempool = Mempool::new(MempoolConfig::default());
    let parent_id = hash(6, 1);
    let mut parent = tx_spending(parent_id, out0(hash(0xff, 6)));
    parent.body.ttl = Some(SlotNo(100));
    mempool.add_tx(parent_id, parent, 300).unwrap();
    let child_id = hash(6, 2);
    mempool
        .add_tx(child_id, tx_spending(child_id, out0(parent_id)), 300)
        .unwrap();
    let unrelated_id = hash(6, 3);
    mempool
        .add_tx(
            unrelated_id,
            tx_spending(unrelated_id, out0(hash(0xfe, 6))),
            300,
        )
        .unwrap();

    let block: Vec<Hash32> = mempool
        .get_txs_for_block_with_ex_units_at(100, 1_000_000, u64::MAX, u64::MAX, Some(SlotNo(100)))
        .iter()
        .map(|t| t.hash)
        .collect();
    assert_eq!(
        block,
        vec![unrelated_id],
        "neither the parent nor its child"
    );
}

/// One chain fills the whole pool (the default `max_transactions`, 16 384),
/// and every path a chain touches stays linear in it:
///
/// - admission: each add records one edge per input, no ancestor walk;
/// - the cascade on removing the root visits each descendant once;
/// - the new-block revalidation (`Mempool::revalidate_all`, driven the way
///   `post_block_apply_updates` drives it: one virtual-UTxO snapshot, then
///   one validity check per tx against the ledger UTxO plus that snapshot)
///   checks each tx once, both when the block mines the root (all children
///   stay) and when it spends the root's input (the head is evicted and the
///   cascade takes the rest).
///
/// The bounds are generous (debug build, shared CI runners); a quadratic
/// variant of any path costs ~16 384x a linear one and blows through them.
#[test]
fn a_chain_filling_the_pool_stays_linear_on_every_path() {
    let config = MempoolConfig::default();
    let cap = config.max_transactions;
    let n = cap as u32;

    // Admission, up to the pool's own limit. One add on top of a chain of
    // depth D must not cost more as D grows: the last `WINDOW` adds (depth
    // ~16 000) are timed against the first `WINDOW` (depth < 1 024).
    const WINDOW: u32 = 1024;
    let mempool = Mempool::new(config.clone());
    let mut ids = Vec::with_capacity(cap);
    let mut input = out0(hash(0xff, 8));
    let (mut first, mut last) = (Duration::ZERO, Duration::ZERO);
    let start = Instant::now();
    for k in 1..=n {
        let id = hash(8, k);
        let t = Instant::now();
        mempool
            .add_tx(id, tx_spending(id, input), 300)
            .unwrap_or_else(|e| panic!("chained tx {k} of {n} was refused: {e}"));
        if k <= WINDOW {
            first += t.elapsed();
        } else if k > n - WINDOW {
            last += t.elapsed();
        }
        ids.push(id);
        input = out0(id);
    }
    let admit = start.elapsed();
    assert_eq!(mempool.len(), cap);
    // The pool is full: the count, not the depth, refuses the next link.
    let next = hash(8, n + 1);
    assert!(mempool
        .add_tx(next, tx_spending(next, out0(ids[ids.len() - 1])), 300)
        .is_err());
    assert_eq!(mempool.len(), cap);

    // What the node's admission path copies per submission at this size.
    let start = Instant::now();
    let snapshot_len = mempool.virtual_utxo_snapshot().len();
    let snapshot = start.elapsed();
    assert_eq!(snapshot_len, cap);

    // New block mines the root: its output is now on-chain, every child stays.
    mempool.remove_tx_with_reason(&ids[0], MempoolRemoveReason::Mined);
    let mut ledger = UtxoSet::new();
    ledger.insert(out0(ids[0]), output());
    let start = Instant::now();
    let view = CompositeUtxoView::new(&ledger, mempool.virtual_utxo_snapshot());
    let removed = mempool.revalidate_all(|tx| tx.body.inputs.iter().all(|i| view.contains(i)));
    let reval_keep = start.elapsed();
    assert!(removed.is_empty(), "a mined root evicted {}", removed.len());
    assert_eq!(mempool.len(), cap - 1);

    // New block spends the root's output elsewhere: the head is invalid, and
    // the cascade takes every descendant.
    let consumed: HashSet<TransactionInput> = [out0(ids[0])].into_iter().collect();
    let ledger = UtxoSet::new();
    let start = Instant::now();
    let view = CompositeUtxoView::new(&ledger, mempool.virtual_utxo_snapshot());
    let removed = mempool.revalidate_all(|tx| {
        !tx.body.inputs.iter().any(|i| consumed.contains(i))
            && tx.body.inputs.iter().all(|i| view.contains(i))
    });
    let reval_evict = start.elapsed();
    assert_eq!(removed, vec![ids[1]]);
    assert_eq!(mempool.len(), 0);
    assert_eq!(mempool.virtual_utxo_count(), 0);
    assert_eq!(mempool.claimed_inputs_count(), 0);

    // The cascade alone, on a fresh full chain.
    let ids = admit_chain(&mempool, 9, n, 300).expect("chain admitted");
    let start = Instant::now();
    mempool.remove_tx_with_reason(&ids[0], MempoolRemoveReason::Evicted);
    let cascade = start.elapsed();
    assert_eq!(mempool.len(), 0);
    assert_eq!(mempool.virtual_utxo_count(), 0);

    eprintln!(
        "chain of {n}: admit {admit:?} (first {WINDOW} adds {first:?}, last {WINDOW} \
         {last:?}); virtual-UTxO snapshot {snapshot:?}; revalidate (root mined) \
         {reval_keep:?}; revalidate (root spent, cascade) {reval_evict:?}; cascade on \
         root removal {cascade:?}"
    );
    assert!(admit < Duration::from_secs(10), "admission took {admit:?}");
    assert!(
        last <= first * 8 + Duration::from_millis(50),
        "the last {WINDOW} adds took {last:?}, the first {WINDOW} {first:?}: \
         an add costs more on a deeper chain"
    );
    assert!(
        reval_keep < Duration::from_secs(2),
        "revalidation took {reval_keep:?}"
    );
    assert!(
        reval_evict < Duration::from_secs(2),
        "revalidation with eviction took {reval_evict:?}"
    );
    assert!(cascade < Duration::from_secs(2), "cascade took {cascade:?}");
}
