//! A block is announced when it is ADOPTED, and not before; the mempool's sync follows it and
//! never stands in front of it.
//!
//! Haskell (ouroboros-consensus 5.4.0.1): chain selection adopts a block by `writeTVar cdbChain`
//! (`ChainSel.hs`, after the block is in the VolatileDB and its ledger state is validated), and
//! the followers ChainSync serves read that chain; the mempool syncs in a thread of its own,
//! `forkSyncStateOnTipPointChange` (`Mempool/Init.hs`), a `Watcher` on the ledger's tip point. So
//! block diffusion never waits on the mempool, and a block the ledger refused is never diffused.
//!
//! These tests drive the node's real paths, `apply_fetched_block` (a peer's block) and
//! `try_forge_block_at` (our own), with a follower of the visible chain (what every ChainSync
//! server task has):
//!
//! * a block the ledger refuses is not announced, on either path (a re-tagged peer block the
//!   ledger rejects after storage; a forged block whose script fails at apply);
//! * a block that applies is announced only once the ledger has applied it: the apply is held
//!   (a read guard on the ledger) and nothing is announced until it is released;
//! * the announcement does not wait for a submitter that holds the mempool's state mid-judgement,
//!   and the sweep runs strictly after it (the pooled tx the block includes is still pooled when
//!   the announcement arrives, and gone after the state is released);
//! * the forged-invalid eviction runs inside a sync window AFTER the ledger's write guard is
//!   released (state before ledger: the order a submitter takes them in).

use std::sync::Arc;
use std::time::Duration;

use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{CostModels, TransactionInput};
use dugite_storage::{ChainUpdate, Follower, SharedChainDb};

use super::era_tag_tests::{retag, Harness, EPOCH_LENGTH};
use super::forge_era_tests::signed_failing_mint;
use super::startup_replay_tests::{
    lsm_storage, output_to, signed_spend, signed_spend_with_fee, spender,
};

const PV: u64 = 10;

/// What a peer is told that has our chain up to now.
pub(super) struct Announced {
    chain_db: Arc<SharedChainDb>,
    follower: Follower,
}

impl Announced {
    pub(super) async fn by(h: &Harness) -> Self {
        let chain_db = h.node.chain_db.clone();
        let follower = {
            let db = chain_db.read().await;
            let mut follower = db.followers().follow();
            assert!(db.follow_from(&mut follower, &db.visible_tip()).unwrap());
            db.instruction(&mut follower).unwrap();
            follower
        };
        Self { chain_db, follower }
    }

    /// The next block, if there is one. None of these tests drops a visible block.
    pub(super) async fn next(&mut self) -> Option<(u64, Hash32)> {
        let db = self.chain_db.read().await;
        match db.instruction(&mut self.follower).unwrap()? {
            ChainUpdate::AddBlock((slot, hash, _)) => Some((slot.0, hash)),
            ChainUpdate::RollBack(to) => panic!("sent back to {to}"),
        }
    }

    /// The next block, once the node has woken its followers for it.
    async fn recv(&mut self) -> (u64, Hash32) {
        let mut changes = self.follower.changes();
        loop {
            changes.borrow_and_update();
            if let Some(block) = self.next().await {
                return block;
            }
            changes.changed().await.expect("the ChainDB is there");
        }
    }
}

pub(super) fn input(tag: u8) -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([tag; 32]),
        index: 0,
    }
}

pub(super) async fn fund(h: &Harness, tags: &[u8]) {
    let sk = spender();
    let mut ls = h.node.ledger_state.write().await;
    for tag in tags {
        ls.utxo
            .utxo_set
            .insert(input(*tag), output_to(&sk, 10_000_000));
    }
}

async fn nothing_announced(announced: &mut Announced, what: &str) {
    let next = announced.next().await;
    assert_eq!(next, None, "{what}: nothing is announced");
}

