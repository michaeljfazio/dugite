//! The header states of our own chain ([`dugite_ledger::state::header_state`]) after a
//! restart: a peer on any fork the node could switch to is judged from the first header on.
//!
//! The history is not in a ledger snapshot. A start applies the last k blocks again,
//! from a snapshot that is k deep, and that fills it.

use std::sync::atomic::{AtomicU64, Ordering};

use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;

use super::era_tag_tests::Harness;
use super::header_check_tests::{wins, wire, CONWAY};
use super::header_shadow::{Finding, LeftOut, PeerShadow, Unplaced};
use super::header_shadow_tests::{send, Log};
use super::restart_rollback_tests::{graceful_stop, node_config_with, reopen_with};
use super::startup_replay_tests::{copy_crash_image, extend, lsm_storage};
use super::vrf_output_tests::signed_block;

const K: u64 = 7;
const TIP_BLOCK: u64 = 16;
/// How many of our blocks the switch to each fork takes back.
const DEPTHS: [u64; 3] = [1, 5, K - 1];

fn point((slot, hash): (u64, Hash32)) -> Point {
    Point::Specific(SlotNo(slot), hash)
}

fn read(n: &AtomicU64) -> u64 {
    n.load(Ordering::Relaxed)
}

/// B1 to B16, with a ledger snapshot at B9: exactly k deep, so that the start applies
/// k blocks and not one more. All blocks are in epoch 0.
async fn chain(storage: &dugite_storage::StorageConfig) -> (Harness, Vec<(u64, Hash32)>) {
    let mut h = Harness::new_with_config(
        CONWAY.1,
        K,
        storage.clone(),
        |g| g,
        |dir| node_config_with(dir, Some(K)),
    )
    .await;
    h.node.volatile_retain_override = Some(10_000);
    let mut blocks = vec![h.bootstrap(Era::Conway, CONWAY.1).await];
    for number in 2..=TIP_BLOCK {
        let tip = *blocks.last().unwrap();
        blocks.push(extend(&mut h, tip.0 + 1, number, tip.1).await);
        if number == TIP_BLOCK - K {
            h.node.save_ledger_snapshot().await;
        }
    }
    (h, blocks)
}

/// Where a block is, its header as ChainSync sends it, and the block.
type ForkBlock = ((u64, Hash32), Vec<u8>, Vec<u8>);

/// One more block than it takes to replace ours, and the next.
struct Fork {
    parent: (u64, Hash32),
    blocks: Vec<ForkBlock>,
}

/// A chain of the pool that leaves ours `depth` blocks below the tip.
async fn fork(h: &Harness, blocks: &[(u64, Hash32)], depth: u64) -> Fork {
    let at = (TIP_BLOCK - depth) as usize - 1;
    let parent = blocks[at];
    let mut fork = Fork {
        parent,
        blocks: Vec::new(),
    };
    let mut prev = parent.1;
    // In the slot of our own next block it would be that block.
    for slot in blocks[at + 1].0 + 1.. {
        let number = TIP_BLOCK - depth + 1 + fork.blocks.len() as u64;
        let mut won = false;
        let cbor = signed_block(h, CONWAY, slot, number, prev, |hd| won = wins(hd)).await;
        if won {
            let (tip, header) = wire(h, &cbor);
            prev = tip.hash;
            fork.blocks.push(((slot, prev), header, cbor));
            if fork.blocks.len() as u64 == depth + 2 {
                break;
            }
        }
    }
    fork
}

fn session(h: &Harness, at: (u64, Hash32)) -> PeerShadow {
    let mut peer = PeerShadow::new(
        h.node.header_shadow.clone(),
        &h.node.consensus,
        "127.0.0.1:1".parse().unwrap(),
    );
    peer.anchor(&point(at));
    peer
}

