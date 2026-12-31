//! The task that keeps the mempool in step with the ledger ([`super::pool_sync`]).

use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use dugite_mempool::{MempoolEvent, MempoolRemoveReason};
use dugite_network::TxValidator;
use dugite_primitives::block::{Block, Point};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{OutputDatum, Transaction};
use dugite_primitives::value::{Lovelace, Value};

use super::connection_lifecycle::admit_n2n_tx;
use super::era_history_startup_tests::node_validator;
use super::era_tag_tests::Harness;
use super::forge_delay_tests::{node_with_a_full_pool, transaction, Kind};
use super::mempool_capacity_tests::{key_address, output, txin, CONWAY, FUND};
use super::serve::LedgerTxValidator;

const PV: u64 = 10;
const SOON: Duration = Duration::from_secs(30);

/// Each pass waits, with its copy of the ledger, until it is let go.
struct Held {
    began: tokio::sync::mpsc::UnboundedReceiver<()>,
    go: mpsc::Sender<()>,
}

impl Held {
    fn new(h: &Harness) -> Self {
        let test = &h.node.pool_sync.test;
        test.in_background.store(true, SeqCst);
        let (tell, began) = tokio::sync::mpsc::unbounded_channel();
        let (go, wait) = mpsc::channel();
        *test.at_a_pass.lock().unwrap() = Some(Box::new(move || {
            let _ = tell.send(());
            // An error means that no pass is held any more.
            let _ = wait.recv();
        }));
        Held { began, go }
    }

    async fn begins(&mut self) {
        let began = tokio::time::timeout(SOON, self.began.recv()).await;
        began.expect("a pass begins").expect("the hook is there");
    }

    fn let_go(&self) {
        self.go.send(()).expect("the hook is there");
    }
}

/// A node with the transactions `0..n` in its pool: `i` spends `txin(i, 0x10)`.
async fn node_with(n: u32) -> (Harness, (u64, Hash32), Vec<Transaction>) {
    let (h, tip, added) = node_with_a_full_pool(Kind::Payment(0), n).await;
    assert_eq!(added, n);
    let hashes = h.node.mempool.tx_hashes_ordered();
    let pooled = hashes.iter().map(|id| h.node.mempool.get_tx(id).unwrap());
    let pooled = pooled.collect();
    (h, tip, pooled)
}

/// One that spends the same input as `tx`, and is another.
pub(super) fn conflicting(i: u32) -> Transaction {
    transaction(Kind::Payment(66), i).0
}

/// A block with these transactions, not delivered.
async fn block_with(
    h: &mut Harness,
    tip: (u64, Hash32),
    number: u64,
    txs: Vec<Transaction>,
) -> (u64, Vec<u8>) {
    let (from, to) = (tip.0 + 1, tip.0 + 200);
    let era = Era::Conway;
    let (slot, _) = h
        .honest_leader_block(era, PV, from, to, number, tip.1)
        .await;
    let cbor = h.forge_at_with_txs(era, PV, slot, number, tip.1, txs);
    (slot, cbor.await)
}

pub(super) async fn deliver(
    h: &mut Harness,
    tip: (u64, Hash32),
    number: u64,
    txs: Vec<Transaction>,
) -> (u64, Hash32) {
    let (slot, cbor) = block_with(h, tip, number, txs).await;
    let block = tokio::time::timeout(SOON, h.deliver(&cbor)).await;
    let hash = *block.expect("the run loop goes on").hash();
    assert_eq!(h.ledger_tip_point().await, at((slot, hash)), "applied");
    (slot, hash)
}

fn at(tip: (u64, Hash32)) -> Point {
    Point::Specific(SlotNo(tip.0), tip.1)
}

/// The block of ours in the first slot after `tip` that we lead. The ledger has taken it.
async fn ours(h: &mut Harness, tip: (u64, Hash32)) -> Block {
    for slot in tip.0 + 1..tip.0 + 200 {
        let forged = tokio::time::timeout(SOON, h.node.try_forge_block_at(SlotNo(slot))).await;
        forged.expect("forging does not wait for the pool");
        if let Point::Specific(_, hash) = h.ledger_tip_point().await {
            if hash != tip.1 {
                let stored = h.node.chain_db.read().await.get_block(&hash);
                return h.decode(&stored.unwrap().unwrap()).unwrap();
            }
        }
    }
    panic!("no slot was ours");
}