/// `try_forge_block_at(slot)` as a future that outlives the loop that looks for a leader slot.
///
/// A borrow of `h.node` kept across loop iterations is refused by the borrow checker, though
/// only one future is ever alive. The caller must not touch `h.node` while the returned future
/// lives (the tests use clones of the node's `Arc`s for everything they read meanwhile).
fn forge_at(
    node: &mut super::Node,
    slot: u64,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>> {
    let node: *mut super::Node = node;
    // SAFETY: the pointer is to the harness's node, which outlives the test body, and the
    // callers touch it through no other path while this future is alive.
    Box::pin(async move { unsafe { &mut *node }.try_forge_block_at(SlotNo(slot)).await })
}

/// Poll `forge` for up to `ms`; true if it is still pending (stalled on something).
macro_rules! stalls {
    ($fut:expr, $ms:expr) => {
        tokio::time::timeout(Duration::from_millis($ms), &mut $fut)
            .await
            .is_err()
    };
}

/// A peer block the ledger refuses AFTER it was stored (the era tag is wrong and the node's
/// own era checks are off, so it goes through storage and into the ledger) is not announced;
/// the honest block at its slot then is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_block_the_ledger_refuses_is_not_announced() {
    let mut h = Harness::new(PV).await;
    let parent = h.bootstrap(Era::Conway, PV).await;
    let mut rx = Announced::by(&h).await;
    let (slot, honest) = h
        .honest_leader_block(Era::Conway, PV, parent.0 + 1, parent.0 + 100, 2, parent.1)
        .await;

    h.node.skip_era_checks_for_test = true;
    let bad = h.deliver(&retag(&honest, 6)).await;
    h.node.skip_era_checks_for_test = false;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(parent.0), parent.1),
        "the ledger refused the block {:?}",
        bad.hash()
    );
    nothing_announced(&mut rx, "a block the ledger refused").await;

    let ok = h.deliver(&honest).await;
    let ann = rx.next().await.expect("the honest block is announced");
    assert_eq!(ann.1, *ok.hash());
    assert_eq!(ann.0, slot);
}

/// A peer block that applies is announced once the ledger has applied it (held: the announcement
/// does not come while the apply cannot run), and the announcement does not wait for a submitter
/// that holds the pool's state mid-judgement; the mempool's sweep runs after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_block_is_announced_after_it_applies_and_before_the_mempool_sync() {
    let mut h = Harness::new_with(PV, 40, lsm_storage()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    fund(&h, &[0x51]).await;
    let sk = spender();
    let tx = signed_spend(&sk, input(0x51), 10_000_000);
    let pool = h.node.mempool.clone();
    pool.add_tx(tx.hash, tx.clone(), 600).expect("pooled");
    let mut rx = Announced::by(&h).await;
    let (ledger, chain_db) = (h.node.ledger_state.clone(), h.node.chain_db.clone());

    let (slot, cbor) =
        super::rollback_window_tests::block_on(&mut h, tip.0 + 1, 2, tip.1, vec![tx.clone()]).await;

    // A submitter mid-judgement holds the pool's state; the ledger's apply is held too.
    let state = pool.lock_state().await;
    let read = ledger.read().await;
    let mut deliver = Box::pin(h.deliver(&cbor));
    assert!(stalls!(deliver, 300), "the apply waits for the ledger");
    nothing_announced(&mut rx, "before the ledger has applied the block").await;
    drop(read);

    // The apply runs; the announcement comes while the sync is still waiting for the state.
    let ann = tokio::select! {
        _ = &mut deliver => panic!("the delivery finished while a submitter held the state"),
        a = tokio::time::timeout(Duration::from_secs(10), rx.recv()) => {
            a.expect("announced without waiting for the mempool's state")
        }
    };
    assert_eq!(ann.0, slot);
    let applied = ledger.read().await.tip.point.clone();
    assert_eq!(
        applied,
        Point::Specific(SlotNo(slot), ann.1),
        "the ledger tip is the announced block"
    );
    assert_eq!(
        chain_db.read().await.get_tip().point,
        applied,
        "and the block is in the chain store"
    );
    assert!(
        pool.contains(&tx.hash),
        "the mempool's sync has not run: the sweep is strictly after the announcement"
    );
    drop(state);
    deliver.await;
    assert!(
        !pool.contains(&tx.hash),
        "the sync ran once the state was free"
    );
}