/// Every header sent was judged, and found right.
fn all_judged(h: &Harness, sent: u64, when: &str) {
    let m = &h.node.metrics;
    assert_eq!(read(&m.header_check_received_total), sent, "{when}");
    assert_eq!(
        read(&m.header_check_accepted_total) + read(&m.header_check_repeated_total),
        sent,
        "{when}: judged and accepted"
    );
    assert_eq!(read(&m.header_history_lost_total), 0, "{when}");
    assert_eq!(read(&m.header_check_state_mismatches_total), 0, "{when}");
    assert_eq!(read(&m.header_check_false_refusals_total), 0, "{when}");
}

/// The node is stopped, or killed, and starts again. Peers on forks 1, 5 and k - 1 blocks
/// deep send their headers: all are judged. The node then switches to one of them, and the
/// next headers of all three are judged too, and those of a new session.
async fn every_fork_is_judged_after_a_restart(storage: dugite_storage::StorageConfig, stop: bool) {
    let (h, blocks) = chain(&storage).await;
    if stop {
        graceful_stop(&h).await;
    } else {
        super::utxo_pairing_tests::flush_store(&h.node).await;
        let mut db = h.node.chain_db.write().await;
        db.persist().expect("persist");
        db.sync_volatile_wal().expect("sync");
    }
    let mut images = Vec::new();
    for _ in DEPTHS {
        let image = tempfile::tempdir().expect("tempdir");
        copy_crash_image(h.dir.path(), image.path());
        images.push(image);
    }
    drop(h);

    for (image, adopted) in images.into_iter().zip(0..) {
        let mut h = reopen_with(image, &storage, K).await;
        // As `run` does before it connects to anyone.
        h.node.consensus.set_strict_verification(true);
        h.node
            .publish_ledger_view(&*h.node.ledger_state.read().await);
        let tip = blocks[TIP_BLOCK as usize - 1];
        assert_eq!(h.ledger_tip_point().await, point(tip), "control");
        let states = h.node.ledger_state.read().await.header_history().len();
        assert_eq!(states as u64, K, "the start has filled the history");

        let mut forks = Vec::new();
        let mut peers = Vec::new();
        let mut sent = 0;
        for depth in DEPTHS {
            let fork = fork(&h, &blocks, depth).await;
            let mut peer = session(&h, fork.parent);
            for (_, header, _) in &fork.blocks[..=depth as usize] {
                send(&mut peer, header).await;
                sent += 1;
            }
            all_judged(&h, sent, &format!("a fork {depth} deep"));
            forks.push(fork);
            peers.push(peer);
        }

        let depth = DEPTHS[adopted];
        let (last, new) = forks[adopted].blocks.split_last().unwrap();
        for (_, _, cbor) in new {
            h.deliver(cbor).await;
        }
        let want = point(new.last().unwrap().0);
        assert_eq!(h.chain_db_tip_point().await, want, "{depth}: adopted");
        assert_eq!(h.ledger_tip_point().await, want, "{depth}: adopted");
        for (peer, fork) in peers.iter_mut().zip(&forks) {
            send(peer, &fork.blocks.last().unwrap().1).await;
            sent += 1;
        }
        all_judged(&h, sent, &format!("after a switch {depth} deep"));

        // A session that starts now, where our old chain and the new one part, and one
        // at our new tip.
        let mut late = session(&h, forks[adopted].parent);
        for (_, header, _) in &forks[adopted].blocks {
            send(&mut late, header).await;
            sent += 1;
        }
        let mut late = session(&h, new.last().unwrap().0);
        send(&mut late, &last.1).await;
        all_judged(&h, sent + 1, &format!("new, after a switch {depth} deep"));
        assert!(h.node.ledger_halted().is_none());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_fork_is_judged_after_a_stop_in_memory() {
    let mut storage = dugite_storage::StorageConfig::default();
    storage.utxo.backend = dugite_storage::UtxoBackend::InMemory;
    every_fork_is_judged_after_a_restart(storage, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn every_fork_is_judged_after_a_stop_lsm() {
    every_fork_is_judged_after_a_restart(lsm_storage(), true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn every_fork_is_judged_after_a_crash_in_memory() {
    let mut storage = dugite_storage::StorageConfig::default();
    storage.utxo.backend = dugite_storage::UtxoBackend::InMemory;
    every_fork_is_judged_after_a_restart(storage, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn every_fork_is_judged_after_a_crash_lsm() {
    every_fork_is_judged_after_a_restart(lsm_storage(), false).await;
}

/// A peer that we agreed with on our tip, after a restart, rolls back below that
/// intersection, to blocks 1, 5 and k - 1 below our tip in turn, and sends another chain
/// of the pool from each. cardano-node takes such a rollback while the point is on the
/// peer's fragment, which starts k blocks below our tip (`attemptRollback`,
/// ouroboros-consensus 5.5.0.0 `MiniProtocol/ChainSync/Client.hs` L2067-2079, called at
/// L1549), and validates what follows. So here: every header is judged and passes, by
/// the states that the start has made again.
///
/// A rollback to a block below those states is one that cardano-node ends as
/// `RolledBackPastIntersection` (L1579). The session code ends it too
/// (`intersection_tests`); the header check, asked all the same, has no state there and
/// judges nothing: the header neither passes nor is its sender refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_below_the_intersection_is_judged_after_a_stop() {
    let mut storage = dugite_storage::StorageConfig::default();
    storage.utxo.backend = dugite_storage::UtxoBackend::InMemory;
    let (h, blocks) = chain(&storage).await;
    graceful_stop(&h).await;
    let image = tempfile::tempdir().expect("tempdir");
    copy_crash_image(h.dir.path(), image.path());
    drop(h);
    let mut h = reopen_with(image, &storage, K).await;
    h.node.consensus.set_strict_verification(true);
    h.node
        .publish_ledger_view(&*h.node.ledger_state.read().await);
    let tip = blocks[TIP_BLOCK as usize - 1];
    assert_eq!(h.ledger_tip_point().await, point(tip), "control");

    // The next block on our tip, as the peer has it.
    let mut on_tip = None;
    for slot in tip.0 + 1.. {
        let mut won = false;
        let cbor = signed_block(&h, CONWAY, slot, TIP_BLOCK + 1, tip.1, |hd| won = wins(hd)).await;
        if won {
            on_tip = Some(wire(&h, &cbor).1);
            break;
        }
    }
    let mut peer = session(&h, tip);
    let mut sent = 0;
    assert_eq!(send(&mut peer, &on_tip.unwrap()).await, Finding::Passed);
    sent += 1;
    for depth in DEPTHS {
        let fork = fork(&h, &blocks, depth).await;
        peer.anchor(&point(fork.parent));
        for (at, header, _) in &fork.blocks {
            let found = send(&mut peer, header).await;
            assert_eq!(found, Finding::Passed, "{depth} deep, slot {}", at.0);
            sent += 1;
        }
        all_judged(
            &h,
            sent,
            &format!("a rollback {depth} below the intersection"),
        );
    }

    // Below the states of our last k blocks.
    let deep = blocks[(TIP_BLOCK - K) as usize - 2];
    peer.anchor(&point(deep));
    let mut below = None;
    for slot in deep.0 + 1.. {
        let mut won = false;
        let number = TIP_BLOCK - K;
        let cbor = signed_block(&h, CONWAY, slot, number, deep.1, |hd| won = wins(hd)).await;
        // In the slot of our own next block it would be that block.
        if won && slot != blocks[(TIP_BLOCK - K) as usize - 1].0 {
            below = Some((slot, wire(&h, &cbor).1));
            break;
        }
    }
    let (slot, below) = below.unwrap();
    assert!(
        matches!(peer.standing(SlotNo(slot)), Err(Unplaced::NoState)),
        "nothing to judge by"
    );
    assert_eq!(
        send(&mut peer, &below).await,
        Finding::LeftOut(LeftOut::NoState)
    );
    let m = &h.node.metrics;
    assert_eq!(read(&m.header_check_received_total), sent + 1);
    assert_eq!(
        read(&m.header_check_accepted_total) + read(&m.header_check_repeated_total),
        sent,
        "the header below our states has not passed"
    );
    assert_eq!(
        read(&m.header_check_refused_total),
        0,
        "and nobody is refused"
    );
}

const LOST: &str = "Header states of our own last k blocks are lost";

/// A node that was killed and started again, and has applied two more blocks: the
/// snapshot at B9 is older than every header state it has.
async fn two_blocks_after_a_start(
    storage: &dugite_storage::StorageConfig,
) -> (Harness, Vec<(u64, Hash32)>) {
    let (h, mut blocks) = chain(storage).await;
    super::utxo_pairing_tests::flush_store(&h.node).await;
    {
        let mut db = h.node.chain_db.write().await;
        db.persist().expect("persist");
        db.sync_volatile_wal().expect("sync");
    }
    let image = tempfile::tempdir().expect("tempdir");
    copy_crash_image(h.dir.path(), image.path());
    drop(h);
    let mut h = reopen_with(image, storage, K).await;
    h.node
        .publish_ledger_view(&*h.node.ledger_state.read().await);
    for number in TIP_BLOCK + 1..=TIP_BLOCK + 2 {
        let tip = *blocks.last().unwrap();
        blocks.push(extend(&mut h, tip.0 + 1, number, tip.1).await);
    }
    let history = h.node.ledger_state.read().await.header_history();
    assert_eq!(history.len() as u64, K, "control");
    let snapshot = blocks[(TIP_BLOCK - K) as usize - 1];
    assert!(history.oldest().unwrap().slot.0 > snapshot.0, "control");
    (h, blocks)
}

/// A rollback that the window in memory does not reach goes to a ledger snapshot older
/// than all header states, and applies the blocks up to its target again. Nothing is lost: it is neither
/// counted nor logged.
async fn a_rollback_over_a_snapshot_loses_no_state(storage: dugite_storage::StorageConfig) {
    let (h, blocks) = two_blocks_after_a_start(&storage).await;
    let target = blocks[TIP_BLOCK as usize - 2];
    h.node.reanchor_ledger_seq("an empty window").await;
    let (log, guard) = Log::start();
    assert!(h.node.handle_ledger_rollback(&point(target)).await);
    drop(guard);
    let log = log.take();
    assert!(
        log.contains("restored to a paired snapshot for rollback"),
        "control: {log}"
    );
    assert_eq!(h.ledger_tip_point().await, point(target));
    let history = h.node.ledger_state.read().await.header_history();
    assert_eq!(history.restarts(), 1, "control: the history started again");
    assert_eq!(history.len() as u64, K - 1, "from the snapshot on");
    let m = &h.node.metrics;
    assert_eq!(read(&m.header_history_lost_total), 0);
    assert!(!log.contains(LOST), "{log}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_over_a_snapshot_loses_no_state_in_memory() {
    let mut storage = dugite_storage::StorageConfig::default();
    storage.utxo.backend = dugite_storage::UtxoBackend::InMemory;
    a_rollback_over_a_snapshot_loses_no_state(storage).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_over_a_snapshot_loses_no_state_lsm() {
    a_rollback_over_a_snapshot_loses_no_state(lsm_storage()).await;
}

/// States that are gone when the ledger is published are counted each time, and logged
/// once.
#[tokio::test(flavor = "multi_thread")]
async fn lost_header_states_are_counted_and_logged_once() {
    let (mut h, mut blocks) = two_blocks_after_a_start(&lsm_storage()).await;
    let (log, _guard) = Log::start();
    let mut logged = 0;
    for lost in 1..=2u8 {
        {
            let mut ls = h.node.ledger_state.write().await;
            ls.consensus.evolving_nonce = Hash32::from_bytes([lost; 32]);
            for _ in 0..2 {
                h.node.publish_ledger_view(&ls);
            }
        }
        // The block after it finds the same loss.
        let tip = *blocks.last().unwrap();
        let number = blocks.len() as u64 + 1;
        blocks.push(extend(&mut h, tip.0 + 1, number, tip.1).await);
        let m = &h.node.metrics;
        assert_eq!(read(&m.header_history_lost_total), u64::from(lost));
        logged += log.take().matches(LOST).count();
        assert_eq!(logged, 1);
    }
}