fn ids(txs: &[Transaction]) -> Vec<Hash32> {
    txs.iter().map(|tx| tx.hash).collect()
}

pub(super) async fn in_step(h: &Harness) {
    let idle = tokio::time::timeout(SOON, h.node.pool_sync.idle()).await;
    idle.expect("the pool gets in step");
}

/// A block takes transaction 1 and spends the input of transaction 0, and we lead a slot while the
/// pool still has both. Ours has the others, and is valid.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn our_block_is_valid_while_the_pool_is_behind_a_block() {
    let (mut h, tip, txs) = node_with(5).await;
    let mut held = Held::new(&h);
    let block = vec![conflicting(0), txs[1].clone()];
    let tip = deliver(&mut h, tip, 2, block).await;
    held.begins().await;
    assert_eq!(h.node.mempool.len(), 5, "control: the pool is behind");

    let block = ours(&mut h, tip).await;
    assert_eq!(ids(&block.transactions), ids(&txs[2..]));

    drop(held);
    in_step(&h).await;
    assert!(h.node.mempool.is_empty());
}

/// The same after a rollback: transaction 5 spends what a block made that is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn our_block_is_valid_while_the_pool_is_behind_a_rollback() {
    let (mut h, tip, txs) = node_with(3).await;
    let made = conflicting(7);
    let set = |ls: &mut dugite_ledger::LedgerState| {
        let funds = output(key_address(), Value::lovelace(FUND));
        ls.utxo.utxo_set.insert(txin(7, 0x10), funds);
    };
    set(&mut *h.node.ledger_state.write().await);
    let next = deliver(&mut h, tip, 2, vec![made.clone()]).await;
    let mut child = txs[0].clone();
    child.hash = Hash32::from_bytes([0xc1; 32]);
    child.body.inputs = vec![made.created_outputs().next().unwrap().0];
    h.node
        .mempool
        .add_tx(child.hash, child.clone(), 300)
        .unwrap();

    let mut held = Held::new(&h);
    assert!(h.node.handle_ledger_rollback(&at(tip)).await);
    held.begins().await;
    assert!(h.node.mempool.contains(&child.hash), "control: behind");
    let forged = forged_now(&h, next.0 + 1).await;
    assert_eq!(forged, ids(&txs));

    drop(held);
    in_step(&h).await;
    assert_eq!(h.node.mempool.tx_hashes_ordered(), ids(&txs));
}

/// What the forger takes at `slot`.
async fn forged_now(h: &Harness, slot: u64) -> Vec<Hash32> {
    let ls = h.node.ledger_state.read().await;
    let (basis, leaving) = h.node.pool_sync.for_a_block();
    let forged = super::forge_snapshot::forge_snapshot(
        &h.node.mempool,
        &dugite_ledger::state::ledger_view::LedgerView::tip(&ls),
        &ls.slot_config,
        SlotNo(slot),
        basis.as_ref(),
        usize::MAX,
        &leaving,
        &|| false,
    );
    ids(&forged)
}

/// Signatures and scripts are not judged again as long as the protocol version and the cost models
/// stay. When one changes they are, by the forger too, before the pool is in step. A change there
/// and back counts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_forger_judges_signatures_and_scripts_again_after_a_change() {
    let (h, tip, txs) = node_with(3).await;
    let mut unsigned = txs[1].clone();
    unsigned.witness_set.vkey_witnesses[0].signature[0] ^= 1;
    assert!(h.node.mempool.replace_tx_object(unsigned));
    h.node.pool_sync.ledger_moved(&[]).await;
    assert_eq!(forged_now(&h, tip.0 + 1).await, ids(&txs), "control");

    let mut held = Held::new(&h);
    let models = |change: i64| {
        let ledger = h.node.ledger_state.clone();
        let sync = h.node.pool_sync.clone();
        async move {
            let mut ls = ledger.write().await;
            let models = &mut ls.epochs.protocol_params.cost_models;
            models.plutus_v3.as_mut().unwrap()[0] += change;
            drop(ls);
            sync.ledger_moved(&[]).await;
        }
    };
    let good = vec![txs[0].hash, txs[2].hash];
    models(1).await;
    held.begins().await;
    assert_eq!(forged_now(&h, tip.0 + 1).await, good);
    models(-1).await;
    assert_eq!(forged_now(&h, tip.0 + 1).await, good, "there and back");
    drop(held);
    in_step(&h).await;
    assert_eq!(h.node.mempool.tx_hashes_ordered(), good);
    assert!(h.node.pool_sync.basis().is_some(), "that is done");
}