/// A submitter's tx is judged on the ledger before a block that spends the tx's input, and
/// inserted after the ledger has applied that block. The mempool's sync waits for the submitter,
/// so it finds the tx in the pool and drops it. A sync that did not wait would run before the
/// insert, and the spent tx would stay until the next block. Haskell judges and inserts under
/// the lock that the sync commits under (ouroboros-consensus 5.5.0.0 `Mempool/Update.hs`,
/// `doAddTx` and `implSyncWithLedger`, both `withTMVarAnd istate`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tx_judged_before_a_block_that_spends_its_input_does_not_outlive_the_sync() {
    let mut h = Harness::new_with(PV, 40, lsm_storage()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    fund(&h, &[0x51]).await;
    let sk = spender();
    let submitted = signed_spend(&sk, input(0x51), 10_000_000);
    let in_the_block = signed_spend_with_fee(&sk, input(0x51), 10_000_000, 500_000);
    let (_, cbor) =
        super::rollback_window_tests::block_on(&mut h, tip.0 + 1, 2, tip.1, vec![in_the_block])
            .await;
    let mut rx = Announced::by(&h).await;
    let pool = h.node.mempool.clone();
    let validator = h.node.ledger_tx_validator();

    let (judged_tx, mut judged) = tokio::sync::mpsc::channel(1);
    let (release, released) = std::sync::mpsc::channel::<()>();
    let hash = submitted.hash;
    let bytes = dugite_serialization::encode_transaction(&submitted);
    let submitter = {
        let pool = pool.clone();
        tokio::spawn(async move {
            let conway = Era::Conway.to_era_index() as u16;
            let (validator, pool, bytes) = (&validator, &pool, &bytes);
            dugite_network::admit_when_room(
                "test",
                validator,
                false,
                conway,
                bytes,
                move |charge, stamp| {
                    judged_tx.try_send(()).expect("judged once");
                    tokio::task::block_in_place(|| released.recv()).expect("released");
                    super::serve::admit_n2c_tx_stamped(
                        validator, pool, conway, bytes, charge, stamp,
                    )
                },
            )
            .await
        })
    };
    judged
        .recv()
        .await
        .expect("valid on the ledger before the block");

    let mut deliver = Box::pin(h.deliver(&cbor));
    // A sync that did not wait for the submitter would be over by the end of this.
    let sync_waits = tokio::select! {
        _ = &mut deliver => false,
        a = tokio::time::timeout(Duration::from_secs(10), rx.recv()) => {
            a.expect("the block is announced");
            stalls!(deliver, 1000)
        }
    };
    release.send(()).expect("the submitter waits");
    let inserted = submitter.await.unwrap().expect("judged valid");
    assert_eq!(inserted.expect("inserted"), hash);
    if sync_waits {
        deliver.await;
    }
    assert!(
        !pool.contains(&hash),
        "a tx whose input the block spent stayed in the pool (the sync waited: {sync_waits})"
    );
}

/// The sync after a block copies no pooled output that no pooled tx names. It used to copy all
/// of them after every block, for a re-decode that only a hard fork needs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sync_after_a_block_does_not_copy_the_pooled_outputs() {
    let mut h = Harness::new_with(PV, 40, lsm_storage()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    fund(&h, &[0x51, 0x52]).await;
    let pool = h.node.mempool.clone();
    for tag in [0x51, 0x52] {
        let tx = signed_spend(&spender(), input(tag), 10_000_000);
        pool.add_tx(tx.hash, tx, 600).expect("pooled");
    }
    let before = pool.virtual_outputs_copied();
    super::startup_replay_tests::extend(&mut h, tip.0 + 1, 2, tip.1).await;
    assert_eq!(pool.len(), 2, "both txs stay");
    assert_eq!(pool.virtual_outputs_copied() - before, 0, "outputs copied");
}

