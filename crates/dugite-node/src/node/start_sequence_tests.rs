//! Starts in a row on one database directory whose stored chain is refused.
//!
//! The best stored chain holds a block the ledger refuses, and the best valid one
//! branches off below the snapshot the start begins at: the rollback window
//! does not reach the branch point, and no snapshot need lie at or below it. Each
//! start here is `Node::new` and `Node::run` on a runtime of its own, whose end
//! releases the directory for the next one, as the end of a process does.
//!
//! cardano-node cannot meet this: its ledger starts at or below the ImmutableDB tip
//! (`LedgerDB/API.hs`, `snapshotTooRecent`) and `initialChainSelection` anchors every
//! candidate at that tip (`ChainDB/Impl/ChainSel.hs`, ouroboros-consensus 5.5.0.0).

use std::path::Path;
use std::time::Duration;

use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use dugite_storage::chain_db::{immutable_chunk_size, DEFAULT_SECURITY_PARAM_K};
use tokio::sync::{mpsc, watch};

use super::body_binding_tests::{forge_with, missing_input_spend};
use super::empty_topology_tests::{counted_clock, empty_topology};
use super::era_tag_tests::{build_node, pool_credentials, Harness};
use super::startup_replay_tests::{extend, lsm_storage};

const PV: u64 = 10;
const K: u64 = 3;

type At = (u64, Hash32);

fn point(at: At) -> Point {
    Point::Specific(SlotNo(at.0), at.1)
}

fn in_memory() -> dugite_storage::StorageConfig {
    let mut s = dugite_storage::StorageConfig::default();
    s.utxo.backend = dugite_storage::UtxoBackend::InMemory;
    s
}

/// The harness genesis with its pool in it: a start from genesis must know the
/// pool that forged the chain.
fn with_the_pool(genesis: String) -> String {
    let (creds, vrf) = pool_credentials();
    let pool = hex::encode(creds.pool_id.as_bytes());
    let stake = hex::encode([0x22; 28]);
    let address = format!("00{}{stake}", hex::encode([0x33; 28]));
    let vrf = hex::encode(vrf.as_bytes());
    // The harness has an empty `initialFunds`; a second one would be refused.
    let without_funds = genesis.replacen(r#""initialFunds": {},"#, "", 1);
    assert_ne!(without_funds, genesis, "the harness genesis has changed");
    let body = without_funds
        .trim_end()
        .strip_suffix('}')
        .expect("an object");
    format!(
        r#"{body}, "initialFunds": {{ "{address}": 10000000000000 }},
        "staking": {{ "stake": {{ "{stake}": "{pool}" }}, "pools": {{ "{pool}": {{
          "cost": 0, "margin": 0, "metadata": null, "owners": [], "pledge": 0,
          "publicKey": "{pool}", "vrf": "{vrf}", "relays": [],
          "rewardAccount": {{ "credential": {{ "keyHash": "{stake}" }}, "network": "Testnet" }}
        }} }} }} }}"#
    )
}

async fn harness(storage: &dugite_storage::StorageConfig) -> Harness {
    let mut h = Harness::new_with_genesis(PV, K, storage.clone(), with_the_pool).await;
    h.node.volatile_retain_override = Some(1000);
    h
}

/// Run `body` as one process: on a runtime that ends with everything it spawned.
fn process<T: Send + 'static, Fut: std::future::Future<Output = T>>(
    body: impl FnOnce() -> Fut + Send + 'static,
) -> T {
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let out = rt.block_on(body());
        rt.shutdown_timeout(Duration::from_secs(20));
        out
    })
    .join()
    .expect("the process")
}

struct Scene {
    dir: tempfile::TempDir,
    /// The snapshot the first start begins at (block 3).
    snapshot: At,
    /// The last valid block of the selected chain (block 4).
    cut: At,
    /// Block 5 of the selected chain, which the ledger refuses.
    refused: At,
    /// A refused block of each chain that has one, `refused` included.
    all_refused: Vec<Hash32>,
    /// The slot the clock stands at, if not a little after the fork.
    clock_at: Option<u64>,
    /// Blocks 3 to 6 of a valid chain that branches off block 2, and their bytes.
    fork: Vec<(At, Vec<u8>)>,
    /// Blocks 1 and 2, on which both chains stand.
    base: Vec<Vec<u8>>,
}

/// Blocks 1 to 4, a refused 5 and a 6 on it, selected and stored as a run that was
/// killed leaves them, with `stored` blocks of the fork. A snapshot at block 3, which is k below 6;
/// with `older`, another one at block 2.
fn scene(storage: &dugite_storage::StorageConfig, stored: usize, older: bool) -> Scene {
    scene_with(storage, stored, older, 0)
}