/// The transactions of a block of ours that was refused leave although they are valid. The forger
/// does not take them again before that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_is_to_leave_is_in_no_block_of_ours() {
    let (h, tip, txs) = node_with(3).await;
    let mut held = Held::new(&h);
    h.node.pool_sync.ledger_moved(&[]).await;
    held.begins().await;
    h.node.pool_sync.evict(&[txs[1].hash]).await;
    assert_eq!(h.node.mempool.len(), 3, "control: the pass is held");
    let good = vec![txs[0].hash, txs[2].hash];
    assert_eq!(forged_now(&h, tip.0 + 1).await, good);
    drop(held);
    in_step(&h).await;
    assert_eq!(h.node.mempool.tx_hashes_ordered(), good);
    assert!(h.node.pool_sync.for_a_block().1.is_empty());
}

/// The ledger refuses a block of ours when a pass has begun to commit. That pass does not know of
/// the block's transactions; the next one lets them go.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_is_to_leave_while_a_pass_commits_leaves_with_the_next() {
    let (mut h, tip, txs) = node_with(4).await;
    let test = &h.node.pool_sync.test;
    test.in_background.store(true, SeqCst);
    let (tell, mut commits) = tokio::sync::mpsc::unbounded_channel();
    let (go, wait) = mpsc::channel::<()>();
    *test.after_the_last_look.lock().unwrap() = Some(Box::new(move || {
        let _ = tell.send(());
        let _ = wait.recv();
    }));
    deliver(&mut h, tip, 2, vec![conflicting(0)]).await;
    let begun = tokio::time::timeout(SOON, commits.recv()).await;
    begun.expect("in time").expect("the hook is there");
    h.node.pool_sync.evict(&[txs[2].hash]).await;
    go.send(()).unwrap();
    let next = tokio::time::timeout(SOON, commits.recv()).await;
    next.expect("a pass for it").expect("the hook is there");
    let left = vec![txs[1].hash, txs[2].hash, txs[3].hash];
    assert_eq!(
        h.node.mempool.tx_hashes_ordered(),
        left,
        "control: the first pass"
    );
    drop(go);
    in_step(&h).await;
    assert_eq!(
        h.node.mempool.tx_hashes_ordered(),
        [txs[1].hash, txs[3].hash]
    );
    assert!(h.node.pool_sync.for_a_block().1.is_empty());
}

/// The same with a block that takes a pooled transaction: it leaves as one that is on chain.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_block_takes_while_a_pass_commits_leaves_as_mined() {
    let (mut h, tip, txs) = node_with(3).await;
    let mut events = h.node.mempool.tx_events().subscribe();
    let test = &h.node.pool_sync.test;
    test.in_background.store(true, SeqCst);
    let (tell, mut commits) = tokio::sync::mpsc::unbounded_channel();
    let (go, wait) = mpsc::channel::<()>();
    *test.after_the_last_look.lock().unwrap() = Some(Box::new(move || {
        let _ = tell.send(());
        let _ = wait.recv();
    }));
    let tip = deliver(&mut h, tip, 2, vec![conflicting(0)]).await;
    let begun = tokio::time::timeout(SOON, commits.recv()).await;
    begun.expect("in time").expect("the hook is there");
    deliver(&mut h, tip, 3, vec![txs[1].clone()]).await;
    drop(go);
    in_step(&h).await;
    let mut left = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let MempoolEvent::Removed { tx_hash, reason } = event {
            left.push((tx_hash, reason));
        }
    }
    let expected = [
        (txs[0].hash, MempoolRemoveReason::Evicted),
        (txs[1].hash, MempoolRemoveReason::Mined),
    ];
    assert_eq!(left, expected);
}