/// Make the node (at PV 9) forge, and pool two txs whose block its own ledger refuses: one
/// whose script fails, which the pool wrongly believes in, and a good one. Returns their hashes.
pub(super) async fn pool_a_refused_block(h: &mut Harness) -> (Hash32, Hash32) {
    h.enable_forging().await;
    let sk = spender();
    let cost_models = CostModels {
        plutus_v1: Some(vec![100; 166]),
        ..Default::default()
    };
    fund(h, &[0x6a, 0x6b, 0x6c]).await;
    {
        let mut ls = h.node.ledger_state.write().await;
        ls.epochs.protocol_params.cost_models = cost_models.clone();
        // The pool's Phase-2 verdicts stand on the tip's basis: the forge keeps the failing tx,
        // and the node's own ValidateAll apply refuses the block it makes.
        *h.node.mempool_phase2_basis.lock().unwrap() = Some(
            dugite_ledger::validation::Phase2Basis::of(&ls.epochs.protocol_params),
        );
        // The refused block is undone from the LedgerSeq, so it must know the stake and the
        // parameters given to the ledger directly: without them the node leads no later slot.
        let anchor = ls.clone_without_utxos();
        h.node.ledger_seq.write().await.reset_anchor(anchor);
    }
    let failing = signed_failing_mint(&sk, input(0x6a), input(0x6b), &cost_models);
    let other = signed_spend(&sk, input(0x6c), 10_000_000);
    let hashes = (failing.hash, other.hash);
    for tx in [failing, other] {
        h.node.mempool.add_tx(tx.hash, tx, 600).expect("pooled");
    }
    hashes
}

/// A forged block the ledger refuses is not announced, and its eviction of the block's txs runs
/// inside a sync window AFTER the ledger's write guard is released: with the pool's state held,
/// the forge waits for the state with the ledger free to read (a submitter holding the state
/// waits for exactly that read, so a window under the guard would deadlock).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_forged_block_the_ledger_refuses_is_not_announced_and_evicts_outside_the_ledger_guard() {
    let mut h = Harness::new(9).await;
    let parent = h.bootstrap(Era::Conway, 9).await;
    let (failing_h, other_h) = pool_a_refused_block(&mut h).await;
    let pool = h.node.mempool.clone();
    let mut rx = Announced::by(&h).await;
    let ledger = h.node.ledger_state.clone();
    let h_chain_db = h.node.chain_db.clone();
    let stored_before = h_chain_db.read().await.volatile_block_count();

    // Hold the state: the forge that reaches the eviction waits at the window.
    let state = pool.lock_state().await;
    let mut stalled = None;
    for slot in parent.0 + 1..EPOCH_LENGTH - 1 {
        let mut f = forge_at(&mut h.node, slot);
        if stalls!(f, 1000) {
            stalled = Some((slot, f));
            break;
        }
    }
    let (refused_slot, mut forge) =
        stalled.expect("a slot the pool leads: the refused block reaches the eviction");
    assert!(
        ledger.try_read().is_ok(),
        "the eviction waits for the pool's state with the ledger's write guard RELEASED"
    );
    assert!(
        pool.contains(&failing_h) && pool.contains(&other_h),
        "the eviction waits for the state"
    );
    // The refused block is no longer stored nor selected, though the eviction still waits: the
    // ledger reads at the parent, and so does the store.
    let parent_point = Point::Specific(SlotNo(parent.0), parent.1);
    assert_eq!(
        h_chain_db.read().await.get_tip().point,
        parent_point,
        "the store's tip is the parent, not the refused block"
    );
    assert_eq!(
        h_chain_db.read().await.volatile_block_count(),
        stored_before,
        "the refused block is no longer stored while the eviction waits"
    );
    drop(state);
    forge.as_mut().await;
    assert!(
        !pool.contains(&failing_h) && !pool.contains(&other_h),
        "every tx of the refused block was evicted"
    );
    nothing_announced(&mut rx, "a forged block the ledger refused").await;
    drop(forge);
    assert_eq!(
        ledger.read().await.tip.point,
        parent_point,
        "the ledger is where it was"
    );
    // The store's tip, which ChainSync, N2C and the next forge read, is still the parent. (What
    // a follower that was already served the block is told: `refused_block_follower_tests`.)
    assert_eq!(h_chain_db.read().await.get_tip().point, parent_point);
    let invalid = h.node.chain_sel_handle.as_ref().expect("chain selection");
    let invalid = invalid.invalid_cache.read().await.hash_set();
    assert_eq!(
        invalid.len(),
        1,
        "the refused block is recorded as invalid (`ChainSel.hs`, `cdbInvalid`)"
    );

    // The next block this node forges extends the parent.
    let mut next = None;
    for slot in refused_slot + 1..EPOCH_LENGTH - 1 {
        forge_at(&mut h.node, slot).await;
        let tip = ledger.read().await.tip.point.clone();
        if tip != parent_point {
            next = Some(tip);
            break;
        }
    }
    let next = next.expect("the node leads a later slot and its block is adopted");
    let ann = rx.next().await.expect("and announces it");
    assert_eq!(next.hash(), Some(&ann.1));
    let db = h_chain_db.read().await;
    assert_eq!(db.get_tip().point, next);
    let (_, _, prev) = db.get_volatile_block_link(next.hash().unwrap()).unwrap();
    assert_eq!(prev, parent.1, "the new block's parent");
}

