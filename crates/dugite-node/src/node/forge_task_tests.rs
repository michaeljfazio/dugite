//! The forger's task ([`super::forge_task`]), and what it reads and prepares.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use dugite_primitives::block::{Block, Point};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::Transaction;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use super::announce_order_tests::{fund, input};
use super::era_tag_tests::Harness;
use super::forge_clock::SlotSignal;
use super::forge_task::{ForgeTask, OwnBlock, ToApply};
use super::forging_reload_tests::leader_slot;
use super::startup_replay_tests::{signed_spend, spender};
use super::visible_chain::Step;

const PV: u64 = 10;
const SOON: Duration = Duration::from_secs(20);
/// In which nothing happens.
const QUIET: Duration = Duration::from_millis(300);

/// A producer on its first block, with outputs to spend.
async fn producer() -> (Harness, u64) {
    let mut h = Harness::new(PV).await;
    let (tip, _) = h.bootstrap(Era::Conway, PV).await;
    h.enable_forging().await;
    fund(&h, &[1, 2, 3, 4]).await;
    (h, tip)
}

fn pooled(h: &Harness, tag: u8) -> Hash32 {
    let tx: Transaction = signed_spend(&spender(), input(tag), 10_000_000);
    let hash = tx.hash;
    h.node.mempool.add_tx(hash, tx, 300).expect("pooled");
    hash
}

fn txs(block: &Block) -> Vec<Hash32> {
    block.transactions.iter().map(|tx| tx.hash).collect()
}