/// A block comes while a pass judges on the ledger before it. What the pass found is not used.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pass_that_a_block_overtook_changes_nothing() {
    let (mut h, tip, txs) = node_with(5).await;
    let mut held = Held::new(&h);
    let tip = deliver(&mut h, tip, 2, vec![conflicting(0)]).await;
    held.begins().await;
    deliver(&mut h, tip, 3, vec![conflicting(1)]).await;
    held.let_go();
    held.begins().await;
    assert_eq!(h.node.mempool.tx_hashes_ordered(), ids(&txs), "as it was");
    held.let_go();
    in_step(&h).await;
    assert_eq!(h.node.mempool.tx_hashes_ordered(), ids(&txs[2..]));
}

/// The block that a pass judges after is rolled back meanwhile. The transaction that the block
/// made invalid stays: it is valid again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pass_that_a_rollback_overtook_changes_nothing() {
    let (mut h, tip, txs) = node_with(5).await;
    let mut held = Held::new(&h);
    deliver(&mut h, tip, 2, vec![conflicting(0), txs[1].clone()]).await;
    held.begins().await;
    assert!(h.node.handle_ledger_rollback(&at(tip)).await);
    drop(held);
    in_step(&h).await;
    assert_eq!(h.node.mempool.tx_hashes_ordered(), ids(&txs));
}

/// The same if nobody has said yet that the ledger has moved: the pass sees it by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pass_sees_for_itself_that_the_ledger_has_moved() {
    let (mut h, tip, txs) = node_with(5).await;
    let (_, cbor) = block_with(&mut h, tip, 2, vec![conflicting(0)]).await;
    let block = h.decode(&cbor).unwrap();
    let mut held = Held::new(&h);
    h.node.pool_sync.ledger_moved(&[]).await;
    held.begins().await;
    {
        let mut ls = h.node.ledger_state.write().await;
        let mode = dugite_ledger::state::BlockValidationMode::ApplyOnly;
        ls.apply_block(&block, mode).unwrap();
    }
    held.let_go();
    held.begins().await;
    drop(held);
    in_step(&h).await;
    assert_eq!(h.node.mempool.tx_hashes_ordered(), ids(&txs[1..]));
}

/// While a fork is switched to, no pass changes the pool. One follows the switch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pass_waits_for_the_end_of_a_fork_switch() {
    let (mut h, tip, txs) = node_with(3).await;
    let mut held = Held::new(&h);
    deliver(&mut h, tip, 2, vec![conflicting(0)]).await;
    held.begins().await;
    h.node.switching_fork.begin();
    held.let_go();
    in_step(&h).await;
    assert_eq!(h.node.mempool.len(), 3);
    drop(held);
    h.node.pool_sync.ledger_moved(&[]).await;
    in_step(&h).await;
    assert_eq!(h.node.mempool.len(), 3, "not during the switch");
    h.node.switching_fork.end();
    h.node.pool_sync.resume().await;
    in_step(&h).await;
    assert_eq!(h.node.mempool.tx_hashes_ordered(), ids(&txs[1..]));
}

/// A block comes in every pass. Neither the blocks nor our own slot wait for a pass, submitters get
/// in, and the pass after the last block puts the pool in step.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blocks_that_overtake_every_pass_hold_nothing_up() {
    const BLOCKS: u32 = 8;
    let (mut h, mut tip, txs) = node_with(20).await;
    fund(&h, 20..20 + BLOCKS).await;
    let mut held = Held::new(&h);
    let mut expected = ids(&txs[BLOCKS as usize..]);
    for n in 0..BLOCKS {
        tip = deliver(&mut h, tip, 2 + u64::from(n), vec![conflicting(n)]).await;
        if n > 0 {
            held.let_go();
        }
        held.begins().await;
        let submitted = tokio::time::timeout(SOON, submit(&h, 20 + n)).await;
        expected.push(submitted.expect("it does not wait").unwrap());
        assert_eq!(h.node.mempool.len(), 21 + n as usize, "none was of use");
    }
    let block = ours(&mut h, tip).await;
    assert_eq!(ids(&block.transactions), expected);
    drop(held);
    in_step(&h).await;
    assert!(h.node.mempool.is_empty());
}