/// A forged block that applies is announced only after the ledger applied it, before the
/// mempool's sync, which waits for a submitter's state without holding the announcement back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_forged_block_is_announced_after_it_applies_and_before_the_mempool_sync() {
    let mut h = Harness::new(9).await;
    let parent = h.bootstrap(Era::Conway, 9).await;
    h.enable_forging().await;
    fund(&h, &[0x71]).await;
    let sk = spender();
    let tx = signed_spend(&sk, input(0x71), 10_000_000);
    let pool = h.node.mempool.clone();
    pool.add_tx(tx.hash, tx.clone(), 600).expect("pooled");
    let mut rx = Announced::by(&h).await;
    let (ledger, chain_db) = (h.node.ledger_state.clone(), h.node.chain_db.clone());

    let state = pool.lock_state().await;
    let read = ledger.read().await;
    let mut stalled = None;
    for slot in parent.0 + 1..EPOCH_LENGTH - 1 {
        let mut f = forge_at(&mut h.node, slot);
        if stalls!(f, 1000) {
            stalled = Some((slot, f));
            break;
        }
    }
    let (slot, mut forge) = stalled.expect("a slot the pool leads");
    nothing_announced(&mut rx, "before the ledger has applied the forged block").await;
    drop(read);

    let ann = tokio::select! {
        _ = &mut forge => panic!("the forge finished while a submitter held the state"),
        a = tokio::time::timeout(Duration::from_secs(10), rx.recv()) => {
            a.expect("announced without waiting for the mempool's state")
        }
    };
    assert_eq!(ann.0, slot);
    let applied = ledger.read().await.tip.point.clone();
    assert_eq!(
        applied,
        Point::Specific(SlotNo(slot), ann.1),
        "the ledger tip is the announced block"
    );
    assert_eq!(
        chain_db.read().await.get_tip().point,
        applied,
        "and the block is in the chain store"
    );
    assert!(
        pool.contains(&tx.hash),
        "the mempool's sync has not run: the sweep is strictly after the announcement"
    );
    drop(state);
    forge.as_mut().await;
    assert!(
        !pool.contains(&tx.hash),
        "the sync ran once the state was free"
    );
}
