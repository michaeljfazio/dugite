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

use crate::probe::{reset_work, work_done};
use crate::{Mempool, MempoolConfig, MempoolError, MempoolRemoveReason};
use dugite_ledger::utxo::{CompositeUtxoView, UtxoLookup, UtxoSet};
use dugite_primitives::address::{Address, ByronAddress};
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{
    OutputDatum, Transaction, TransactionInput, TransactionOutput,
};
use dugite_primitives::value::{Lovelace, Value};
use std::collections::HashSet;

/// The default config with the byte, ExUnits and reference-script capacity raised far past what
/// `max_transactions` (16 384) txs charge. The default capacity is Haskell's (2 x a block, about
/// 176 KiB), which holds only a few hundred of these txs; the scale tests below are about
/// `max_transactions` txs, so they lift the capacity and leave the tx count and every assertion
/// as they were.
fn full_scale_config() -> MempoolConfig {
    MempoolConfig {
        max_bytes: 1 << 30,
        max_ex_mem: u64::MAX / 2,
        max_ex_steps: u64::MAX / 2,
        max_ref_scripts_bytes: 1 << 30,
        ..MempoolConfig::default()
    }
}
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

/// A parent with a TTL, and two children that need its output 0 only as a
/// reference input and only as collateral (each spends a confirmed input of
/// its own). Returns (parent, reference child, collateral child).
fn parent_with_reference_and_collateral_children(
    mempool: &Mempool,
    tag: u8,
    ttl: u64,
) -> (Hash32, Hash32, Hash32) {
    let parent_id = hash(tag, 1);
    let mut parent = tx_spending(parent_id, out0(hash(0xff, u32::from(tag))));
    parent.body.ttl = Some(SlotNo(ttl));
    mempool.add_tx(parent_id, parent, 300).unwrap();

    let ref_id = hash(tag, 2);
    let mut ref_child = tx_spending(ref_id, out0(hash(0xfd, u32::from(tag))));
    ref_child.body.reference_inputs = vec![out0(parent_id)];
    mempool.add_tx(ref_id, ref_child, 300).unwrap();

    let coll_id = hash(tag, 3);
    let mut coll_child = tx_spending(coll_id, out0(hash(0xfc, u32::from(tag))));
    coll_child.body.collateral = vec![out0(parent_id)];
    mempool.add_tx(coll_id, coll_child, 300).unwrap();

    (parent_id, ref_id, coll_id)
}

/// The ledger needs a tx's reference and collateral inputs to exist too
/// (Babbage `Rules/Utxo.hs` L388-390, `allInputs ⊆ dom utxo`). A child that
/// needs a left-out parent's output only as a reference input or only as
/// collateral is left out of the block with it.
#[test]
fn a_reference_or_collateral_child_of_a_left_out_tx_is_left_out_too() {
    let mempool = Mempool::new(MempoolConfig::default());
    let (parent, ref_child, coll_child) =
        parent_with_reference_and_collateral_children(&mempool, 10, 100);
    let unrelated_id = hash(10, 4);
    mempool
        .add_tx(
            unrelated_id,
            tx_spending(unrelated_id, out0(hash(0xfe, 10))),
            300,
        )
        .unwrap();
    assert_eq!(mempool.len(), 4);

    let block: Vec<Hash32> = mempool
        .get_txs_for_block_with_ex_units_at(100, 1_000_000, u64::MAX, u64::MAX, Some(SlotNo(100)))
        .iter()
        .map(|t| t.hash)
        .collect();
    for (name, id) in [
        ("TTL-expired parent", parent),
        ("reference-input child", ref_child),
        ("collateral child", coll_child),
    ] {
        assert!(!block.contains(&id), "the {name} was put in the block");
    }
    assert_eq!(block, vec![unrelated_id]);
}