/// Whose signatures and scripts a dropped pass has checked again is not checked again by the next,
/// under the same protocol version and cost models.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_dropped_pass_checked_is_not_checked_again() {
    use super::forge_snapshot::{CheckedAgain, JudgeBy, JudgedPool};
    let (h, tip, txs) = node_with(3).await;
    let mut unsigned = txs[1].clone();
    unsigned.witness_set.vkey_witnesses[0].signature[0] ^= 1;
    let unsigned = Arc::new(unsigned);
    let pool = &h.node.mempool;
    assert!(pool.replace_tx_object(unsigned.clone()));
    let ls = h.node.ledger_state.read().await;
    let by = JudgeBy {
        slot: tip.0 + 1,
        slot_config: ls.slot_config,
        era: ls.era,
        rerun_phase2: true,
        evict: Default::default(),
    };
    let left = |checked: &mut CheckedAgain| {
        let mut judged = JudgedPool::new(pool, &ls, by.slot);
        assert_eq!(judged.judge_added(&by, checked, || false), Some(3));
        judged.refused()
    };
    let mut basis = dugite_ledger::validation::Phase2Basis::of(&ls.epochs.protocol_params);
    let mut checked = CheckedAgain::default();
    checked.under(basis.clone());
    assert_eq!(left(&mut checked), [unsigned.hash], "control");
    assert_eq!(checked.txs.len(), 2);

    // As if it had been found good.
    checked.txs.insert(unsigned.hash, unsigned.clone());
    checked.under(basis.clone());
    assert_eq!(left(&mut checked), []);
    // Another object with this hash.
    let copy = Arc::new((*unsigned).clone());
    checked.txs.insert(unsigned.hash, copy);
    assert_eq!(left(&mut checked), [unsigned.hash]);
    checked.txs.insert(unsigned.hash, unsigned.clone());
    basis.protocol_version_major += 1;
    checked.under(basis);
    assert_eq!(left(&mut checked), [unsigned.hash], "another version");
}

fn validator(h: &Harness) -> LedgerTxValidator {
    LedgerTxValidator {
        mempool: Some(h.node.mempool.clone()),
        ..node_validator(h)
    }
}

/// Submit transaction `i`, whose input is on chain, as a peer does.
fn submit(h: &Harness, i: u32) -> tokio::task::JoinHandle<Hash32> {
    submit_tx(h, transaction(Kind::Payment(0), i).0)
}

pub(super) fn submit_tx(h: &Harness, tx: Transaction) -> tokio::task::JoinHandle<Hash32> {
    let (validator, pool) = (validator(h), h.node.mempool.clone());
    let metrics = h.node.metrics.clone();
    tokio::spawn(async move {
        let bytes = tx.raw_cbor.unwrap();
        let peer = "127.0.0.1:3001".parse().unwrap();
        let id = *tx.hash.as_bytes();
        let era = CONWAY as u8;
        let admission = admit_n2n_tx(peer, era, id, &bytes, &pool, &metrics, &validator).await;
        assert_eq!(admission, dugite_network::TxAdmission::Accepted);
        tx.hash
    })
}

async fn fund(h: &Harness, inputs: std::ops::Range<u32>) {
    let mut ls = h.node.ledger_state.write().await;
    for i in inputs {
        let funds = output(key_address(), Value::lovelace(FUND));
        ls.utxo.utxo_set.insert(txin(i, 0x10), funds);
    }
    drop(ls);
    // Submitters are judged on the pool's ledger.
    h.node.pool_sync.ledger_moved(&[]).await;
}

