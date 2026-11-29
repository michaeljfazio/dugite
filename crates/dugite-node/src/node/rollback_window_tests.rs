//! Rollbacks within the volatile window, around snapshots and restarts.
//!
//! A fork switch can need the ledger at a point below its in-memory window:
//! after a restart, or when the newest snapshot sits on the orphaned fork.
//! The node must then rebuild from a snapshot on the selected chain (with
//! the LSM backend, only one the UTxO store is paired with), and must never
//! judge an honest block against a ledger at the wrong point. Where no such
//! snapshot exists it halts, loudly and with nothing judged.
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::{Transaction, TransactionInput};
use tokio::sync::{mpsc, watch};

use super::era_tag_tests::{build_node, pool_credentials, Harness};
use super::startup_replay_tests::{
    copy_crash_image, extend, lsm_storage, output_to, signed_spend, spender,
};

const PV: u64 = 10;

async fn forge_with(
    h: &mut Harness,
    slot: u64,
    block_no: u64,
    prev: Hash32,
    txs: Vec<Transaction>,
) -> Vec<u8> {
    let nonce = h.node.ledger_state.read().await.epoch_nonce_for_slot(slot);
    let cfg = crate::forge::BlockProducerConfig {
        protocol_version: dugite_primitives::block::ProtocolVersion {
            major: PV,
            minor: 0,
        },
        era: Era::Conway,
        slots_per_kes_period: 129_600,
        max_kes_evolutions: 62,
        ..crate::forge::BlockProducerConfig::default()
    };
    crate::forge::forge_block(
        &h.creds,
        &cfg,
        SlotNo(slot),
        BlockNo(block_no),
        prev,
        &nonce,
        txs,
    )
    .expect("forge")
    .1
}

async fn block_on(
    h: &mut Harness,
    from: u64,
    block_no: u64,
    prev: Hash32,
    txs: Vec<Transaction>,
) -> (u64, Vec<u8>) {
    let (slot, _) = h
        .honest_leader_block(Era::Conway, PV, from, from + 200, block_no, prev)
        .await;
    let cbor = forge_with(h, slot, block_no, prev, txs).await;
    (slot, cbor)
}

fn in_memory() -> dugite_storage::StorageConfig {
    let mut s = dugite_storage::StorageConfig::default();
    s.utxo.backend = dugite_storage::UtxoBackend::InMemory;
    s
}