/// Evicting a parent evicts a child that needs its output only as a
/// reference input or only as collateral: without the parent that input does
/// not exist.
#[test]
fn a_reference_or_collateral_child_is_evicted_with_its_parent() {
    let mempool = Mempool::new(MempoolConfig::default());
    let (parent, ref_child, coll_child) =
        parent_with_reference_and_collateral_children(&mempool, 11, 1_000);
    mempool.remove_tx_with_reason(&parent, MempoolRemoveReason::Evicted);
    assert!(
        !mempool.contains(&ref_child),
        "the reference-input child survived its parent"
    );
    assert!(
        !mempool.contains(&coll_child),
        "the collateral child survived its parent"
    );
    assert_eq!(mempool.len(), 0);
    assert_eq!(mempool.virtual_utxo_count(), 0);
    assert_eq!(mempool.claimed_inputs_count(), 0);

    // Mined, they stay: the output now resolves on-chain.
    let (parent, ref_child, coll_child) =
        parent_with_reference_and_collateral_children(&mempool, 12, 1_000);
    mempool.remove_tx_with_reason(&parent, MempoolRemoveReason::Mined);
    assert!(mempool.contains(&ref_child) && mempool.contains(&coll_child));
}

/// Admit a layered DAG of `layers` x `width` txs: tx j of layer 0 spends a
/// confirmed input; tx j of every later layer spends output j of EVERY tx of
/// the layer before, so it has `width` parents in the pool. Each tx has
/// `width` outputs. Returns the ids of layer 0.
fn admit_dag(mempool: &Mempool, tag: u8, layers: u32, width: u32) -> Vec<Hash32> {
    let mut prev: Vec<Hash32> = Vec::new();
    let mut roots: Vec<Hash32> = Vec::new();
    for layer in 0..layers {
        let mut this = Vec::with_capacity(width as usize);
        for j in 0..width {
            let n = layer * width + j;
            let id = hash(tag, n);
            let mut tx = Transaction::empty_with_hash(id);
            tx.body.inputs = if layer == 0 {
                vec![out0(hash(0xfb, u32::from(tag) << 16 | j))]
            } else {
                prev.iter()
                    .map(|p| TransactionInput {
                        transaction_id: *p,
                        index: j,
                    })
                    .collect()
            };
            tx.body.outputs = (0..width).map(|_| output()).collect();
            tx.body.fee = Lovelace(200_000);
            mempool
                .add_tx(id, tx, 300)
                .unwrap_or_else(|e| panic!("DAG tx {n} refused: {e}"));
            this.push(id);
        }
        if layer == 0 {
            roots = this.clone();
        }
        prev = this;
    }
    roots
}

/// Remove root 0 of a freshly admitted DAG, timing the cascade and counting its work. Every tx
/// past layer 0 descends from root 0, so only the other roots stay.
fn dag_cascade(tag: u8, layers: u32, width: u32) -> (Duration, u64) {
    let mempool = Mempool::new(full_scale_config());
    let roots = admit_dag(&mempool, tag, layers, width);
    assert_eq!(mempool.len(), (layers * width) as usize);
    reset_work();
    let start = Instant::now();
    mempool.remove_tx_with_reason(&roots[0], MempoolRemoveReason::Evicted);
    let cascade = start.elapsed();
    let work = work_done();
    assert_eq!(mempool.len(), width as usize - 1);
    assert!(roots[1..].iter().all(|r| mempool.contains(r)));
    assert_eq!(mempool.virtual_utxo_count(), (width * (width - 1)) as usize);
    assert_eq!(mempool.claimed_inputs_count(), width as usize - 1);
    (cascade, work)
}