/// Submitters do not wait for a pass. They are judged on the ledger of the last one, and what they
/// add is judged on the new ledger before the pass ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_submitter_does_not_wait_for_a_pass() {
    let (mut h, tip, txs) = node_with(300).await;
    fund(&h, 300..302).await;
    let mut held = Held::new(&h);
    deliver(&mut h, tip, 2, vec![conflicting(0), conflicting(301)]).await;
    held.begins().await;
    let judged = h.node.mempool.judged_for_pooled_state();
    let ledger = h.node.ledger_state.write().await;
    for i in [300, 301] {
        let submitted = tokio::time::timeout(SOON, submit(&h, i)).await;
        submitted.expect("nor for the ledger").unwrap();
    }
    drop(ledger);
    assert_eq!(h.node.mempool.len(), 302);
    assert_eq!(h.node.mempool.judged_for_pooled_state(), judged);
    drop(held);
    in_step(&h).await;
    let mut expected = ids(&txs[1..]);
    expected.push(transaction(Kind::Payment(0), 300).0.hash);
    assert_eq!(h.node.mempool.tx_hashes_ordered(), expected);
}

/// A node whose pool is empty keeps no copy of its ledger. The first submitter brings one, and the
/// next is judged on that, whatever block comes between them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_empty_pool_gets_a_ledger_with_its_first_transaction() {
    let (mut h, tip, _) = node_with(0).await;
    fund(&h, 0..3).await;
    assert!(h.node.mempool.ledger().is_none());
    let tip = deliver(&mut h, tip, 2, vec![]).await;
    assert!(h.node.mempool.ledger().is_none());
    let mut held = Held::new(&h);
    submit(&h, 0).await.unwrap();
    assert_eq!(h.node.mempool.ledger().unwrap().tip.point, at(tip));
    let next = deliver(&mut h, tip, 3, vec![conflicting(0)]).await;
    held.begins().await;
    submit(&h, 1).await.unwrap();
    assert_eq!(h.node.mempool.ledger().unwrap().tip.point, at(tip));
    assert_eq!(h.node.mempool.judged_for_pooled_state(), 0);
    drop(held);
    in_step(&h).await;
    assert_eq!(h.node.mempool.ledger().unwrap().tip.point, at(next));
    let left = transaction(Kind::Payment(0), 1).0.hash;
    assert_eq!(h.node.mempool.tx_hashes_ordered(), [left]);
    deliver(&mut h, next, 4, vec![conflicting(1)]).await;
    in_step(&h).await;
    assert!(h.node.mempool.is_empty());
    let last = h.ledger_tip_point().await;
    h.node.pool_sync.ledger_moved(&[]).await;
    in_step(&h).await;
    assert!(h.node.mempool.ledger().is_none(), "{last:?}");
}

/// A fork switch with an empty pool: a submitter is judged on the ledger from before it, not on one
/// that is on its way. The switch does not begin while a pass takes that ledger away.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_empty_pool_has_a_ledger_during_a_fork_switch() {
    let (mut h, before, _) = node_with(0).await;
    fund(&h, 0..2).await;
    let tip = deliver(&mut h, before, 2, vec![]).await;
    assert!(h.node.mempool.ledger().is_none(), "control");
    let mut held = Held::new(&h);
    h.node.pool_sync.ledger_moved(&[]).await;
    held.begins().await;
    let sync = h.node.pool_sync.clone();
    let mut switch = std::pin::pin!(sync.switch_begins());
    let early = tokio::time::timeout(Duration::from_millis(200), &mut switch).await;
    assert!(early.is_err(), "it waits for the pass");
    held.let_go();
    switch.await;
    assert_eq!(h.node.mempool.ledger().unwrap().tip.point, at(tip));

    assert!(h.node.handle_ledger_rollback(&at(before)).await);
    assert_eq!(h.ledger_tip_point().await, at(before), "control");
    // Both forks make this output, and the new one has not got there yet.
    let mut ledger = h.node.ledger_state.write().await;
    ledger.utxo.utxo_set.remove(&txin(0, 0x10)).expect("funds");
    drop(ledger);
    submit(&h, 0).await.unwrap();
    assert_eq!(h.node.mempool.ledger().unwrap().tip.point, at(tip));

    h.node.switching_fork.end();
    let sync = h.node.pool_sync.clone();
    drop(held);
    sync.resume().await;
    in_step(&h).await;
    assert_eq!(h.node.mempool.ledger().unwrap().tip.point, at(before));
    assert!(h.node.mempool.is_empty(), "the output never came");
}