fn list_snaps(dir: &std::path::Path, tag: &str) {
    let mut v: Vec<String> = std::fs::read_dir(dir.join("db"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with("ledger-snapshot") && n.ends_with(".bin"))
        .collect();
    v.sort();
    eprintln!("rollback-window {tag} ledger snapshot files: {v:?}");
}

/// A copy of the node's directory as a crash would leave it.
async fn crash_image(h: Harness) -> tempfile::TempDir {
    {
        let mut db = h.node.chain_db.write().await;
        db.persist().expect("persist");
        db.sync_volatile_wal().expect("sync");
    }
    let crash = tempfile::tempdir().expect("tempdir");
    copy_crash_image(h.dir.path(), crash.path());
    drop(h);
    crash
}

/// With no ledger snapshot on the selected chain, `Node::new` starts the
/// ledger from genesis and wipes the UTxO store, to rebuild both by replay.
/// (The replay itself is not run: these chains spend outputs the tests put
/// into the ledger directly, which no genesis replay can rebuild.)
async fn assert_starts_from_genesis(h: Harness, storage: &dugite_storage::StorageConfig) {
    let crash = crash_image(h).await;
    let node = build_node(crash.path(), storage.clone());
    let ls = node.ledger_state.read().await;
    assert_eq!(
        ls.tip.point,
        Point::Origin,
        "the ledger starts from genesis"
    );
    if let Some(store) = ls.utxo.utxo_set.store() {
        assert!(!store.holds_entries(), "the UTxO store is wiped");
    }
}

async fn restart(h: Harness, storage: &dugite_storage::StorageConfig) -> (Harness, bool) {
    let crash = crash_image(h).await;
    list_snaps(crash.path(), "at restart");
    let node = build_node(crash.path(), storage.clone());
    let (tx, rx) = mpsc::channel(16);
    let (peer_tx, peer_rx) = mpsc::channel(16);
    let mut h = Harness {
        node,
        creds: pool_credentials().0,
        tx,
        peer_rx,
        dir: crash,
    };
    h.node.fetched_blocks_rx = Some(rx);
    h.node.peer_failure_tx = Some(peer_tx);
    {
        let ls = h.node.ledger_state.read().await;
        eprintln!(
            "rollback-window after Node::new: ledger_tip={:?} paired={} has_store={}",
            ls.tip.point,
            ls.utxo.utxo_set.store_is_paired(),
            ls.utxo.utxo_set.has_store()
        );
    }
    let (_stx, srx) = watch::channel(false);
    let pushed = h.node.replay_ledger_from_storage(srx).await;
    if !pushed {
        h.node.reanchor_ledger_seq("startup replay complete").await;
    }
    (h, pushed)
}

struct Chain {
    h: Harness,
    block_no: u64,
    b1: (u64, Hash32),
    t2: Point,
    s2: u64,
    tx_b: Transaction,
}

/// [older snapshot S] -> T1 (spends A) -> T2 (spends B).
async fn build(storage: &dugite_storage::StorageConfig, older_snapshot: bool) -> Chain {
    build_with(storage, older_snapshot, false).await
}

/// As [`build`]; with `ledger_only_at_t1`, a ledger snapshot file is also
/// written at T1 WITHOUT the UTxO store snapshot that would pair with it, as
/// a stop between the two writes leaves.
async fn build_with(
    storage: &dugite_storage::StorageConfig,
    older_snapshot: bool,
    ledger_only_at_t1: bool,
) -> Chain {
    std::env::set_var("DUGITE_VOLATILE_RETAIN", "2");
    let mut h = Harness::new_with(PV, 2, storage.clone()).await;
    let mut tip = h.bootstrap(Era::Conway, PV).await;
    let mut block_no = 1;
    while h
        .node
        .chain_db
        .read()
        .await
        .get_immutable_tip_point()
        .is_none()
    {
        block_no += 1;
        assert!(block_no < 20);
        tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
        h.node.run_background_maintenance().await;
    }
    let sk = spender();
    let (a, b) = (
        TransactionInput {
            transaction_id: Hash32::from_bytes([0x4a; 32]),
            index: 0,
        },
        TransactionInput {
            transaction_id: Hash32::from_bytes([0x4b; 32]),
            index: 0,
        },
    );
    {
        let mut ls = h.node.ledger_state.write().await;
        ls.utxo
            .utxo_set
            .insert(a.clone(), output_to(&sk, 10_000_000));
        ls.utxo
            .utxo_set
            .insert(b.clone(), output_to(&sk, 10_000_000));
    }
    if older_snapshot {
        h.node.save_ledger_snapshot().await;
    }
    let tx_a = signed_spend(&sk, a.clone(), 10_000_000);
    let tx_b = signed_spend(&sk, b.clone(), 10_000_000);
    let (s1, c1) = block_on(&mut h, tip.0 + 1, block_no + 1, tip.1, vec![tx_a]).await;
    let b1 = h.deliver(&c1).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(s1), *b1.hash())
    );
    if ledger_only_at_t1 {
        let ls = h.node.ledger_state.read().await;
        let path = h
            .dir
            .path()
            .join("db")
            .join(format!("ledger-snapshot-epoch{}-slot{s1}.bin", ls.epoch.0));
        ls.save_snapshot(&path).expect("ledger-only snapshot");
    }
    let (s2, c2) = block_on(&mut h, s1 + 1, block_no + 2, *b1.hash(), vec![tx_b.clone()]).await;
    let b2 = h.deliver(&c2).await;
    let t2 = Point::Specific(SlotNo(s2), *b2.hash());
    assert_eq!(h.ledger_tip_point().await, t2);
    Chain {
        h,
        block_no,
        b1: (s1, *b1.hash()),
        t2,
        s2,
        tx_b,
    }
}

async fn report(
    h: &mut Harness,
    tag: &str,
    hashes: &[(&str, Hash32)],
    want: &Point,
) -> (bool, bool, bool) {
    let ledger = h.ledger_tip_point().await;
    let chain = h.chain_db_tip_point().await;
    let mut any_invalid = false;
    let mut s = String::new();
    for (n, hh) in hashes {
        let inv = h.is_marked_invalid(hh).await;
        any_invalid |= inv;
        s.push_str(&format!(" invalid({n})={inv}"));
    }
    let mut reports = 0;
    while h.peer_rx.try_recv().is_ok() {
        reports += 1;
    }
    let paired = h
        .node
        .ledger_state
        .read()
        .await
        .utxo
        .utxo_set
        .store_is_paired();
    eprintln!("rollback-window {tag}: ledger={ledger:?} chain={chain:?} want={want:?}{s} peer_reports={reports} paired={paired}");
    (any_invalid || reports > 0, ledger == *want, chain == *want)
}