/// The task alone. The test is its clock and its run loop.
struct Task {
    h: Harness,
    clock: watch::Sender<SlotSignal>,
    blocks: mpsc::Receiver<ToApply>,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl Task {
    fn of(h: Harness) -> Self {
        let (clock, slots) = watch::channel(SlotSignal::None);
        let (to_run_loop, blocks) = mpsc::channel(4);
        let (stop, shutdown) = watch::channel(false);
        let task = ForgeTask {
            forger: h.node.new_forger(),
            clock: slots,
            blocks: to_run_loop,
            shutdown,
        };
        let task = tokio::spawn(task.run());
        Task {
            h,
            clock,
            blocks,
            stop,
            task,
        }
    }

    /// `slot` begins.
    fn slot(&self, slot: u64) {
        let began = Some(tokio::time::Instant::now());
        let _ = self
            .clock
            .send_replace(SlotSignal::Slot(SlotNo(slot), began));
    }

    /// The node has started in `slot`.
    fn in_slot(&self, slot: u64) {
        let _ = self
            .clock
            .send_replace(SlotSignal::Slot(SlotNo(slot), None));
    }

    fn checks(&self) -> u64 {
        count(&self.h.node.metrics.leader_checks_total)
    }

    async fn checked(&self, checks: u64) {
        let start = std::time::Instant::now();
        while self.checks() < checks {
            assert!(start.elapsed() < SOON, "{} of {checks}", self.checks());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn own_block(&mut self) -> OwnBlock {
        let next = tokio::time::timeout(SOON, self.blocks.recv()).await;
        match next.expect("a block of ours").expect("the task runs") {
            ToApply::Own(own) => own,
            ToApply::Fetched(_) => panic!("not ours"),
        }
    }

    /// As the run loop does it: the copy of the ledger is made before the forger goes on.
    async fn process(&mut self, own: OwnBlock) {
        let (held, _) = tokio::sync::oneshot::channel();
        let OwnBlock { block, processed } = own;
        let own = OwnBlock {
            block,
            processed: held,
        };
        self.h.node.apply_own_block(own).await;
        self.h.node.copy_ledger_for_forger().await;
        drop(processed);
    }

    async fn no_block(&mut self) {
        let next = tokio::time::timeout(QUIET, self.blocks.recv()).await;
        assert!(next.is_err(), "{next:?}");
    }
}

fn count(c: &AtomicU64) -> u64 {
    c.load(Ordering::Relaxed)
}

/// The application of a block, which can last seconds at an epoch change, does not hold the
/// forger up: every slot is checked when it begins, and the block of one that we lead is made on
/// the tip that peers see. It is the run loop that stores it.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_being_applied_does_not_hold_the_forger_up() {
    let (h, tip) = producer().await;
    let on = h.ledger_tip_point().await;
    let leads = leader_slot(&h, tip + 3).await;
    h.node.copy_ledger_for_forger().await;
    let applying = h.node.ledger_state.clone().write_owned().await;
    let mut t = Task::of(h);
    t.in_slot(tip + 1);
    let mut ours: Option<Block> = None;
    for (checks, slot) in (1..).zip(tip + 2..=leads) {
        t.slot(slot);
        let start = std::time::Instant::now();
        while t.checks() < checks {
            assert!(start.elapsed() < SOON, "slot {slot} is not checked");
            // The one before may be ours too: the forger goes on when its block is taken.
            let next = tokio::time::timeout(Duration::from_millis(5), t.blocks.recv()).await;
            if let Ok(Some(ToApply::Own(own))) = next {
                ours = Some(own.block);
            }
        }
    }
    let ours = loop {
        match ours {
            Some(ours) if ours.slot().0 == leads => break ours,
            _ => ours = Some(t.own_block().await.block),
        }
    };
    assert_eq!(Some(ours.prev_hash()), on.hash());
    assert_eq!(count(&t.h.node.metrics.forge_slots_missed_total), 0);
    drop(applying);
}

/// The task goes on when its block is processed, and until then the credentials cannot be
/// replaced.
#[tokio::test(flavor = "multi_thread")]
async fn the_task_waits_for_what_becomes_of_its_block() {
    let (h, tip) = producer().await;
    let leads = leader_slot(&h, tip + 2).await;
    h.node.copy_ledger_for_forger().await;
    let mut t = Task::of(h);
    t.in_slot(tip + 1);
    t.slot(leads);
    let own = t.own_block().await;
    let checks = t.checks();

    t.slot(leads + 1);
    let forging = t.h.node.forging.clone();
    let mut replaced = tokio::spawn(async move { forging.replace(None).await });
    let waits = tokio::time::timeout(QUIET, &mut replaced).await;
    assert!(waits.is_err(), "acknowledged with a block on its way");
    assert_eq!(t.checks(), checks);

    t.h.node.apply_own_block(own).await;
    replaced.await.unwrap();
    assert_eq!(t.h.ledger_tip_point().await.slot(), Some(SlotNo(leads)));
    t.slot(leads + 2);
    t.no_block().await;
    assert_eq!(t.checks(), checks, "no credentials, no check");

    t.stop.send_replace(true);
    let ended = tokio::time::timeout(SOON, &mut t.task).await;
    ended.expect("the task ends").expect("without a panic");
}

/// Our block took three slots to process, as the first of an epoch can, and we lead the slot after
/// it too. Its block is made late, on the one before, and has no transactions: there was no time to
/// choose any. The slots between it and the current one are lost.
#[tokio::test(flavor = "multi_thread")]
async fn the_slot_after_a_slow_block_of_ours_is_not_lost() {
    let (h, tip) = producer().await;
    let mut leads = leader_slot(&h, tip + 2).await;
    while leader_slot(&h, leads + 1).await != leads + 1 {
        leads = leader_slot(&h, leads + 1).await;
    }
    h.node.copy_ledger_for_forger().await;
    let mut t = Task::of(h);
    t.in_slot(leads - 1);
    t.slot(leads);
    let own = t.own_block().await;
    let first = own.block.clone();
    assert_eq!(first.slot(), SlotNo(leads));
    let checks = t.checks();
    pooled(&t.h, 1);
    t.slot(leads + 3);
    t.process(own).await;

    let late = t.own_block().await;
    assert_eq!(late.block.slot(), SlotNo(leads + 1));
    assert_eq!(late.block.prev_hash(), first.hash());
    assert_eq!(txs(&late.block), []);
    assert_eq!(t.checks(), checks + 1);
    t.process(late).await;
    t.checked(checks + 2).await;
    // Slot `leads + 2` alone.
    assert_eq!(count(&t.h.node.metrics.forge_slots_missed_total), 1);
}

/// Two blocks for one slot stay impossible over a restart: the process before may have made one
/// in the slot in which this one finds itself. cardano-node checks that slot again.
#[tokio::test(flavor = "multi_thread")]
async fn no_block_in_the_slot_of_the_start() {
    let (h, tip) = producer().await;
    let leads = leader_slot(&h, tip + 1).await;
    h.node.copy_ledger_for_forger().await;
    let mut t = Task::of(h);
    t.in_slot(leads);
    t.no_block().await;
    assert_eq!(t.checks(), 0);
    // New credentials in the same slot make no difference.
    let credentials = super::era_tag_tests::pool_credentials().0;
    t.h.node.forging.replace(Some(credentials)).await;
    t.no_block().await;
    assert_eq!(t.checks(), 0);
    t.slot(leads + 1);
    t.checked(1).await;
}

/// A node that was there before the slot began has made no block in it yet.
#[tokio::test(flavor = "multi_thread")]
async fn a_first_slot_that_the_clock_has_waited_for_is_checked() {
    let (h, tip) = producer().await;
    let leads = leader_slot(&h, tip + 1).await;
    h.node.copy_ledger_for_forger().await;
    let mut t = Task::of(h);
    t.slot(leads);
    let own = t.own_block().await;
    assert_eq!(own.block.slot(), SlotNo(leads));
}

/// Forging begins with the first copy of the ledger. A slot without one is not spent.
#[tokio::test(flavor = "multi_thread")]
async fn a_slot_waits_for_the_first_copy() {
    let (h, tip) = producer().await;
    let leads = leader_slot(&h, tip + 1).await;
    let mut t = Task::of(h);
    t.slot(leads);
    t.no_block().await;
    assert_eq!(t.checks(), 0);
    t.h.node.copy_ledger_for_forger().await;
    let own = t.own_block().await;
    assert_eq!(own.block.slot(), SlotNo(leads));
}

/// The transactions are chosen before the slot begins, and go into the block if its predecessor
/// is the one they were chosen on. On another one they are chosen again.
#[tokio::test(flavor = "multi_thread")]
async fn a_prepared_block_is_taken_on_its_own_predecessor_only() {
    for moves in [false, true] {
        let (mut h, tip) = producer().await;
        let first = pooled(&h, 1);
        let leads = leader_slot(&h, tip + 10).await;
        h.node.copy_ledger_for_forger().await;
        let forging = h.node.forging.clone();
        let session = forging.begin().await.expect("credentials");
        h.node
            .forger()
            .prepare(&session, SlotNo(leads), &|| false)
            .await;
        let second = pooled(&h, 2);
        if moves {
            let Point::Specific(_, hash) = h.ledger_tip_point().await else {
                panic!("a block");
            };
            let (_, cbor) = h
                .honest_leader_block(Era::Conway, PV, tip + 1, leads, 2, hash)
                .await;
            h.deliver(&cbor).await;
            h.node.copy_ledger_for_forger().await;
        }
        let on = h.ledger_tip_point().await;
        let ours = h.node.forger().forge(&session, SlotNo(leads)).await;
        let ours = ours.expect("we lead the slot");
        assert_eq!(Some(ours.prev_hash()), on.hash());
        match moves {
            false => assert_eq!(txs(&ours), [first]),
            true => assert_eq!(txs(&ours), [first, second]),
        }
        let (processed, _) = tokio::sync::oneshot::channel();
        let own = OwnBlock {
            block: ours.clone(),
            processed,
        };
        h.node.apply_own_block(own).await;
        assert_eq!(h.ledger_tip_point().await.hash(), Some(ours.hash()));
    }
}

/// With `PreparedForging` false the transactions are chosen when the slot has begun, and one that
/// came just before it is in the block.
#[tokio::test(flavor = "multi_thread")]
async fn without_prepared_forging_nothing_is_chosen_before_the_slot() {
    for prepares in [true, false] {
        let (mut h, tip) = producer().await;
        h.node.config.prepared_forging = Some(prepares);
        let first = pooled(&h, 1);
        let leads = leader_slot(&h, tip + 1).await;
        h.node.copy_ledger_for_forger().await;
        let forging = h.node.forging.clone();
        let session = forging.begin().await.expect("credentials");
        let forger = h.node.forger();
        forger.prepare(&session, SlotNo(leads), &|| false).await;
        let second = pooled(&h, 2);
        let ours = h.node.forger().forge(&session, SlotNo(leads)).await;
        let ours = txs(&ours.expect("we lead the slot"));
        match prepares {
            true => assert_eq!(ours, [first], "control"),
            false => assert_eq!(ours, [first, second]),
        }
    }
}

/// What was prepared for one slot goes into no other.
#[tokio::test(flavor = "multi_thread")]
async fn a_prepared_block_is_for_its_slot_only() {
    let (mut h, tip) = producer().await;
    let first = pooled(&h, 1);
    let leads = leader_slot(&h, tip + 1).await;
    let later = leader_slot(&h, leads + 1).await;
    h.node.copy_ledger_for_forger().await;
    let forging = h.node.forging.clone();
    let session = forging.begin().await.expect("credentials");
    let forger = h.node.forger();
    forger.prepare(&session, SlotNo(leads), &|| false).await;
    let second = pooled(&h, 2);
    let ours = h.node.forger().forge(&session, SlotNo(later)).await;
    assert_eq!(txs(&ours.expect("we lead it")), [first, second]);
}

/// The slot begins while the block is being prepared: it has what was chosen by then.
#[tokio::test(flavor = "multi_thread")]
async fn preparing_ends_when_the_slot_begins() {
    let (mut h, tip) = producer().await;
    let pool = [pooled(&h, 1), pooled(&h, 2), pooled(&h, 3)];
    let leads = leader_slot(&h, tip + 1).await;
    h.node.copy_ledger_for_forger().await;
    let forging = h.node.forging.clone();
    let session = forging.begin().await.expect("credentials");
    // Asked before each transaction.
    let asked = AtomicU64::new(0);
    let begins = || asked.fetch_add(1, Ordering::SeqCst) >= 2;
    let forger = h.node.forger();
    forger.prepare(&session, SlotNo(leads), &begins).await;
    let ours = h.node.forger().forge(&session, SlotNo(leads)).await;
    assert_eq!(txs(&ours.expect("we lead the slot")), pool[..2]);
}

/// An epoch change that takes longer than there is time for holds up no block.
#[tokio::test]
async fn work_that_is_not_done_in_time_is_not_waited_for() {
    let (end, ended) = std::sync::mpsc::channel::<()>();
    let started = std::time::Instant::now();
    let soon = || started.elapsed() > Duration::from_millis(20);
    let work = move || ended.recv().is_ok();
    assert_eq!(super::forge_task::until(&soon, work).await, None);
    drop(end);
    assert_eq!(super::forge_task::until(&|| false, || 1).await, Some(1));
}

/// The copies follow the visible chain, while somebody forges on a chain that is near the clock.
#[tokio::test(flavor = "multi_thread")]
async fn the_ledger_is_copied_at_every_tip_that_is_needed() {
    let (mut h, tip) = producer().await;
    let ledgers = h.node.visible_chain.ledgers();
    let tips = || {
        let ledgers = ledgers.borrow();
        let tip = |at: &Option<std::sync::Arc<super::visible_chain::TipLedger>>| {
            at.as_ref().map(|at| at.state.tip.point.clone())
        };
        (tip(&ledgers.newest), tip(&ledgers.before))
    };
    let first = h.ledger_tip_point().await;
    h.node.wall_clock_slot_for_test = Some(tip + 100_000);
    h.node.show_applied_chain(Step::Tick).await;
    assert_eq!(tips(), (None, None));
    h.node.wall_clock_slot_for_test = Some(tip + 2);
    h.node.show_applied_chain(Step::Tick).await;
    assert_eq!(tips(), (Some(first.clone()), None));

    let (_, hash) = (tip, *first.hash().unwrap());
    let (at, cbor) = h
        .honest_leader_block(Era::Conway, PV, tip + 1, tip + 90, 2, hash)
        .await;
    h.deliver(&cbor).await;
    let second = h.ledger_tip_point().await;
    assert_eq!(second.slot(), Some(SlotNo(at)), "control");
    assert_eq!(tips(), (Some(second.clone()), Some(first.clone())));
    assert_eq!(
        ledgers.borrow().newest.as_ref().unwrap().prev_hash,
        first.hash().copied()
    );
    // The same tip again is no new one.
    h.node.show_applied_chain(Step::Settled).await;
    assert_eq!(tips(), (Some(second), Some(first)));

    h.node.forging.replace(None).await;
    h.node.show_applied_chain(Step::Tick).await;
    assert_eq!(tips(), (None, None), "nobody forges");
}

/// What a future holds across its awaits is on the stack of everything that makes or moves it. With
/// one ledger by value in `show_applied_chain`, a start of the node needed 120 KB more, and a test
/// of it overflowed its stack. Whatever makes one of these larger belongs in a box.
#[tokio::test(flavor = "multi_thread")]
async fn the_futures_of_the_node_hold_no_ledger_by_value() {
    use std::mem::{size_of, size_of_val};
    let mut h = Harness::new(PV).await;
    let (_stop, shutdown) = watch::channel(false);
    let show = size_of_val(&h.node.show_applied_chain(Step::Tick));
    let replay = size_of_val(&h.node.replay_ledger_from_storage(shutdown));
    let run = size_of_val(&h.node.run_until_stopped());
    let node = size_of::<super::Node>();
    let sizes = format!("show {show}, replay {replay}, run {run}, node {node}");
    assert!(
        show < size_of::<dugite_ledger::LedgerState>() / 4,
        "{sizes}"
    );
    assert!(replay < 24 * 1024, "{sizes}");
    assert!(run < 56 * 1024, "{sizes}");
    assert!(node < 6 * 1024, "{sizes}");
}

/// The same for the forger's task, whose frames are on a worker's stack.
#[tokio::test(flavor = "multi_thread")]
async fn the_future_of_the_forger_is_small() {
    let (h, _) = producer().await;
    let (_clock, slots) = watch::channel(SlotSignal::None);
    let (blocks, _run_loop) = mpsc::channel(4);
    let (_stop, shutdown) = watch::channel(false);
    let task = ForgeTask {
        forger: h.node.new_forger(),
        clock: slots,
        blocks,
        shutdown,
    };
    let size = std::mem::size_of_val(&task.run());
    assert!(
        size < std::mem::size_of::<dugite_ledger::LedgerState>(),
        "{size}"
    );
}