/// What is added after a pass has judged the pool, and before it keeps the submitters out, is
/// judged too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_is_added_at_the_end_of_a_pass_is_judged() {
    let (mut h, tip, txs) = node_with(3).await;
    fund(&h, 3..6).await;
    let test = &h.node.pool_sync.test;
    test.in_background.store(true, SeqCst);
    let (tell, mut ends) = tokio::sync::mpsc::unbounded_channel();
    let (go, wait) = mpsc::channel::<()>();
    *test.at_the_end.lock().unwrap() = Some(Box::new(move || {
        let _ = tell.send(());
        let _ = wait.recv();
    }));
    deliver(&mut h, tip, 2, vec![conflicting(0), conflicting(4)]).await;
    let end = tokio::time::timeout(SOON, ends.recv()).await;
    end.expect("in time").expect("the hook is there");
    for i in [3, 4] {
        submit(&h, i).await.unwrap();
    }
    drop(go);
    in_step(&h).await;
    let mut expected = ids(&txs[1..]);
    expected.push(transaction(Kind::Payment(0), 3).0.hash);
    assert_eq!(h.node.mempool.tx_hashes_ordered(), expected);
    let judged = h.node.mempool.judged_for_pooled_state();
    submit(&h, 5).await.unwrap();
    assert_eq!(h.node.mempool.judged_for_pooled_state(), judged);
}

/// After blocks that the ledger refuses, a rollback to where the ledger is, during a fork switch
/// and after a block, a submitter does not judge the pool itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_submitter_judges_the_pool() {
    let (mut h, tip, _) = node_with(300).await;
    fund(&h, 300..305).await;
    let judged = h.node.mempool.judged_for_pooled_state();
    let check = async |h: &Harness, i: u32| {
        let submitted = tokio::time::timeout(SOON, submit(h, i)).await;
        submitted.expect("it does not wait").unwrap();
        assert_eq!(h.node.mempool.judged_for_pooled_state(), judged, "{i}");
    };
    // Its input does not exist.
    let (_, invalid) = block_with(&mut h, tip, 2, vec![conflicting(900)]).await;
    h.deliver(&invalid).await;
    assert_eq!(h.ledger_tip_point().await, at(tip), "control: refused");
    check(&h, 300).await;
    assert!(h.node.handle_ledger_rollback(&at(tip)).await);
    check(&h, 301).await;
    h.node.switching_fork.begin();
    let mut held = Held::new(&h);
    let next = deliver(&mut h, tip, 2, vec![conflicting(0)]).await;
    check(&h, 302).await;
    h.node.switching_fork.end();
    deliver(&mut h, next, 3, vec![conflicting(1)]).await;
    held.begins().await;
    check(&h, 303).await;
    drop(held);
    in_step(&h).await;
    check(&h, 304).await;
    assert_eq!(h.node.mempool.len(), 303);
}

/// A panic in a pass: submitters still get in, and the node stops with the reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_panic_in_a_pass_opens_the_pool_and_stops_the_node() {
    let (h, ..) = node_with(3).await;
    fund(&h, 3..4).await;
    let mut halted = h.node.ledger_halt.subscribe();
    let test = &h.node.pool_sync.test;
    test.in_background.store(true, SeqCst);
    *test.at_a_pass.lock().unwrap() = Some(Box::new(|| panic!("a defect in a rule")));
    h.node.pool_sync.ledger_moved(&[]).await;
    let reason = tokio::time::timeout(SOON, halted.wait_for(Option::is_some)).await;
    let reason = reason.expect("in time").unwrap().clone().unwrap();
    assert!(
        reason.contains("'mempool sync' panicked: a defect in a rule"),
        "{reason}"
    );
    let admitted = tokio::time::timeout(SOON, submit(&h, 3)).await;
    admitted.expect("the pool is open").unwrap();
    assert_eq!(h.node.mempool.len(), 4);
}