/// C1: the newest ledger snapshot is at a tip that a live fork switch then
/// orphans; the node is killed before the next snapshot.
async fn c1(storage: dugite_storage::StorageConfig) {
    c1_with(storage, false).await;
}

async fn c1_with(storage: dugite_storage::StorageConfig, ledger_only_at_t1: bool) {
    let Chain {
        mut h,
        block_no,
        b1,
        t2: _,
        s2,
        tx_b,
    } = build_with(&storage, true, ledger_only_at_t1).await;
    h.node.save_ledger_snapshot().await; // snapshot at T2
    let (s2p, c2p) = block_on(&mut h, s2 + 1, block_no + 2, b1.1, vec![tx_b]).await;
    let b2p = h.deliver(&c2p).await;
    let (s3p, c3p) = block_on(&mut h, s2p + 1, block_no + 3, *b2p.hash(), vec![]).await;
    let b3p = h.deliver(&c3p).await;
    let want = Point::Specific(SlotNo(s3p), *b3p.hash());
    let hs = [("T2'", *b2p.hash()), ("T3'", *b3p.hash())];
    let (bad, l, c) = report(&mut h, "C1 live after fork switch", &hs, &want).await;
    assert!(!bad && l && c, "live fork switch must work (control)");
    let (mut h, _) = restart(h, &storage).await;
    let (bad, l, c) = report(&mut h, "C1 after restart", &hs, &want).await;
    assert!(
        !bad,
        "an honest block was cached invalid / a peer reported at startup"
    );
    assert!(c, "selected chain kept");
    assert!(l, "ledger reaches the chain tip");
}