/// [`scene`] with `more` chains off block 1 or 2 whose block 3 is refused and whose tips
/// are blocks 5 and 6.
fn scene_with(
    storage: &dugite_storage::StorageConfig,
    stored: usize,
    older: bool,
    more: u64,
) -> Scene {
    let storage = storage.clone();
    process(move || async move {
        let mut h = harness(&storage).await;
        let one = h.bootstrap(Era::Conway, PV).await;
        let two = extend(&mut h, one.0 + 1, 2, one.1).await;
        if older {
            h.node.save_ledger_snapshot().await;
        }
        let snapshot = extend(&mut h, two.0 + 1, 3, two.1).await;
        h.node.save_ledger_snapshot().await;
        let cut = extend(&mut h, snapshot.0 + 1, 4, snapshot.1).await;
        let (slot, _) = h
            .honest_leader_block(Era::Conway, PV, cut.0 + 1, cut.0 + 200, 5, cut.1)
            .await;
        let bad = forge_with(&mut h, slot, 5, cut.1, vec![missing_input_spend()]).await;
        let refused = (slot, *h.decode(&bad).unwrap().hash());
        let (_, six) = h
            .honest_leader_block(Era::Conway, PV, slot + 1, slot + 200, 6, refused.1)
            .await;

        // The fork is forged by a node that is on it, so every leader slot is real.
        let mut g = harness(&storage).await;
        assert_eq!(g.bootstrap(Era::Conway, PV).await, one, "the same chain");
        assert_eq!(extend(&mut g, one.0 + 1, 2, one.1).await, two);
        let mut tip = (slot + 10, two.1);
        let mut fork = Vec::new();
        for block_no in 3..=6 {
            let (slot, cbor) = g
                .honest_leader_block(Era::Conway, PV, tip.0 + 1, tip.0 + 200, block_no, tip.1)
                .await;
            tip = (slot, *g.deliver(&cbor).await.hash());
            assert_eq!(g.ledger_tip_point().await, point(tip), "a valid fork");
            fork.push((tip, cbor));
        }
        assert!(tip.0 < super::era_tag_tests::EPOCH_LENGTH, "one epoch");

        let mut planted = Vec::new();
        let mut all_refused = vec![refused.1];
        for n in 0..more {
            // Not at leader slots: a block here is refused for its header or for its
            // transaction, and either is a verdict.
            let (mut prev, first) = if n == 0 { (one, 2) } else { (two, 3) };
            let mut from = tip.0 + 1 + 3 * n;
            for block_no in first..=if n == 1 { 6 } else { 5 } {
                let slot = from;
                let txs = if block_no == 3 {
                    vec![missing_input_spend()]
                } else {
                    vec![]
                };
                let cbor = forge_with(&mut h, slot, block_no, prev.1, txs).await;
                prev = (slot, *h.decode(&cbor).unwrap().hash());
                from = slot + 1;
                planted.push(cbor);
                if block_no == 3 {
                    all_refused.push(prev.1);
                }
            }
            assert!(prev.0 < super::era_tag_tests::EPOCH_LENGTH, "one epoch");
        }

        let mut db = h.node.chain_db.write().await;
        let base = [one, two]
            .map(|at| db.get_block(&at.1).expect("read").expect("stored"))
            .to_vec();
        for cbor in [&bad, &six]
            .into_iter()
            .chain(fork[..stored].iter().map(|f| &f.1))
            .chain(&planted)
        {
            let block = h.decode(cbor).unwrap();
            db.add_block(
                *block.hash(),
                block.slot(),
                block.block_number(),
                *block.prev_hash(),
                cbor.clone(),
            )
            .expect("store");
        }
        db.persist().expect("persist");
        db.sync_volatile_wal().expect("sync");
        drop(db);
        let dir = std::mem::replace(&mut h.dir, tempfile::tempdir().unwrap());
        Scene {
            dir,
            snapshot,
            cut,
            refused,
            all_refused,
            clock_at: None,
            fork,
            base,
        }
    })
}