/// Blocks that take pooled transactions, a rollback, and submitters all the while: every
/// transaction is in the pool once at the end, or in the chain.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_transaction_is_lost_between_blocks_passes_and_submitters() {
    const POOLED: u32 = 280;
    const SENT: u32 = 60;
    let (mut h, mut tip, txs) = node_with(POOLED).await;
    fund(&h, POOLED..POOLED + SENT).await;
    let sync = h.node.pool_sync.clone();
    sync.test.in_background.store(true, SeqCst);
    let passes = Arc::new(AtomicU64::new(0));
    let counted = passes.clone();
    *sync.test.at_a_pass.lock().unwrap() = Some(Box::new(move || {
        // Long enough for a block to come sometimes.
        let n = counted.fetch_add(1, SeqCst);
        std::thread::sleep(Duration::from_millis(n % 4 * 40));
    }));
    let submitters: Vec<_> = (0..SENT).map(|i| submit(&h, POOLED + i)).collect();
    let mut in_chain = Vec::new();
    for (n, taken) in txs[..60].chunks(10).enumerate() {
        let parent = tip;
        let number = 2 + n as u64;
        tip = deliver(&mut h, parent, number, taken.to_vec()).await;
        if n == 3 {
            // Taken back, and with it its transactions, which are pooled or were just now.
            assert!(h.node.handle_ledger_rollback(&at(parent)).await);
            in_step(&h).await;
            let left: Vec<_> = taken
                .iter()
                .filter(|tx| !h.node.mempool.contains(&tx.hash))
                .collect();
            // Those that a pass had already removed as mined are not put back: neither does
            // cardano-node.
            assert!(
                left.is_empty() || left.len() == taken.len(),
                "one pass, one ledger"
            );
            in_chain.extend(left.iter().map(|tx| tx.hash));
            break;
        }
        in_chain.extend(taken.iter().map(|tx| tx.hash));
    }
    let mut expected = ids(&txs);
    for submitted in submitters {
        let id = tokio::time::timeout(SOON, submitted).await;
        expected.push(id.expect("it gets in").unwrap());
    }
    in_step(&h).await;
    expected.retain(|id| !in_chain.contains(id));
    expected.sort();
    let mut pooled = h.node.mempool.tx_hashes_ordered();
    pooled.sort();
    assert_eq!(pooled, expected, "{} passes", passes.load(SeqCst));
}

/// The copy that a pass judges on is the ledger of one point, its UTxO included, whatever is
/// applied after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_copy_of_the_ledger_stays_at_its_point() {
    let (mut h, tip, _) = node_with(2).await;
    let copy = h.node.ledger_state.read().await.clone_for_mempool();
    let made = conflicting(0);
    let (spent, new) = (txin(0, 0x10), made.created_outputs().next().unwrap().0);
    deliver(&mut h, tip, 2, vec![made]).await;
    let ls = h.node.ledger_state.read().await;
    let has =
        |ls: &dugite_ledger::LedgerState| [&spent, &new].map(|i| ls.utxo.utxo_set.contains(i));
    assert_eq!((has(&copy), has(&ls)), ([true, false], [false, true]));
    assert_eq!(copy.tip.point, at(tip));
    assert_eq!(
        copy.utxo.utxo_set.lookup(&spent).unwrap().value.coin,
        Lovelace(FUND)
    );
    assert!(matches!(
        copy.utxo.utxo_set.lookup(&spent).unwrap().datum,
        OutputDatum::None
    ));
}

/// Our block is made within a bound although the pool takes far longer to judge: the forger does
/// not wait for that. (Before, the run loop judged the pool.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn our_block_does_not_wait_for_the_pool() {
    let (mut h, tip, txs) = node_with(20).await;
    let held = Held::new(&h);
    let began = Instant::now();
    let tip = deliver(&mut h, tip, 2, vec![conflicting(0)]).await;
    let block = ours(&mut h, tip).await;
    assert_eq!(ids(&block.transactions), ids(&txs[1..]));
    assert!(began.elapsed() < SOON, "{:?}", began.elapsed());
    assert_eq!(h.node.mempool.len(), 20, "the pass is still held");
    drop(held);
    in_step(&h).await;
}

/// The validator of a node says that it has a pool, or the tests above would not wait for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_validator_of_these_tests_judges_with_the_pool() {
    let (h, ..) = node_with(1).await;
    let _state = validator(&h).admission_state().await;
    let other = tokio::time::timeout(Duration::from_millis(100), h.node.mempool.lock_state());
    assert!(other.await.is_err(), "the state is taken");
}