#[tokio::test(flavor = "multi_thread")]
async fn c1_dead_fork_only_snapshot_starts_from_genesis_in_memory() {
    c1_single_snapshot(in_memory()).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn c1_dead_fork_snapshot_in_memory_with_older() {
    c1(in_memory()).await;
}
/// C1 where the newest canonical ledger file (at T1) has no UTxO store
/// snapshot saved with it: the dead-fork recovery must pass over it for the
/// older snapshot that pairs, not restore a ledger without its UTxO set.
#[tokio::test(flavor = "multi_thread")]
async fn c1_dead_fork_skips_a_ledger_file_without_its_utxo_set_lsm() {
    c1_with(lsm_storage(), true).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn c1_dead_fork_only_snapshot_starts_from_genesis_lsm() {
    c1_single_snapshot(lsm_storage()).await;
}

/// C1 with exactly ONE ledger snapshot ever taken, at the tip the fork
/// switch orphans: no snapshot on the selected chain exists to rebuild the
/// ledger from (in operation every save rotates the previous one to
/// `ledger-prev`, which the pruner keeps). The restart must not use the
/// dead-fork snapshot, nor any ledger file without its UTxO set: it starts
/// from genesis.
async fn c1_single_snapshot(storage: dugite_storage::StorageConfig) {
    let Chain {
        mut h,
        block_no,
        b1,
        t2: _,
        s2,
        tx_b,
    } = build(&storage, false).await;
    h.node.save_ledger_snapshot().await; // the only snapshot, at T2
    let (s2p, c2p) = block_on(&mut h, s2 + 1, block_no + 2, b1.1, vec![tx_b]).await;
    let b2p = h.deliver(&c2p).await;
    let (s3p, c3p) = block_on(&mut h, s2p + 1, block_no + 3, *b2p.hash(), vec![]).await;
    let b3p = h.deliver(&c3p).await;
    let want = Point::Specific(SlotNo(s3p), *b3p.hash());
    let hs = [("T2'", *b2p.hash()), ("T3'", *b3p.hash())];
    let (bad, l, c) = report(&mut h, "C1 single live after fork switch", &hs, &want).await;
    assert!(!bad && l && c, "the live fork switch is served in memory");
    assert_starts_from_genesis(h, &storage).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn c1_dead_fork_snapshot_lsm_with_older() {
    c1(lsm_storage()).await;
}

/// C2: a clean stop at T2 (snapshot at the tip), restart, then a fork off T1.
async fn c2(storage: dugite_storage::StorageConfig, second_restart: bool) {
    let Chain {
        mut h,
        block_no,
        b1,
        t2,
        s2,
        tx_b,
    } = build(&storage, true).await;
    h.node.save_ledger_snapshot().await; // clean stop at T2
    let (mut h, _) = restart(h, &storage).await;
    assert_eq!(h.ledger_tip_point().await, t2);
    let (s2p, c2p) = block_on(&mut h, s2 + 1, block_no + 2, b1.1, vec![tx_b]).await;
    let b2p = h.deliver(&c2p).await;
    let (s3p, c3p) = block_on(&mut h, s2p + 1, block_no + 3, *b2p.hash(), vec![]).await;
    let b3p = h.deliver(&c3p).await;
    let want3 = Point::Specific(SlotNo(s3p), *b3p.hash());
    let hs = [("T2'", *b2p.hash()), ("T3'", *b3p.hash())];
    let (bad3, l3, c3) = report(&mut h, "C2 after T3'", &hs, &want3).await;
    // Keep going on the fork: T4', T5'.
    let (s4p, c4p) = block_on(&mut h, s3p + 1, block_no + 4, *b3p.hash(), vec![]).await;
    let b4p = h.deliver(&c4p).await;
    let (s5p, c5p) = block_on(&mut h, s4p + 1, block_no + 5, *b4p.hash(), vec![]).await;
    let b5p = h.deliver(&c5p).await;
    let want5 = Point::Specific(SlotNo(s5p), *b5p.hash());
    let hs = [
        ("T2'", *b2p.hash()),
        ("T3'", *b3p.hash()),
        ("T4'", *b4p.hash()),
        ("T5'", *b5p.hash()),
    ];
    let (bad5, l5, c5) = report(&mut h, "C2 after T5'", &hs, &want5).await;
    if second_restart {
        let (mut h, _) = restart(h, &storage).await;
        let (badr, lr, cr) = report(&mut h, "C2 after second restart", &hs, &want5).await;
        assert!(!badr && lr && cr, "second restart");
    }
    assert!(
        !bad3 && !bad5,
        "an honest fork block was cached invalid / peer reported"
    );
    assert!(c3 && c5, "the longer honest fork is the selected chain");
    assert!(l3 && l5, "and the ledger follows it");
}

#[tokio::test(flavor = "multi_thread")]
async fn c2_clean_restart_fork_lsm_with_older() {
    c2(lsm_storage(), false).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn c2_clean_restart_only_snapshot_halts_lsm() {
    c2_single_snapshot_halts(lsm_storage(), false).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn c2_clean_restart_only_snapshot_halts_lsm_then_starts_from_genesis() {
    c2_single_snapshot_halts(lsm_storage(), true).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn c2_clean_restart_only_snapshot_halts_in_memory() {
    c2_single_snapshot_halts(in_memory(), false).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn c2_clean_restart_only_snapshot_halts_in_memory_then_starts_from_genesis() {
    c2_single_snapshot_halts(in_memory(), true).await;
}

/// C2 with the restart snapshot the only one ever taken: the fork off T1 is
/// below the restarted ledger and no snapshot at or below T1 exists. The
/// rollback must halt the ledger with nothing judged, later blocks must be
/// dropped rather than applied, and the restart starts from genesis.
async fn c2_single_snapshot_halts(storage: dugite_storage::StorageConfig, second_restart: bool) {
    let Chain {
        mut h,
        block_no,
        b1,
        t2,
        s2,
        tx_b,
    } = build(&storage, false).await;
    h.node.save_ledger_snapshot().await; // clean stop at T2, the only snapshot
    let (mut h, _) = restart(h, &storage).await;
    assert_eq!(h.ledger_tip_point().await, t2);
    assert!(
        h.node.ledger_halted().is_none(),
        "a clean restart does not halt"
    );
    let (s2p, c2p) = block_on(&mut h, s2 + 1, block_no + 2, b1.1, vec![tx_b]).await;
    let b2p = h.deliver(&c2p).await;
    let (s3p, c3p) = block_on(&mut h, s2p + 1, block_no + 3, *b2p.hash(), vec![]).await;
    let b3p = h.deliver(&c3p).await;
    assert!(h.node.ledger_halted().is_some(), "the rollback must halt");
    let (s4p, c4p) = block_on(&mut h, s3p + 1, block_no + 4, *b3p.hash(), vec![]).await;
    let b4p = h.deliver(&c4p).await;
    let want = Point::Specific(SlotNo(s4p), *b4p.hash());
    let hs = [
        ("T2'", *b2p.hash()),
        ("T3'", *b3p.hash()),
        ("T4'", *b4p.hash()),
    ];
    let (bad, _, _) = report(&mut h, "C2 single after the halt", &hs, &want).await;
    assert!(!bad, "nothing may be cached invalid or reported");
    assert_eq!(
        h.ledger_tip_point().await,
        t2,
        "the halted ledger is not moved"
    );
    assert!(
        !h.node.chain_db.read().await.has_block(b4p.hash()),
        "a block fetched after the halt is not stored"
    );
    if second_restart {
        assert_starts_from_genesis(h, &storage).await;
    }
}
#[tokio::test(flavor = "multi_thread")]
async fn c2_clean_restart_fork_in_memory_with_older() {
    c2(in_memory(), false).await;
}

/// C3: several ledger snapshots in ONE epoch; which does the rollback finder
/// return for a target at or after the newest, and does the paired adopt find
/// the pair?
#[tokio::test(flavor = "multi_thread")]
async fn c3_same_epoch_snapshot_order() {
    let storage = lsm_storage();
    std::env::set_var("DUGITE_VOLATILE_RETAIN", "2");
    let mut h = Harness::new_with(PV, 2, storage.clone()).await;
    let mut tip = h.bootstrap(Era::Conway, PV).await;
    let mut block_no = 1;
    while h
        .node
        .chain_db
        .read()
        .await
        .get_immutable_tip_point()
        .is_none()
    {
        block_no += 1;
        tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
        h.node.run_background_maintenance().await;
    }
    let mut slots = vec![];
    for _ in 0..3 {
        block_no += 1;
        tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
        h.node.save_ledger_snapshot().await;
        slots.push(tip.0);
    }
    block_no += 1;
    tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
    list_snaps(h.dir.path(), "C3");
    let raw: Vec<String> = std::fs::read_dir(h.dir.path().join("db"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with("ledger-snapshot-epoch"))
        .collect();
    eprintln!("rollback-window C3 read_dir order: {raw:?}");
    {
        let ls = h.node.ledger_state.read().await;
        let st = ls.utxo.utxo_set.store().unwrap();
        eprintln!(
            "rollback-window C3 store labels: ledger={:?} prev={:?} snapshot slots={slots:?}",
            st.snapshot_label("ledger"),
            st.snapshot_label("ledger-prev")
        );
    }
    let best = {
        let db = h.node.chain_db.read().await;
        h.node.find_best_snapshot_for_rollback(tip.0, Some(&*db))
    };
    eprintln!("rollback-window C3 find_best(target={}) = {best:?}", tip.0);
    let r = h.node.adopt_paired_snapshot(tip.0).await;
    let s = match r {
        super::sync::PairedSnapshot::Adopted { slot, .. } => format!("Adopted slot={slot}"),
        super::sync::PairedSnapshot::NoPair => "NoPair".into(),
        super::sync::PairedSnapshot::Failed(e) => format!("Failed {e}"),
    };
    eprintln!(
        "rollback-window C3 adopt_paired_snapshot(target={}) = {s}",
        tip.0
    );
    assert!(s.starts_with("Adopted"), "{s}");
}

fn snap_slot_of(p: &std::path::Path) -> u64 {
    dugite_ledger::LedgerState::load_snapshot(p)
        .unwrap()
        .tip
        .point
        .slot()
        .map(|s| s.0)
        .unwrap_or(0)
}

/// C3b: keep saving at consecutive tips (the retained files are all in one
/// epoch) and ask the rollback finder for the newest snapshot <= tip.
#[tokio::test(flavor = "multi_thread")]
async fn c3b_finder_returns_newest_in_epoch() {
    let storage = lsm_storage();
    std::env::set_var("DUGITE_VOLATILE_RETAIN", "2");
    let mut h = Harness::new_with(PV, 2, storage.clone()).await;
    let mut tip = h.bootstrap(Era::Conway, PV).await;
    let mut block_no = 1;
    let mut wrong = 0;
    let mut rounds = 0;
    let mut first_wrong: Option<(u64, u64)> = None;
    for _ in 0..40 {
        block_no += 1;
        tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
        h.node.run_background_maintenance().await;
        if h.node
            .chain_db
            .read()
            .await
            .get_immutable_tip_point()
            .is_none()
        {
            continue;
        }
        h.node.save_ledger_snapshot().await;
        rounds += 1;
        let best = {
            let db = h.node.chain_db.read().await;
            h.node.find_best_snapshot_for_rollback(tip.0, Some(&*db))
        };
        let got = best.as_deref().map(snap_slot_of).unwrap_or(0);
        if got != tip.0 {
            wrong += 1;
            if first_wrong.is_none() {
                first_wrong = Some((tip.0, got));
                list_snaps(h.dir.path(), "C3b first wrong");
                let ls = h.node.ledger_state.read().await;
                let st = ls.utxo.utxo_set.store().unwrap();
                eprintln!(
                    "rollback-window C3b tip_slot={} finder returned slot {got} ({best:?}); store labels ledger={:?} prev={:?}",
                    tip.0,
                    st.snapshot_label("ledger"),
                    st.snapshot_label("ledger-prev")
                );
                drop(ls);
                let r = h.node.adopt_paired_snapshot(tip.0).await;
                let s = match r {
                    super::sync::PairedSnapshot::Adopted { slot, .. } => {
                        format!("Adopted slot={slot}")
                    }
                    super::sync::PairedSnapshot::NoPair => "NoPair".into(),
                    super::sync::PairedSnapshot::Failed(e) => format!("Failed {e}"),
                };
                eprintln!(
                    "rollback-window C3b adopt_paired_snapshot(target={}) = {s}",
                    tip.0
                );
                break;
            }
        }
    }
    eprintln!(
        "rollback-window C3b rounds={rounds} finder_not_newest={wrong} first={first_wrong:?}"
    );
    assert_eq!(
        wrong, 0,
        "the finder must return the newest snapshot at or before the target"
    );
}

/// C3c: the finder's epoch heuristic with a mainnet-shaped epoch number
/// (epoch * epoch_length far above the slot, as after 208 short Byron epochs).
#[tokio::test(flavor = "multi_thread")]
async fn c3c_finder_with_a_mainnet_shaped_epoch_number() {
    let storage = lsm_storage();
    std::env::set_var("DUGITE_VOLATILE_RETAIN", "2");
    let mut h = Harness::new_with(PV, 2, storage.clone()).await;
    let mut tip = h.bootstrap(Era::Conway, PV).await;
    let mut block_no = 1;
    while h
        .node
        .chain_db
        .read()
        .await
        .get_immutable_tip_point()
        .is_none()
    {
        block_no += 1;
        tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
        h.node.run_background_maintenance().await;
    }
    h.node.save_ledger_snapshot().await; // S
    let s_slot = tip.0;
    block_no += 1;
    tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
    block_no += 1;
    tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
    h.node.save_ledger_snapshot().await; // T (latest)
    let epoch_length = h
        .node
        .shelley_genesis
        .as_ref()
        .map(|g| g.epoch_length)
        .unwrap_or(0);
    // Mainnet: epoch 590 starts at slot 169_516_800; 590 * 432_000 = 254_880_000.
    // Same shape here: name the files with an epoch whose epoch*epoch_length
    // exceeds slot + epoch_length.
    let db = h.dir.path().join("db");
    for e in std::fs::read_dir(&db).unwrap().flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        if let Some(rest) = n.strip_prefix("ledger-snapshot-epoch0-") {
            std::fs::rename(e.path(), db.join(format!("ledger-snapshot-epoch3-{rest}"))).unwrap();
        }
    }
    list_snaps(h.dir.path(), "C3c");
    let target = tip.0 - 1; // one block below the newest snapshot
    let best = {
        let db = h.node.chain_db.read().await;
        h.node.find_best_snapshot_for_rollback(target, Some(&*db))
    };
    eprintln!("rollback-window C3c epoch_length={epoch_length} older_snapshot_slot={s_slot} latest_slot={} target={target} finder={best:?}", tip.0);
    assert!(
        best.is_some(),
        "the older canonical snapshot at slot {s_slot} is on disk"
    );
}

/// C7: the PR's own "fork switch below the startup tip after a crash"
/// scenario, but with `n_saves` periodic snapshots (one per block, all in the
/// same epoch) before the crash instead of exactly one.
async fn c7(storage: dugite_storage::StorageConfig, n_saves: usize) -> (bool, bool, bool) {
    std::env::set_var("DUGITE_VOLATILE_RETAIN", "2");
    let mut h = Harness::new_with(PV, 2, storage.clone()).await;
    let mut tip = h.bootstrap(Era::Conway, PV).await;
    let mut block_no = 1;
    while h
        .node
        .chain_db
        .read()
        .await
        .get_immutable_tip_point()
        .is_none()
    {
        block_no += 1;
        tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
        h.node.run_background_maintenance().await;
    }
    let sk = spender();
    let (a, b) = (
        TransactionInput {
            transaction_id: Hash32::from_bytes([0x4a; 32]),
            index: 0,
        },
        TransactionInput {
            transaction_id: Hash32::from_bytes([0x4b; 32]),
            index: 0,
        },
    );
    {
        let mut ls = h.node.ledger_state.write().await;
        ls.utxo
            .utxo_set
            .insert(a.clone(), output_to(&sk, 10_000_000));
        ls.utxo
            .utxo_set
            .insert(b.clone(), output_to(&sk, 10_000_000));
    }
    for i in 0..n_saves {
        if i > 0 {
            block_no += 1;
            tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
        }
        h.node.save_ledger_snapshot().await;
    }
    let tx_a = signed_spend(&sk, a.clone(), 10_000_000);
    let tx_b = signed_spend(&sk, b.clone(), 10_000_000);
    let (s1, c1) = block_on(&mut h, tip.0 + 1, block_no + 1, tip.1, vec![tx_a]).await;
    let b1 = h.deliver(&c1).await;
    let (s2, c2) = block_on(&mut h, s1 + 1, block_no + 2, *b1.hash(), vec![tx_b.clone()]).await;
    let b2 = h.deliver(&c2).await;
    let t2 = Point::Specific(SlotNo(s2), *b2.hash());
    assert_eq!(h.ledger_tip_point().await, t2);
    {
        let ls = h.node.ledger_state.read().await;
        if let Some(st) = ls.utxo.utxo_set.store() {
            eprintln!(
                "rollback-window C7 n={n_saves} before crash: store ledger={:?} prev={:?}",
                st.snapshot_label("ledger")
                    .map(|l| l[..14.min(l.len())].to_string()),
                st.snapshot_label("ledger-prev")
                    .map(|l| l[..14.min(l.len())].to_string())
            );
        }
    }
    let (mut h, _) = restart(h, &storage).await;
    assert_eq!(
        h.ledger_tip_point().await,
        t2,
        "startup replay reaches the pre-crash tip"
    );
    list_snaps(h.dir.path(), "C7 after startup replay");
    let (s2p, c2p) = block_on(&mut h, s2 + 1, block_no + 2, *b1.hash(), vec![tx_b]).await;
    let b2p = h.deliver(&c2p).await;
    let (s3p, c3p) = block_on(&mut h, s2p + 1, block_no + 3, *b2p.hash(), vec![]).await;
    let b3p = h.deliver(&c3p).await;
    let want = Point::Specific(SlotNo(s3p), *b3p.hash());
    let hs = [("T2'", *b2p.hash()), ("T3'", *b3p.hash())];
    report(&mut h, &format!("C7 n_saves={n_saves}"), &hs, &want).await
}

#[tokio::test(flavor = "multi_thread")]
async fn c7_fork_below_startup_tip_lsm_many_saves() {
    let mut failed = vec![];
    for n in 1..=6 {
        let (bad, l, c) = c7(lsm_storage(), n).await;
        eprintln!("rollback-window C7 LSM n_saves={n}: blacklisted_or_reported={bad} ledger_follows={l} chain_ok={c}");
        if bad || !l || !c {
            failed.push(n);
        }
    }
    assert!(
        failed.is_empty(),
        "LSM: fork switch below the startup tip failed for n_saves={failed:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn c7_fork_below_startup_tip_in_memory_many_saves() {
    let mut failed = vec![];
    for n in 1..=6 {
        let (bad, l, c) = c7(in_memory(), n).await;
        eprintln!("rollback-window C7 MEM n_saves={n}: blacklisted_or_reported={bad} ledger_follows={l} chain_ok={c}");
        if bad || !l || !c {
            failed.push(n);
        }
    }
    assert!(
        failed.is_empty(),
        "in-memory: failed for n_saves={failed:?}"
    );
}

/// C8: the natural sequence end to end. Four periodic snapshots, crash,
/// restart, the startup-tip block T2 (which spent B) is orphaned by T2'/T3'
/// (which do not spend B), restart again, then an honest T4' spends B.
async fn c8(storage: dugite_storage::StorageConfig, n_saves: usize) -> (bool, bool, bool) {
    std::env::set_var("DUGITE_VOLATILE_RETAIN", "2");
    let mut h = Harness::new_with(PV, 2, storage.clone()).await;
    let mut tip = h.bootstrap(Era::Conway, PV).await;
    let mut block_no = 1;
    while h
        .node
        .chain_db
        .read()
        .await
        .get_immutable_tip_point()
        .is_none()
    {
        block_no += 1;
        tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
        h.node.run_background_maintenance().await;
    }
    let sk = spender();
    let (a, b) = (
        TransactionInput {
            transaction_id: Hash32::from_bytes([0x4a; 32]),
            index: 0,
        },
        TransactionInput {
            transaction_id: Hash32::from_bytes([0x4b; 32]),
            index: 0,
        },
    );
    {
        let mut ls = h.node.ledger_state.write().await;
        ls.utxo
            .utxo_set
            .insert(a.clone(), output_to(&sk, 10_000_000));
        ls.utxo
            .utxo_set
            .insert(b.clone(), output_to(&sk, 10_000_000));
    }
    for i in 0..n_saves {
        if i > 0 {
            block_no += 1;
            tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
        }
        h.node.save_ledger_snapshot().await;
    }
    let tx_a = signed_spend(&sk, a.clone(), 10_000_000);
    let tx_b = signed_spend(&sk, b.clone(), 10_000_000);
    let tx_b_again =
        super::startup_replay_tests::signed_spend_with_fee(&sk, b.clone(), 10_000_000, 500_000);
    let (s1, c1) = block_on(&mut h, tip.0 + 1, block_no + 1, tip.1, vec![tx_a]).await;
    let b1 = h.deliver(&c1).await;
    let (s2, c2) = block_on(&mut h, s1 + 1, block_no + 2, *b1.hash(), vec![tx_b]).await;
    let b2 = h.deliver(&c2).await;
    let t2 = Point::Specific(SlotNo(s2), *b2.hash());
    assert_eq!(h.ledger_tip_point().await, t2);
    // crash, restart
    let (mut h, _) = restart(h, &storage).await;
    assert_eq!(
        h.ledger_tip_point().await,
        t2,
        "startup replay reaches the pre-crash tip"
    );
    // T2 is orphaned: T2', T3' off T1, neither spends B.
    let (s2p, c2p) = block_on(&mut h, s2 + 1, block_no + 2, *b1.hash(), vec![]).await;
    let b2p = h.deliver(&c2p).await;
    let (s3p, c3p) = block_on(&mut h, s2p + 1, block_no + 3, *b2p.hash(), vec![]).await;
    let b3p = h.deliver(&c3p).await;
    let want3 = Point::Specific(SlotNo(s3p), *b3p.hash());
    let hs = [("T2'", *b2p.hash()), ("T3'", *b3p.hash())];
    let (_, l3, _) = report(
        &mut h,
        &format!("C8 n={n_saves} after the fork switch"),
        &hs,
        &want3,
    )
    .await;
    eprintln!("rollback-window C8 n={n_saves} ledger followed the fork switch: {l3}");
    // operator restarts the node
    let (mut h, _) = restart(h, &storage).await;
    let (_, lr, _) = report(
        &mut h,
        &format!("C8 n={n_saves} after the second restart"),
        &hs,
        &want3,
    )
    .await;
    eprintln!(
        "rollback-window C8 n={n_saves} ledger at the chain tip after the second restart: {lr}"
    );
    // An honest block spends B, which is unspent on the selected chain.
    let (s4p, c4p) = block_on(&mut h, s3p + 1, block_no + 4, *b3p.hash(), vec![tx_b_again]).await;
    let b4p = h.deliver(&c4p).await;
    let want4 = Point::Specific(SlotNo(s4p), *b4p.hash());
    let hs = [
        ("T2'", *b2p.hash()),
        ("T3'", *b3p.hash()),
        ("T4'", *b4p.hash()),
    ];
    report(
        &mut h,
        &format!("C8 n={n_saves} after honest T4' spends B"),
        &hs,
        &want4,
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn c8_natural_sequence_lsm_one_save() {
    let (bad, l, c) = c8(lsm_storage(), 1).await;
    assert!(
        !bad && l && c,
        "blacklisted_or_reported={bad} ledger_follows={l} chain_ok={c}"
    );
}
#[tokio::test(flavor = "multi_thread")]
async fn c8_natural_sequence_lsm_four_saves() {
    let (bad, l, c) = c8(lsm_storage(), 4).await;
    assert!(
        !bad && l && c,
        "blacklisted_or_reported={bad} ledger_follows={l} chain_ok={c}"
    );
}
#[tokio::test(flavor = "multi_thread")]
async fn c8_natural_sequence_in_memory_four_saves() {
    let (bad, l, c) = c8(in_memory(), 4).await;
    assert!(
        !bad && l && c,
        "blacklisted_or_reported={bad} ledger_follows={l} chain_ok={c}"
    );
}