/// How a start ended, and where it began.
#[derive(Debug)]
struct Start {
    from: Point,
    halted: Option<String>,
    ledger: Point,
    chain: Point,
    stores_refused: bool,
    /// How many of [`Scene::all_refused`] are stored at the end.
    refused_left: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum Until {
    /// The node runs, or halts.
    Runs,
    /// Killed when the replay is over and the chain and the ledger agree.
    Settled,
}

async fn open(dir: &Path, storage: dugite_storage::StorageConfig) -> Harness {
    let (tx, rx) = mpsc::channel(16);
    let (peer_tx, peer_rx) = mpsc::channel(16);
    let mut node = build_node(dir, storage);
    node.fetched_blocks_rx = Some(rx);
    node.peer_failure_tx = Some(peer_tx);
    node.volatile_retain_override = Some(1000);
    Harness {
        node,
        creds: pool_credentials().0,
        tx,
        peer_rx,
        dir: tempfile::tempdir().expect("tempdir"),
    }
}

/// One start on the scene's directory. A node that runs is killed once its tip has
/// stood still for a second.
fn start(scene: &Scene, storage: &dugite_storage::StorageConfig, until: Until) -> Start {
    let (dir, storage) = (scene.dir.path().to_path_buf(), storage.clone());
    let refused = scene.refused.1;
    let all_refused = scene.all_refused.clone();
    let past_the_fork = scene.fork.last().unwrap().0 .0 + 5;
    let clock_at = scene.clock_at.unwrap_or(past_the_fork);
    process(move || async move {
        let mut h = open(&dir, storage).await;
        let from = h.ledger_tip_point().await;
        h.node.topology = empty_topology(&h);
        let (clock, _) = counted_clock(&h, clock_at, 1).await;
        let now = clock();
        h.node.slot_clock_now_for_test = Some(Box::new(move || now));
        h.node.wall_clock_slot_for_test = Some(clock_at);
        h.node.stop_run_after_replay_for_test = until == Until::Settled;
        let mut tip = h.node.ledger_tip_slot_tx.subscribe();
        let still = async {
            loop {
                let quiet = tokio::time::timeout(Duration::from_secs(3), tip.changed()).await;
                if quiet.is_err() && *tip.borrow() != 0 {
                    break;
                }
            }
        };
        let halted = tokio::select! {
            biased;
            ended = h.node.run() => match ended {
                Ok(()) => {
                    assert!(until == Until::Settled, "run ended without an error");
                    None
                }
                Err(e) => Some(e.to_string()),
            },
            () = still => None,
            () = tokio::time::sleep(Duration::from_secs(60)) => panic!("neither runs nor halts"),
        };
        let (stores_refused, refused_left) = {
            let db = h.node.chain_db.read().await;
            let left = all_refused.iter().filter(|hash| db.has_block(hash));
            (db.has_block(&refused), left.count())
        };
        Start {
            from,
            halted,
            ledger: h.ledger_tip_point().await,
            chain: h.chain_db_tip_point().await,
            stores_refused,
            refused_left,
        }
    })
}

/// The replay refuses a block, the best valid chain branches off below the window and
/// no snapshot is at or below the branch point. Whatever the first start does, the
/// second one is on the best valid chain, and the third is an ordinary start.
fn a_refused_chain_does_not_stop_every_start(storage: dugite_storage::StorageConfig) {
    let scene = scene(&storage, 3, false);
    let first = start(&scene, &storage, Until::Runs);
    assert_eq!(first.from, point(scene.snapshot), "control: {first:?}");
    if let Some(why) = &first.halted {
        for part in [
            scene.refused.1.to_hex().as_str(),
            "from genesis",
            "removed from",
        ] {
            assert!(why.contains(part), "{part}: {why}");
        }
        assert!(!why.contains("Restart the node"), "{why}");
    }
    let best = point(scene.fork[2].0);
    for nth in ["second", "third"] {
        let next = start(&scene, &storage, Until::Runs);
        assert_eq!(next.halted, None, "the {nth} start, after {first:?}");
        assert_eq!((&next.ledger, &next.chain), (&best, &best), "{nth}");
        assert!(!next.stores_refused, "{nth}");
    }
}

#[test]
fn a_refused_chain_does_not_stop_every_start_lsm() {
    a_refused_chain_does_not_stop_every_start(lsm_storage());
}
#[test]
fn a_refused_chain_does_not_stop_every_start_in_memory() {
    a_refused_chain_does_not_stop_every_start(in_memory());
}

/// Killed between the replay's refusal and the reselection.
#[test]
fn a_kill_after_the_cut_costs_no_further_start() {
    let storage = lsm_storage();
    let scene = scene(&storage, 3, false);
    let first = start(&scene, &storage, Until::Settled);
    assert_eq!(first.ledger, point(scene.cut), "control: {first:?}");
    let next = start(&scene, &storage, Until::Runs);
    assert_eq!(next.halted, None, "{next:?}");
    assert_eq!(next.ledger, point(scene.fork[2].0));
}

/// With an older snapshot at the branch point the next start is on the best chain
/// at the latest, and none halts.
#[test]
fn an_older_snapshot_on_the_fork_needs_no_halt() {
    let storage = lsm_storage();
    let scene = scene(&storage, 3, true);
    let first = start(&scene, &storage, Until::Runs);
    assert_eq!(first.halted, None, "{first:?}");
    let next = start(&scene, &storage, Until::Runs);
    assert_eq!(next.halted, None, "{next:?}, after {first:?}");
    assert_eq!(next.ledger, point(scene.fork[2].0));
}

/// The log of the VolatileDB cannot be rewritten: the start stops and says why, and the
/// blocks it could not remove are gone after the next one.
#[test]
fn a_removal_that_fails_stops_the_node_with_the_cause() {
    let storage = lsm_storage();
    let scene = scene(&storage, 3, false);
    let in_the_way = scene.dir.path().join("db/volatile/volatile-wal.tmp");
    std::fs::create_dir(&in_the_way).expect("mkdir");
    for nth in 1..=2 {
        let stopped = start(&scene, &storage, Until::Runs);
        let why = stopped.halted.expect("a halt");
        assert!(
            why.contains("storage failure: the VolatileDB log "),
            "{nth}: {why}"
        );
        assert!(why.contains(" cannot be rewritten: "), "{nth}: {why}");
        assert!(why.contains("os error"), "the cause: {why}");
    }
    std::fs::remove_dir(&in_the_way).expect("rmdir");
    let mut run = start(&scene, &storage, Until::Runs);
    if run.halted.is_some() {
        run = start(&scene, &storage, Until::Runs);
    }
    assert_eq!(run.halted, None);
    assert!(!run.stores_refused);
}

/// A clock that was set back refuses no stored block at the start, so blocks from its
/// future bring no halt either.
#[test]
fn stored_blocks_past_the_clock_halt_no_start() {
    let storage = lsm_storage();
    let mut scene = scene(&storage, 3, false);
    scene.clock_at = Some(1);
    for nth in 1..=3 {
        let run = start(&scene, &storage, Until::Runs);
        assert!(nth == 1 || run.halted.is_none(), "start {nth}: {run:?}");
        assert!(
            nth == 1 || run.ledger == point(scene.fork[2].0),
            "{nth}: {run:?}"
        );
    }
}

/// Three more stored chains with a refused block, one of them longer than the valid
/// fork. A start goes on to the next chain when the ledger refuses one, and halts only if
/// that one branches off below the window. So the bound is one start for every refused
/// chain and one more: each start that is not on the best valid chain has removed a
/// refused block for good.
#[test]
fn several_refused_chains_cost_a_bounded_number_of_starts() {
    let storage = lsm_storage();
    let scene = scene_with(&storage, 3, false, 3);
    let chains = scene.all_refused.len();
    assert_eq!(chains, 4, "control");
    let mut left = chains;
    let mut starts = Vec::new();
    let left_at_the_end = loop {
        let run = start(&scene, &storage, Until::Runs);
        let done = run.halted.is_none() && run.ledger == point(scene.fork[2].0);
        let left_now = run.refused_left;
        starts.push(run);
        if done {
            break left_now;
        }
        assert!(left_now < left, "a start for nothing: {starts:#?}");
        left = left_now;
    };
    // Two of the refused chains are longer than the valid one: both were met.
    assert!(left_at_the_end <= chains - 2, "control: {starts:#?}");
    assert!(starts.len() <= chains + 1, "{starts:#?}");
    let last = start(&scene, &storage, Until::Runs);
    assert_eq!(last.halted, None, "an ordinary start");
    assert_eq!(last.ledger, point(scene.fork[2].0));
}

/// The way out for a node without the removal, as the upgrade page gives it: with the
/// VolatileDB moved aside and the rest of the database left as it is, ledger snapshots
/// above the ImmutableDB tip included, the start does not halt, and the blocks a peer
/// sends are applied. The ImmutableDB is empty here, so the ledger is at genesis;
/// `an_immutable_snapshot_is_the_fallback` has the case with a snapshot on it.
#[test]
fn without_the_volatile_db_a_start_goes_on_from_the_immutable_tip() {
    for storage in [lsm_storage(), in_memory()] {
        let scene = scene(&storage, 3, false);
        let db = scene.dir.path().join("db");
        std::fs::rename(db.join("volatile"), scene.dir.path().join("aside")).expect("mv");
        let dir = scene.dir.path().to_path_buf();
        let best = scene.fork[2].0;
        let blocks: Vec<Vec<u8>> = scene
            .base
            .iter()
            .chain(scene.fork[..3].iter().map(|f| &f.1))
            .cloned()
            .collect();
        let (from, halted, ledger) = process({
            let storage = storage.clone();
            move || async move {
                let mut h = open(&dir, storage).await;
                let from = h.ledger_tip_point().await;
                let (_stop, rx) = watch::channel(false);
                if !h.node.replay_ledger_from_storage(rx.clone()).await {
                    h.node.reanchor_ledger_seq("startup replay complete").await;
                }
                h.node.settle_chain_db_with_ledger(&rx).await;
                for cbor in &blocks {
                    h.deliver(cbor).await;
                }
                h.node.save_ledger_snapshot().await;
                h.node.chain_db.write().await.persist().expect("persist");
                (from, h.node.ledger_halted(), h.ledger_tip_point().await)
            }
        });
        assert_eq!(from, Point::Origin);
        assert_eq!(halted, None);
        assert_eq!(ledger, point(best));
        let next = start(&scene, &storage, Until::Runs);
        assert_eq!((next.halted, next.ledger), (None, point(best)));
    }
}

/// Without a reselection at the start: a block arrives on the valid fork while the
/// node runs on the cut chain. The start after the halt must not halt the same way.
#[test]
fn a_block_on_the_fork_does_not_halt_every_start() {
    let storage = lsm_storage();
    let scene = scene(&storage, 1, false);
    let mut halts = Vec::new();
    for arriving in [1..3usize, 3..4] {
        let (dir, storage) = (scene.dir.path().to_path_buf(), storage.clone());
        let blocks: Vec<Vec<u8>> = scene.fork[arriving].iter().map(|f| f.1.clone()).collect();
        halts.push(process(move || async move {
            let mut h = open(&dir, storage).await;
            let from = h.ledger_tip_point().await;
            let (_stop, rx) = watch::channel(false);
            if !h.node.replay_ledger_from_storage(rx.clone()).await {
                h.node.reanchor_ledger_seq("startup replay complete").await;
            }
            h.node.settle_chain_db_with_ledger(&rx).await;
            let settled = h.ledger_tip_point().await;
            for cbor in &blocks {
                h.deliver(cbor).await;
            }
            (
                from,
                settled,
                h.node.ledger_halted(),
                h.ledger_tip_point().await,
            )
        }));
    }
    assert!(halts[1].2.is_none(), "every start halts: {halts:#?}");
}

/// The pruner runs on the stored chain, with the ImmutableDB tip at block 1 or 2 and the
/// start point at block 3. It leaves the snapshot at the branch point, block 2, and no
/// start halts.
fn pruning_leaves_what_a_switch_at_the_start_needs(storage: dugite_storage::StorageConfig) {
    for immutable_tip in [1usize, 2] {
        let scene = scene(&storage, 3, true);
        let (dir, config) = (scene.dir.path().to_path_buf(), storage.clone());
        let base = scene.base[..immutable_tip].to_vec();
        let (tip, expected) = process(move || async move {
            // Straight into the ImmutableDB, as a copy leaves it whose blocks are still
            // in the volatile log.
            let mut immutable = dugite_storage::ImmutableDB::open_for_writing(
                &dir.join("db/immutable"),
                immutable_chunk_size(DEFAULT_SECURITY_PARAM_K),
            )
            .expect("open");
            let mut expected = Point::Origin;
            for cbor in &base {
                let block = dugite_serialization::decode_block(cbor).expect("decodes");
                let (slot, hash) = (block.slot(), *block.hash());
                immutable
                    .append_block(slot.0, block.block_number().0, &hash, cbor, false)
                    .expect("append");
                expected = Point::Specific(slot, hash);
            }
            immutable.flush().expect("flush");
            drop(immutable);
            let mut h = open(&dir, config).await;
            h.node.snapshot_policy.max_snapshots = 1;
            h.node.save_ledger_snapshot().await;
            let db = h.node.chain_db.read().await;
            (db.get_immutable_tip_point(), expected)
        });
        assert_eq!(tip, Some(expected), "control");
        let first = start(&scene, &storage, Until::Runs);
        assert_eq!(first.from, point(scene.snapshot), "control: {first:?}");
        let next = start(&scene, &storage, Until::Runs);
        let halts = [&first.halted, &next.halted];
        assert_eq!(halts, [&None, &None], "ImmutableDB tip at {immutable_tip}");
        assert_eq!(next.ledger, point(scene.fork[2].0), "{next:?}");
    }
}

#[test]
fn pruning_leaves_what_a_switch_at_the_start_needs_lsm() {
    pruning_leaves_what_a_switch_at_the_start_needs(lsm_storage());
}
#[test]
fn pruning_leaves_what_a_switch_at_the_start_needs_in_memory() {
    pruning_leaves_what_a_switch_at_the_start_needs(in_memory());
}