/// A layered DAG fills the pool: 64 txs per layer, each spending one output
/// of every tx in the layer before, so every tx past the first layer has 64
/// parents and the cascade reaches it along 64 edges (16 384 txs, ~1M edges,
/// ~1M outputs: about the most a pool of `maxTxSize` txs can hold). Removing
/// one root cascades the whole DAG below it. The cascade must visit each tx
/// once and read each edge once: O(txs + edges). Two checks, as for the chain:
///
/// (a) Counted work, exact. Every layer past the first adds the same `WIDTH`
///     txs, `WIDTH^2` edges and `WIDTH^2` outputs, so the cascade's work is
///     affine in the number of layers, `w(L) = c0 + c1 L`. With `L` = 64, 128
///     and 256 layers (a quarter, a half and all of the DAG) that fixes
///     `w(256) - w(64) = 3 (w(128) - w(64))` exactly. A cascade that revisits
///     anything per node breaks the equality.
/// (b) Wall clock, which sees work the counter does not wrap: the cascade of a
///     quarter and of the whole DAG is each timed `RUNS` times in fresh pools
///     and the MINIMUM of each is compared, so a scheduler spike cannot
///     inflate it. Linear is ~4x, quadratic ~16x.
#[test]
fn a_dag_filling_the_pool_cascades_in_linear_time() {
    const WIDTH: u32 = 64;
    const RUNS: usize = 3;
    let layers = MempoolConfig::default().max_transactions as u32 / WIDTH;
    let (quarter_layers, half_layers) = (layers / 4, layers / 2);

    let (mut quarter_min, mut full_min) = (Duration::MAX, Duration::MAX);
    let (mut w_quarter, mut w_full) = (0u64, 0u64);
    for run in 0..RUNS {
        let (t, w) = dag_cascade(13, quarter_layers, WIDTH);
        quarter_min = quarter_min.min(t);
        assert!(run == 0 || w == w_quarter, "the quarter's work varied");
        w_quarter = w;
        let (t, w) = dag_cascade(14, layers, WIDTH);
        full_min = full_min.min(t);
        assert!(run == 0 || w == w_full, "the full DAG's work varied");
        w_full = w;
    }
    let (_, w_half) = dag_cascade(15, half_layers, WIDTH);
    let ratio = full_min.as_secs_f64() / quarter_min.as_secs_f64().max(1e-9);
    // Printed on every run, passing or failing, straight to stderr (see the chain test).
    {
        use std::io::Write;
        let line = format!(
            "CASCADE_RATIO quarter_min={quarter_min:?} full_min={full_min:?} ratio={ratio:.3} \
             bound={CASCADE_BOUND}x runs={RUNS} work_quarter={w_quarter} work_half={w_half} \
             work_full={w_full}\n"
        );
        let _ = std::io::stderr().write_all(line.as_bytes());
    }
    assert!(w_quarter > 0, "the work counter counted nothing");
    let mut failures = Vec::new();
    // `w(256) - w(64) == 3 (w(128) - w(64))`, in integers.
    if w_full.wrapping_sub(w_quarter) != 3u64.wrapping_mul(w_half.wrapping_sub(w_quarter)) {
        failures.push(format!(
            "(a) the cascade did {w_quarter}, {w_half} and {w_full} units of work for \
             {quarter_layers}, {half_layers} and {layers} layers: not affine in the DAG size"
        ));
    }
    if ratio > CASCADE_BOUND {
        failures.push(format!(
            "(b) the cascade of the whole DAG took {full_min:?} at best over {RUNS} runs, a \
             quarter of it {quarter_min:?}: {ratio:.2}x, over {CASCADE_BOUND}x"
        ));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(
        full_min < Duration::from_secs(20),
        "cascade took {full_min:?}"
    );
}

/// The most the whole DAG's cascade may cost over a quarter's, as a wall-clock ratio of minima
/// over `RUNS` runs. Linear is about 4x; the measured min-of-3 ratios were 3.9 (idle host), 4.2,
/// 4.7 and 5.7 at a load average of 30 to 55 (a single sample reached 9.3 at load 58, which is why
/// it is a minimum now), and a quadratic cascade is ~16x. 8x leaves 1.4x over the worst
/// loaded sample and half the quadratic factor; the exact work check (a) is the precise guard.
const CASCADE_BOUND: f64 = 8.0;

/// One fill of a fresh pool with a single chain of `n` txs, timing the first
/// and last `window` adds and counting the work of every add.
struct Fill {
    mempool: Mempool,
    ids: Vec<Hash32>,
    /// Sum of the wall time of the first `window` adds.
    first: Duration,
    /// Sum of the wall time of the last `window` adds.
    last: Duration,
    /// Most work any one of the first `window` adds did.
    first_work: u64,
    /// Most work any one add after the first `window` did.
    later_work: u64,
}

fn fill_chain(config: &MempoolConfig, n: u32, window: u32) -> Fill {
    let mempool = Mempool::new(config.clone());
    let mut ids = Vec::with_capacity(n as usize);
    let mut input = out0(hash(0xff, 8));
    let (mut first, mut last) = (Duration::ZERO, Duration::ZERO);
    let (mut first_work, mut later_work) = (0u64, 0u64);
    for k in 1..=n {
        let id = hash(8, k);
        let tx = tx_spending(id, input);
        reset_work();
        let t = Instant::now();
        mempool
            .add_tx(id, tx, 300)
            .unwrap_or_else(|e| panic!("chained tx {k} of {n} was refused: {e}"));
        let spent = t.elapsed();
        let work = work_done();
        if k <= window {
            first += spent;
            first_work = first_work.max(work);
        } else {
            later_work = later_work.max(work);
            if k > n - window {
                last += spent;
            }
        }
        ids.push(id);
        input = out0(id);
    }
    Fill {
        mempool,
        ids,
        first,
        last,
        first_work,
        later_work,
    }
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
    let config = full_scale_config();
    let cap = config.max_transactions;
    let n = cap as u32;

    // Admission, up to the pool's own limit. One add on top of a chain of
    // depth D must not cost more as D grows. Two checks, because each sees
    // what the other cannot:
    //
    // (a) Counted work, exact and independent of host load. Every collection
    //     the pool keeps per tx counts the entries it probes, writes or scans
    //     (`probe.rs`). The most work any add after the first `WINDOW` did
    //     (depth 1 024 to 16 384) must not exceed the most any of the first
    //     `WINDOW` did (depth < 1 024). It compares maxima, so it forbids
    //     amortised work (a periodic compaction, a rebuild) inside the
    //     compared range, on purpose: such a step is O(pool) in one add.
    // (b) Wall clock, which sees a walk over a structure that is not
    //     counted. The chain is filled `FILLS` times, each in a fresh pool.
    //     The sum over the first `WINDOW` adds and the sum over the last
    //     `WINDOW` adds are each taken as the MINIMUM over the fills: a
    //     scheduler spike hits one fill and cannot inflate a minimum, while
    //     a real O(depth) walk raises every fill.
    const WINDOW: u32 = 1024;
    const FILLS: usize = 7;
    let mut fills: Vec<(Duration, Duration)> = Vec::new();
    for _ in 1..FILLS {
        let f = fill_chain(&config, n, WINDOW);
        fills.push((f.first, f.last));
    }
    let start = Instant::now();
    let Fill {
        mempool,
        ids,
        first,
        last,
        first_work,
        later_work,
    } = fill_chain(&config, n, WINDOW);
    fills.push((first, last));
    let first_min = fills.iter().map(|f| f.0).min().expect("fills");
    let last_min = fills.iter().map(|f| f.1).min().expect("fills");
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
        "chain of {n}: admit {admit:?} (best of {FILLS} fills, first {WINDOW} adds {first_min:?}, last {WINDOW} \
         {last_min:?}; most work in one add: first {first_work}, later {later_work}); virtual-UTxO snapshot {snapshot:?}; revalidate (root mined) \
         {reval_keep:?}; revalidate (root spent, cascade) {reval_evict:?}; cascade on \
         root removal {cascade:?}"
    );
    // Printed on every run, passing or failing, so CI logs show the margin. Written to stderr
    // directly: libtest's output capture intercepts only `print!`/`eprint!`, so this line
    // appears even for a passing test under `cargo test` and `cargo llvm-cov`. Under nextest
    // the per-test `success-output` override in `.config/nextest.toml` shows it.
    {
        use std::io::Write;
        let ratio = last_min.as_secs_f64() / first_min.as_secs_f64().max(1e-9);
        let line = format!(
            "LINEARITY_RATIO first_min={first_min:?} last_min={last_min:?} ratio={ratio:.3} \
             bound=4x+20ms fills={FILLS} work_first={first_work} work_later={later_work}\n"
        );
        let _ = std::io::stderr().write_all(line.as_bytes());
    }
    assert!(first_work > 0, "the work counter counted nothing");
    let mut failures = Vec::new();
    if later_work > first_work {
        failures.push(format!(
            "(a) an add did {later_work} units of work after the first {WINDOW} adds and at \
             most {first_work} within them: an add costs more on a deeper chain"
        ));
    }
    // The margin was measured: over 20 runs at a host load average of 8 to 11 the
    // min-of-7 last/first ratio was 0.9 to 1.15, so 4x + 20 ms leaves wide room for
    // noise. It is tight enough to catch an O(depth) scan of a structure the counter
    // does not wrap, which a loose bound let through: a `Vec<Hash>` of every admitted
    // hash scanned with `contains` on each add came to 8.7x.
    if last_min > first_min * 4 + Duration::from_millis(20) {
        failures.push(format!(
            "(b) the last {WINDOW} adds took {last_min:?} at best over {FILLS} fills, the first \
             {WINDOW} {first_min:?}: an add costs more on a deeper chain"
        ));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(admit < Duration::from_secs(10), "admission took {admit:?}");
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
