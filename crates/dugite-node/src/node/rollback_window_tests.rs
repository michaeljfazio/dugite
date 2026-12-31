//! Rollbacks within the volatile window, around snapshots and restarts.
//!
//! A restart starts from a snapshot k blocks deep on the selected chain (or
//! on the ImmutableDB, or from genesis), so the window the startup replay
//! rebuilds covers every rollback within k, including after a restart and
//! when the newest snapshot sits on the orphaned fork. A rollback below the
//! window rebuilds from a snapshot on the selected chain (with the LSM
//! backend, only one with its UTxO store snapshot), and an honest block is
//! never judged against a ledger at the wrong point. Where no such snapshot
//! exists the node halts, loudly and with nothing judged.
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{Transaction, TransactionInput};
use tokio::sync::{mpsc, watch};

use super::era_tag_tests::{build_node, pool_credentials, wire_block_no, Harness};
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
        wire_block_no(block_no),
        prev,
        &nonce,
        txs,
    )
    .expect("forge")
    .1
}

pub(super) async fn block_on(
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
pub(super) async fn crash_image(h: Harness) -> tempfile::TempDir {
    super::utxo_pairing_tests::flush_store(&h.node).await;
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

pub(super) async fn restart(
    h: Harness,
    storage: &dugite_storage::StorageConfig,
) -> (Harness, bool) {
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
    crate::node::era_tag_tests::retain_volatile_blocks(2);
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
///
/// The snapshot at T2 is not k deep, so it is not the start point: the
/// restart starts from the older one. The startup replay validates the
/// volatile suffix and rebuilds the rollback window, so the fork off T1 is
/// served in memory and nothing halts.
async fn c2(storage: dugite_storage::StorageConfig, second_restart: bool) {
    let Chain {
        h,
        block_no,
        b1,
        t2,
        s2,
        tx_b,
    } = build(&storage, true).await;
    h.node.save_ledger_snapshot().await; // clean stop at T2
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
    assert!(
        h.node.ledger_halted().is_none(),
        "the fork switch does not halt"
    );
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
async fn c2_clean_restart_fork_in_memory_with_older() {
    c2(in_memory(), false).await;
}
/// C2 with the restart snapshot the only one ever taken. It is at the tip,
/// so it is not a start point: the restart starts from genesis and wipes
/// the store. (The replay is not run: this chain spends outputs the test put
/// into the UTxO set by hand, which no block created. The window a replay
/// rebuilds is exercised from a k-deep start in `start_point_tests`.)
async fn c2_single_snapshot(storage: dugite_storage::StorageConfig) {
    let Chain { h, .. } = build(&storage, false).await;
    h.node.save_ledger_snapshot().await; // clean stop at T2, the only snapshot
    assert_starts_from_genesis(h, &storage).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn c2_clean_restart_only_snapshot_starts_from_genesis_lsm() {
    c2_single_snapshot(lsm_storage()).await;
}
#[tokio::test(flavor = "multi_thread")]
async fn c2_clean_restart_only_snapshot_starts_from_genesis_in_memory() {
    c2_single_snapshot(in_memory()).await;
}

/// C3: several ledger snapshots in ONE epoch; which does the rollback finder
/// return for a target at or after the newest, and does the paired adopt find
/// the pair?
#[tokio::test(flavor = "multi_thread")]
async fn c3_same_epoch_snapshot_order() {
    let storage = lsm_storage();
    crate::node::era_tag_tests::retain_volatile_blocks(2);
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
            "rollback-window C3 store snapshots: {:?} snapshot slots={slots:?}",
            st.list_snapshots()
        );
    }
    let best = newest_candidate_at_or_before(&h, tip.0).await;
    eprintln!(
        "rollback-window C3 newest candidate(target={}) = {best:?}",
        tip.0
    );
    assert_eq!(
        best.as_deref().map(snap_slot_of),
        slots.last().copied(),
        "the newest snapshot at or before the target"
    );
    let s = adopted(h.node.adopt_paired_snapshot(tip.0).await);
    eprintln!(
        "rollback-window C3 adopt_paired_snapshot(target={}) = {s}",
        tip.0
    );
    assert_eq!(s, format!("Adopted slot={}", slots[2]));
    // A target between two snapshots: the newer one is past it, so the
    // older one is adopted.
    let s = adopted(h.node.adopt_paired_snapshot(slots[1]).await);
    assert_eq!(s, format!("Adopted slot={}", slots[1]));
}

/// A snapshot written before every pool recorded its deposit comes back
/// through the rollback slow path (`adopt_paired_snapshot`), which installs it
/// into the live ledger without going through startup. The missing deposits
/// must be repaired there too (a genesis pool: the genesis `poolDeposit`; any
/// other pool: 0), or the next retirement of such a pool fails closed in the
/// middle of a fork switch.
#[tokio::test(flavor = "multi_thread")]
async fn adopt_paired_snapshot_repairs_missing_pool_deposits() {
    use dugite_ledger::state::PoolRegistration;
    use dugite_primitives::hash::Hash28;
    use dugite_primitives::time::EpochNo;
    use dugite_primitives::value::Lovelace;
    use std::sync::Arc;

    let storage = lsm_storage();
    crate::node::era_tag_tests::retain_volatile_blocks(2);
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

    // The genesis registers one pool; the ledger holds that pool and an
    // imported one, neither with a deposit entry, and a current
    // `poolDeposit` that matches neither true value.
    let genesis_pool = Hash28::from_bytes([0x71; 28]);
    let imported_pool = Hash28::from_bytes([0x72; 28]);
    let genesis_deposit = {
        let genesis = h.node.shelley_genesis.as_mut().expect("a Shelley genesis");
        genesis.staking = Some(
            serde_json::from_value(serde_json::json!({
                "pools": { genesis_pool.to_hex(): {
                    "cost": 340000000, "margin": 0.0, "metadata": null, "owners": [],
                    "pledge": 0,
                    "poolId": genesis_pool.to_hex(), "vrf": "62d546a35e1be66a2b06e29558ef33f4222f1c466adbb59b52d800964d4e60ec",
                    "relays": [],
                    "rewardAccount": {
                        "credential": { "keyHash": "00000000000000000000000000000000000000000000000000000099" },
                        "network": "Testnet"
                    }
                } },
                "stake": {}
            }))
            .unwrap(),
        );
        genesis.protocol_params.pool_deposit
    };
    assert_ne!(genesis_deposit, 0);
    let reg = |pool_id, byte: u8| PoolRegistration {
        pool_id,
        vrf_keyhash: Hash32::from_bytes([byte; 32]),
        pledge: Lovelace(0),
        cost: Lovelace(340_000_000),
        margin_numerator: 0,
        margin_denominator: 1,
        reward_account: vec![byte; 29],
        owners: vec![],
        relays: vec![],
        metadata_url: None,
        metadata_hash: None,
        bls_key: None,
    };
    {
        let mut ls = h.node.ledger_state.write().await;
        ls.epochs.protocol_params.pool_deposit = Lovelace(genesis_deposit + 400_000_000);
        let pool_params = Arc::make_mut(&mut ls.certs.pool_params);
        pool_params.insert(genesis_pool, reg(genesis_pool, 0xe0));
        pool_params.insert(imported_pool, reg(imported_pool, 0xe1));
        ls.certs.pool_deposits.remove(&genesis_pool);
        ls.certs.pool_deposits.remove(&imported_pool);
    }
    h.node.save_ledger_snapshot().await;
    block_no += 1;
    tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;

    let s = adopted(h.node.adopt_paired_snapshot(tip.0).await);
    assert!(
        s.starts_with("Adopted"),
        "the legacy snapshot is adopted: {s}"
    );

    let mut ls = h.node.ledger_state.write().await;
    assert!(ls.certs.pools_without_deposit().is_empty());
    assert_eq!(
        ls.certs.pool_deposits.get(&genesis_pool),
        Some(&genesis_deposit)
    );
    assert_eq!(ls.certs.pool_deposits.get(&imported_pool), Some(&0));
    // Retire both across a real boundary: each refunds its true deposit.
    let boundary = EpochNo(ls.epoch.0 + 1);
    for (pool, byte) in [(genesis_pool, 0xe0u8), (imported_pool, 0xe1)] {
        ls.certs.pending_retirements.insert(pool, boundary);
        let key = dugite_ledger::LedgerState::reward_account_to_hash(&[byte; 29]);
        ls.certs.reward_accounts.insert(key, Lovelace(0));
    }
    ls.process_epoch_transition(boundary);
    let balance = |byte: u8| {
        *ls.certs
            .reward_accounts
            .get(&dugite_ledger::LedgerState::reward_account_to_hash(
                &[byte; 29],
            ))
            .unwrap()
    };
    assert_eq!(balance(0xe0), Lovelace(genesis_deposit));
    assert_eq!(balance(0xe1), Lovelace(0));
}

/// The newest snapshot on the selected chain at or before `target`, as the
/// rollback slow path tries them (with its UTxO store snapshot on LSM).
async fn newest_candidate_at_or_before(h: &Harness, target: u64) -> Option<std::path::PathBuf> {
    let has_store = h.node.ledger_state.read().await.utxo.utxo_set.has_store();
    let db = h.node.chain_db.read().await;
    let db_path = h.dir.path().join("db");
    let pairing =
        super::start_point::StorePairing::for_backend(has_store, &db_path.join("utxo-store"));
    super::start_point::candidates(
        &db_path,
        &db,
        h.node.consensus.security_param,
        &pairing,
        &mut |p| {
            dugite_ledger::LedgerState::load_snapshot(p)
                .ok()
                .and_then(|s| {
                    Some(super::start_point::Loaded {
                        hash: *s.tip.point.hash()?,
                        carries_utxos: !s.utxo.utxo_set.is_empty(),
                    })
                })
        },
    )
    .into_iter()
    .find(|c| c.slot <= target)
    .map(|c| c.path)
}

fn adopted(r: super::sync::PairedSnapshot) -> String {
    match r {
        super::sync::PairedSnapshot::Adopted { path } => {
            format!("Adopted slot={}", snap_slot_of(&path))
        }
        super::sync::PairedSnapshot::NoPair => "NoPair".into(),
        super::sync::PairedSnapshot::Failed(e) => format!("Failed {e}"),
    }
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
    crate::node::era_tag_tests::retain_volatile_blocks(2);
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
        let best = newest_candidate_at_or_before(&h, tip.0).await;
        let got = best.as_deref().map(snap_slot_of).unwrap_or(0);
        if got != tip.0 {
            wrong += 1;
            if first_wrong.is_none() {
                first_wrong = Some((tip.0, got));
                list_snaps(h.dir.path(), "C3b first wrong");
                let s = adopted(h.node.adopt_paired_snapshot(tip.0).await);
                eprintln!(
                    "rollback-window C3b tip_slot={} candidate slot {got} ({best:?}); adopt = {s}",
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
    crate::node::era_tag_tests::retain_volatile_blocks(2);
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
    let best = newest_candidate_at_or_before(&h, target).await;
    eprintln!("rollback-window C3c epoch_length={epoch_length} older_snapshot_slot={s_slot} latest_slot={} target={target} finder={best:?}", tip.0);
    assert_eq!(
        best.as_deref().map(snap_slot_of),
        Some(s_slot),
        "the older canonical snapshot at slot {s_slot} is on disk"
    );
}

/// C7: the PR's own "fork switch below the startup tip after a crash"
/// scenario, but with `n_saves` periodic snapshots (one per block, all in the
/// same epoch) before the crash instead of exactly one.
async fn c7(storage: dugite_storage::StorageConfig, n_saves: usize) -> (bool, bool, bool) {
    crate::node::era_tag_tests::retain_volatile_blocks(2);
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
    crate::node::era_tag_tests::retain_volatile_blocks(2);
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

struct ChainK {
    h: Harness,
    /// (slot, hash, block_no) of P (the snapshot point) then T1..Tn.
    pts: Vec<(u64, Hash32, u64)>,
    tx_b: Transaction,
}

/// [paired snapshot P] -> T1 (spends A) -> T2 .. Tn (empty), security param `k`.
async fn build_k(storage: &dugite_storage::StorageConfig, k: u64, n: usize) -> ChainK {
    crate::node::era_tag_tests::retain_volatile_blocks(2);
    let mut h = Harness::new_with(PV, k, storage.clone()).await;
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
        assert!(block_no < 40);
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
    h.node.save_ledger_snapshot().await; // P
    let mut pts = vec![(tip.0, tip.1, block_no)];
    let tx_a = signed_spend(&sk, a.clone(), 10_000_000);
    let tx_b = signed_spend(&sk, b.clone(), 10_000_000);
    for i in 0..n {
        let (ps, ph, pb) = *pts.last().unwrap();
        let txs = if i == 0 { vec![tx_a.clone()] } else { vec![] };
        let (s, c) = block_on(&mut h, ps + 1, pb + 1, ph, txs).await;
        let blk = h.deliver(&c).await;
        assert_eq!(
            h.ledger_tip_point().await,
            Point::Specific(SlotNo(s), *blk.hash())
        );
        pts.push((s, *blk.hash(), pb + 1));
    }
    ChainK { h, pts, tx_b }
}

/// Deliver a fork of `len` blocks off `from`; the last one spends B.
/// Returns (halted, bad, ledger_at_fork_tip, chain_at_fork_tip).
async fn fork_off(
    h: &mut Harness,
    from: (u64, Hash32, u64),
    first_slot: u64,
    len: usize,
    tx_b: Transaction,
    tag: &str,
) -> (bool, bool, bool, bool) {
    let mut prev = from;
    let mut slot = first_slot;
    let mut hs: Vec<(String, Hash32)> = vec![];
    for i in 0..len {
        let txs = if i + 1 == len {
            vec![tx_b.clone()]
        } else {
            vec![]
        };
        let (s, c) = block_on(h, slot, prev.2 + 1, prev.1, txs).await;
        let blk = h.deliver(&c).await;
        prev = (s, *blk.hash(), prev.2 + 1);
        slot = s + 1;
        hs.push((format!("F{}", i + 1), *blk.hash()));
    }
    let want = Point::Specific(SlotNo(prev.0), prev.1);
    let hs2: Vec<(&str, Hash32)> = hs.iter().map(|(n, x)| (n.as_str(), *x)).collect();
    let (bad, l, c) = report(h, tag, &hs2, &want).await;
    let halted = h.node.ledger_halted();
    eprintln!("rollback-window {tag}: halted={halted:?}");
    (halted.is_some(), bad, l, c)
}

/// D1: clean stop at T2 with an older pair P; restart; ONE block T3 arrives
/// and (as the snapshot scheduler does on the first block after every
/// boot: `last_snapshot_epoch == None`) a snapshot is taken; then a
/// 2-deep honest reorg off T1 (orphans T2 and T3). k = 2.
async fn d1(
    storage: dugite_storage::StorageConfig,
    boot_snapshot: bool,
) -> (bool, bool, bool, bool) {
    let ChainK { h, pts, tx_b } = build_k(&storage, 2, 2).await;
    h.node.save_ledger_snapshot().await; // clean stop at T2
    let (mut h, _) = restart(h, &storage).await;
    let t2 = pts[2];
    let (s3, c3) = block_on(&mut h, t2.0 + 1, t2.2 + 1, t2.1, vec![]).await;
    let b3 = h.deliver(&c3).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(s3), *b3.hash())
    );
    if boot_snapshot {
        h.node.save_ledger_snapshot().await;
    }
    list_snaps(h.dir.path(), "D1 before fork");
    {
        let ls = h.node.ledger_state.read().await;
        if let Some(st) = ls.utxo.utxo_set.store() {
            eprintln!("rollback-window D1 pair tips: {:?}", st.pair_tips());
        }
    }
    let r = fork_off(&mut h, pts[1], s3 + 1, 3, tx_b, "D1 after 2-deep reorg").await;
    if r.0 {
        // What the next start does.
        let crash = crash_image(h).await;
        let node = build_node(crash.path(), storage.clone());
        let ls = node.ledger_state.read().await;
        eprintln!(
            "rollback-window D1 restart after halt: ledger_tip={:?}",
            ls.tip.point
        );
    }
    r
}

#[tokio::test(flavor = "multi_thread")]
async fn d1_two_deep_reorg_after_a_clean_restart_and_boot_snapshot_lsm() {
    let (halted, bad, l, c) = d1(lsm_storage(), true).await;
    assert!(!bad, "honest block judged");
    assert!(!halted, "an honest reorg within k halted the ledger");
    assert!(l && c);
}
#[tokio::test(flavor = "multi_thread")]
async fn d1_two_deep_reorg_after_a_clean_restart_lsm() {
    let (halted, bad, l, c) = d1(lsm_storage(), false).await;
    assert!(!bad && !halted && l && c);
}
#[tokio::test(flavor = "multi_thread")]
async fn d1_two_deep_reorg_after_a_clean_restart_and_boot_snapshot_in_memory() {
    let (halted, bad, l, c) = d1(in_memory(), true).await;
    assert!(!bad, "honest block judged");
    assert!(!halted, "an honest reorg within k halted the ledger");
    assert!(l && c);
}

/// D2 : crash with `n` (>= k) volatile blocks above the snapshot P, so P
/// is the start point; restart (the replay validates T1..Tn), one more block
/// and the boot snapshot; then a reorg off T(n-2), 3 blocks deep, within k.
/// Only the window the replay rebuilt can serve it. (P holds UTxOs no block
/// created, so a genesis start cannot stand in for it.)
async fn d2(storage: dugite_storage::StorageConfig, k: u64, n: usize) -> (bool, bool, bool, bool) {
    let ChainK { h, pts, tx_b } = build_k(&storage, k, n).await;
    let (mut h, pushed) = restart(h, &storage).await; // crash image: no save
    eprintln!("rollback-window D2 pushed={pushed}");
    let tn = pts[n];
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(tn.0), tn.1)
    );
    let (s, c) = block_on(&mut h, tn.0 + 1, tn.2 + 1, tn.1, vec![]).await;
    let b = h.deliver(&c).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(s), *b.hash())
    );
    h.node.save_ledger_snapshot().await; // boot snapshot on first block
    {
        let ls = h.node.ledger_state.read().await;
        if let Some(st) = ls.utxo.utxo_set.store() {
            eprintln!("rollback-window D2 pair tips: {:?}", st.pair_tips());
        }
    }
    // fork point: T(n-2); orphans T(n-1), Tn, Tn+1 (3 deep); needs 4 blocks.
    let (from, len) = if k >= 3 {
        (pts[n - 2], 4)
    } else {
        (pts[n - 1], 3)
    };
    fork_off(&mut h, from, s + 1, len, tx_b, "D2 after reorg").await
}

#[tokio::test(flavor = "multi_thread")]
async fn d2_reorg_within_k_after_the_startup_pair_rotates_out_k5_lsm() {
    let (halted, bad, l, c) = d2(lsm_storage(), 5, 5).await;
    assert!(
        !bad && !halted && l && c,
        "halted={halted} bad={bad} l={l} c={c}"
    );
}
#[tokio::test(flavor = "multi_thread")]
async fn d2_reorg_within_k_after_the_startup_pair_rotates_out_k2_lsm() {
    let (halted, bad, l, c) = d2(lsm_storage(), 2, 2).await;
    assert!(
        !bad && !halted && l && c,
        "halted={halted} bad={bad} l={l} c={c}"
    );
}

/// A start where the UTxO store was removed under LSM ledger snapshots (half
/// of a by-hand reset, or an interrupted Mithril cleanup): the ledger snapshot
/// keeps its UTxOs in a store that no longer exists. The node must never
/// replay over an empty store at the snapshot's tip (it would judge the first
/// honest spend of an older output invalid). It sets those snapshots aside and
/// starts from genesis, which rebuilds the UTxO set, rather than halting until
/// an operator deletes files by hand (#1376; this test used to pin the halt).
#[tokio::test(flavor = "multi_thread")]
async fn e1_a_removed_store_under_lsm_snapshots_starts_from_genesis() {
    let ChainK { h, .. } = build_k(&lsm_storage(), 2, 2).await;
    let crash = crash_image(h).await;
    std::fs::remove_dir_all(crash.path().join("db").join("utxo-store")).unwrap();
    let node = super::era_tag_tests::try_build_node(crash.path(), lsm_storage())
        .expect("Node::new starts without the store");
    let ls = node.ledger_state.read().await;
    assert_eq!(
        ls.tip.point,
        Point::Origin,
        "not at the LSM snapshot's tip over an empty store"
    );
    assert!(
        ls.utxo.utxo_set.store().is_some_and(|s| !s.holds_entries()),
        "the store is new and empty, for the genesis replay to fill"
    );
    let db = crash.path().join("db");
    assert!(
        super::start_point::ledger_snapshot_files(&db).is_empty(),
        "the LSM-form snapshots are set aside"
    );
    assert!(
        !db.join(super::start_point::LATEST_SNAPSHOT).exists(),
        "ledger-snapshot.bin is set aside too, or the next start adopts it again"
    );
    drop(ls);
    drop(node);
    // A second start over what the first left: the store is still empty, and
    // there is nothing LSM-form to adopt.
    let again = tempfile::tempdir().unwrap();
    copy_tree(crash.path(), again.path());
    let node = super::era_tag_tests::try_build_node(again.path(), lsm_storage())
        .expect("a second start also comes up");
    assert_eq!(
        node.ledger_state.read().await.tip.point,
        Point::Origin,
        "the second start is at genesis too"
    );
}

fn copy_tree(src: &std::path::Path, dst: &std::path::Path) {
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let to = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            std::fs::create_dir_all(&to).unwrap();
            copy_tree(&entry.path(), &to);
        } else if entry.file_name() != "lock" {
            std::fs::copy(entry.path(), &to).unwrap();
        }
    }
}

/// The legitimate empty-store start: an in-memory database reopened with the
/// LSM backend. The snapshot's UTxOs are migrated into the empty store, and
/// the replay must not cache any stored block invalid.
#[tokio::test(flavor = "multi_thread")]
async fn e1_an_in_memory_database_reopened_with_lsm_migrates_and_replays() {
    let ChainK { h, pts, .. } = build_k(&in_memory(), 2, 2).await;
    let crash = crash_image(h).await;
    let node = build_node(crash.path(), lsm_storage());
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
    let (_stx, srx) = watch::channel(false);
    h.node.replay_ledger_from_storage(srx).await;
    for p in &pts[1..] {
        assert!(
            !h.is_marked_invalid(&p.1).await,
            "a stored block was cached invalid"
        );
    }
    let want = Point::Specific(SlotNo(pts[2].0), pts[2].1);
    assert_eq!(h.ledger_tip_point().await, want);
}

/// A restarted node whose chain goes on from the block of its ledger snapshot. The start has
/// put the blocks after it into the in-memory window, which holds k = 2 of them.
struct OverASnapshot {
    h: Harness,
    /// The snapshot's block, and its number.
    saved: (u64, Hash32),
    saved_no: u64,
    /// Our blocks after it, newest first. The first one confirms `parent`.
    ours: Vec<Hash32>,
    tip: (u64, Hash32),
    parent: Transaction,
    /// The pooled child of `parent`.
    child: Hash32,
}

impl OverASnapshot {
    async fn new(blocks: u64) -> Self {
        use super::announce_order_tests::{fund, input};
        crate::node::era_tag_tests::retain_volatile_blocks(2);
        let storage = lsm_storage();
        let mut h = Harness::new_with(PV, 2, storage.clone()).await;
        let mut tip = h.bootstrap(Era::Conway, PV).await;
        fund(&h, &[0x51, 0x52]).await;
        let mut saved_no = 1;
        while h
            .node
            .chain_db
            .read()
            .await
            .get_immutable_tip_point()
            .is_none()
        {
            saved_no += 1;
            tip = extend(&mut h, tip.0 + 1, saved_no, tip.1).await;
            h.node.run_background_maintenance().await;
        }
        h.node.save_ledger_snapshot().await;
        let saved = tip;

        let parent = signed_spend(&spender(), input(0x51), 10_000_000);
        let change = TransactionInput {
            transaction_id: parent.hash,
            index: 0,
        };
        let child = signed_spend(&spender(), change, 9_600_000);
        let mut ours = Vec::new();
        for n in 1..=blocks {
            let txs = if n == 1 { vec![parent.clone()] } else { vec![] };
            let (_, cbor) = block_on(&mut h, tip.0 + 1, saved_no + n, tip.1, txs).await;
            let block = h.deliver(&cbor).await;
            tip = (block.slot().0, *block.hash());
            ours.insert(0, tip.1);
        }
        let (h, _) = restart(h, &storage).await;
        assert_eq!(h.ledger_tip_point().await, at(tip), "control");
        let child_hash = child.hash;
        h.node
            .mempool
            .add_tx(child_hash, child, 600)
            .expect("pooled");
        Self {
            h,
            saved,
            saved_no,
            ours,
            tip,
            parent,
            child: child_hash,
        }
    }

    async fn is_in_the_window(&self, point: (u64, Hash32)) -> bool {
        let seq = self.h.node.ledger_seq.read().await;
        seq.find_rollback_n(&at(point)).is_some()
    }

    /// Store a fork from the snapshot's block with these bodies, and switch to it.
    /// Returns its blocks.
    /// `selected` is whether the store follows.
    async fn switch_to(
        &mut self,
        bodies: Vec<Vec<Transaction>>,
        selected: bool,
    ) -> Vec<(u64, Hash32)> {
        let fork = self
            .store_fork(bodies.into_iter().map(|txs| (0, txs)).collect())
            .await;
        self.switch(&fork, selected).await;
        fork
    }

    /// The fork of [`Self::switch_to`], each block with the first slot it may have.
    async fn store_fork(&mut self, bodies: Vec<(u64, Vec<Transaction>)>) -> Vec<(u64, Hash32)> {
        let (mut from, mut prev) = (self.tip.0 + 1, self.saved.1);
        let mut fork = Vec::new();
        for (number, (first, txs)) in (self.saved_no + 1..).zip(bodies) {
            let (slot, cbor) = block_on(&mut self.h, from.max(first), number, prev, txs).await;
            let block = self.h.decode(&cbor).unwrap();
            let hash = *block.hash();
            let mut db = self.h.node.chain_db.write().await;
            db.add_block(hash, block.slot(), block.block_number(), prev, cbor)
                .expect("store the block");
            fork.push((slot, hash));
            (from, prev) = (slot + 1, hash);
        }
        fork
    }

    async fn switch(&mut self, fork: &[(u64, Hash32)], selected: bool) {
        let tip = fork.last().expect("it has blocks").1;
        let apply = fork.iter().map(|(_, hash)| *hash).collect();
        // As chain selection does before the ledger follows. The store refuses a fork from
        // below the ImmutableDB's tip.
        let mut db = self.h.node.chain_db.write().await;
        assert_eq!(db.switch_to_fork(&tip, true).is_some(), selected);
        drop(db);
        let (slot, hash) = self.saved;
        self.h
            .node
            .apply_fork_switch_plan(None, hash, SlotNo(slot), self.ours.clone(), apply)
            .await;
    }
}

fn at((slot, hash): (u64, Hash32)) -> Point {
    Point::Specific(SlotNo(slot), hash)
}

/// A fork switch whose intersection is below the in-memory window goes back over a ledger
/// snapshot. Both forks confirm a tx; its pooled child is invalid at the intersection and
/// valid on either chain, so it stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_switch_over_a_snapshot_keeps_the_child_of_a_tx_on_both_forks() {
    let mut node = OverASnapshot::new(4).await;
    assert!(!node.is_in_the_window(node.saved).await, "control");
    node.h.node.chain_sel_handle = None;
    let parent = node.parent.clone();
    let fork = node.switch_to(vec![vec![parent]], false).await;

    assert_eq!(node.h.ledger_tip_point().await, at(fork[0]));
    assert_eq!(node.h.node.mempool.tx_hashes_ordered(), vec![node.child]);
    // No selection makes this switch: the store refuses it, and the fork is the shorter chain.
    let visible = &node.h.node.visible_chain;
    visible.assert_one_fault("is not better than the visible one");
}

/// The fork's 4th block is refused. The switch starts inside the window, which reaches back
/// to the intersection exactly. It holds k = 2 blocks, so after three of the fork the
/// intersection has left it, and the rollback for the refused block goes over the snapshot.
/// The valid blocks before it are selected next, and confirm the parent.
#[tokio::test(flavor = "multi_thread")]
async fn a_switch_that_fails_after_k_blocks_keeps_the_child_of_a_tx_on_both_forks() {
    use super::announce_order_tests::input;
    // The state in which the 4th block is refused: the same switch without that block.
    let mut before = OverASnapshot::new(2).await;
    let parent = before.parent.clone();
    let fork = before
        .switch_to(vec![vec![parent], vec![], vec![]], true)
        .await;
    assert_eq!(before.h.ledger_tip_point().await, at(fork[2]), "control");
    assert!(!before.is_in_the_window(before.saved).await, "control");

    let mut node = OverASnapshot::new(2).await;
    assert!(node.is_in_the_window(node.saved).await, "control");
    // Spends an output that does not exist.
    let bad = signed_spend(&spender(), input(0x99), 10_000_000);
    let parent = node.parent.clone();
    let fork = node
        .switch_to(vec![vec![parent], vec![], vec![], vec![bad]], true)
        .await;

    assert!(node.h.is_marked_invalid(&fork[3].1).await, "control");
    assert_eq!(node.h.ledger_tip_point().await, at(fork[2]), "control");
    assert_eq!(node.h.node.mempool.tx_hashes_ordered(), vec![node.child]);
}

/// The fork goes on into the next epoch. The pool is judged once, at the new tip: the child of a
/// tx on both forks stays, and a tx that could only be in a block of the old epoch leaves. The
/// metrics are in the new epoch.
#[tokio::test(flavor = "multi_thread")]
async fn a_switch_into_the_next_epoch_judges_the_pool_there() {
    use super::announce_order_tests::input;
    use super::era_tag_tests::EPOCH_LENGTH;
    use super::forge_era_tests::signed_spend_with_ttl;
    let mut node = OverASnapshot::new(2).await;
    node.h.node.chain_sel_handle = None;
    let epoch = node.h.ledger_epoch().await;
    let boundary = (epoch + 1) * EPOCH_LENGTH;
    // Its input is there at the intersection and after it.
    let expiring = signed_spend_with_ttl(
        &spender(),
        input(0x52),
        10_000_000,
        Some(SlotNo(boundary - 1)),
    );
    let pool = node.h.node.mempool.clone();
    let expiring_hash = expiring.hash;
    pool.add_tx(expiring_hash, expiring, 600).expect("pooled");

    let parent = node.parent.clone();
    let fork = node
        .store_fork(vec![(0, vec![parent]), (0, vec![]), (boundary, vec![])])
        .await;
    assert!(fork[1].0 < boundary && fork[2].0 >= boundary, "control");
    node.switch(&fork, true).await;

    assert_eq!(node.h.ledger_tip_point().await, at(fork[2]));
    assert_eq!(node.h.ledger_epoch().await, epoch + 1);
    let shown = &node.h.node.metrics.epoch_number;
    let shown = shown.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(shown, epoch + 1);
    let state = node.h.node.local_states.current().await.expect("a state");
    assert_eq!((state.epoch.0, &state.tip.point), (epoch + 1, &at(fork[2])));
    assert_eq!(pool.tx_hashes_ordered(), vec![node.child]);
}

/// The fork goes on into the next era. A pooled tx of the old era is read again in the new one
/// and stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_switch_into_the_next_era_takes_the_pool_along() {
    use super::announce_order_tests::{fund, input};
    use super::era_tag_tests::EPOCH_LENGTH;
    let mut h = Harness::new_with(8, 40, in_memory()).await;
    let a = h.bootstrap(Era::Babbage, 8).await;
    h.schedule_hard_fork(9).await;
    fund(&h, &[0x51]).await;
    h.node
        .reanchor_ledger_seq("the test has funded an address")
        .await;
    let x = h.forge_at(Era::Babbage, 8, a.0 + 1, 2, a.1).await;
    let x = h.deliver(&x).await;
    assert_eq!(
        h.ledger_tip_point().await,
        at((x.slot().0, *x.hash())),
        "control"
    );

    // Signed over the body as Babbage encodes it.
    let babbage = Era::Babbage.to_era_index() as u16;
    let as_babbage = |mut tx: Transaction| {
        tx.era = Era::Babbage;
        let bytes = dugite_serialization::encode_transaction(&tx);
        let tx = dugite_serialization::decode_transaction(babbage, &bytes).expect("decodes");
        (tx, bytes)
    };
    let (mut tx, _) = as_babbage(signed_spend(&spender(), input(0x51), 10_000_000));
    tx.witness_set.vkey_witnesses[0].signature = spender().sign(tx.hash.as_bytes());
    let (tx, bytes) = as_babbage(tx);
    let hash = tx.hash;
    let pool = h.node.mempool.clone();
    pool.add_tx(hash, tx, bytes.len()).expect("pooled");

    let mut fork = Vec::new();
    let mut prev = a.1;
    for (number, slot, era, major) in [
        (2, x.slot().0 + 1, Era::Babbage, 8),
        (3, EPOCH_LENGTH + 5, Era::Conway, 9),
    ] {
        let cbor = h.forge_at(era, major, slot, number, prev).await;
        let block = h.decode(&cbor).unwrap();
        let hash = *block.hash();
        let mut db = h.node.chain_db.write().await;
        db.add_block(hash, block.slot(), block.block_number(), prev, cbor)
            .expect("store the block");
        fork.push(hash);
        prev = hash;
    }
    h.node.chain_sel_handle = None;
    let mut db = h.node.chain_db.write().await;
    db.switch_to_fork(&prev, true).expect("the store follows");
    drop(db);
    h.node
        .apply_fork_switch_plan(None, a.1, SlotNo(a.0), vec![*x.hash()], fork)
        .await;

    assert_eq!(h.ledger_tip_point().await, at((EPOCH_LENGTH + 5, prev)));
    assert_eq!(h.ledger_era().await, Era::Conway);
    let pooled = pool.get_tx(&hash).expect("it stays");
    assert_eq!(pooled.era, Era::Conway, "read again in the new era");
}

/// The node halts after the first of three blocks of a fork was replayed. Nothing follows that
/// ledger: the pool stays as it was. The next start is on the fork's last block.
///
/// The test takes the ledger each time the switch has given it back, so it sees it after each
/// block.
#[tokio::test(flavor = "multi_thread")]
async fn a_halt_during_the_replay_leaves_the_pool_and_costs_no_later_start() {
    let mut node = OverASnapshot::new(2).await;
    // It does not confirm the parent: a pool that followed it would lose the child.
    let fork = node
        .store_fork(vec![(0, vec![]), (0, vec![]), (0, vec![])])
        .await;
    let ledger = node.h.node.ledger_state.clone();
    let halt = node.h.node.ledger_halt.clone();
    let metrics = node.h.node.metrics.clone();
    let gauges = || {
        use std::sync::atomic::Ordering::SeqCst;
        (
            metrics.slot_number.load(SeqCst),
            metrics.block_number.load(SeqCst),
        )
    };
    let before = gauges();
    {
        let mut held = ledger.write().await;
        let mut switch = std::pin::pin!(node.switch(&fork, true));
        while held.tip.point != at(fork[0]) {
            // Until it waits for the ledger, or for a while: then nothing is missed either.
            let wait = std::time::Duration::from_millis(20);
            let waits = tokio::time::timeout(wait, &mut switch).await;
            assert!(waits.is_err(), "a switch needs the ledger");
            let mut next = std::pin::pin!(ledger.write());
            assert!(futures::poll!(&mut next).is_pending(), "next in line");
            drop(held);
            held = tokio::select! {
                biased;
                held = &mut next => held,
                () = &mut switch => panic!("the first block is replayed"),
            };
        }
        super::halt_for_ledger(&halt, "the test stops the node.", "");
        drop(held);
        switch.await;
    }
    assert!(node.h.node.ledger_halted().is_some());
    assert_eq!(node.h.node.mempool.tx_hashes_ordered(), vec![node.child]);
    assert_eq!(gauges(), before, "the switch has not settled");

    let (h, _) = restart(node.h, &lsm_storage()).await;
    assert_eq!(h.node.ledger_halted(), None);
    assert_eq!(h.ledger_tip_point().await, at(fork[2]));
    assert_eq!(h.chain_db_tip_point().await, at(fork[2]));
}

/// F1: a slow-path fork switch must cost a submitter at most `MAX_STALE_BASIS_RETRIES`
/// attempts. A rollback BELOW the in-memory window (here: after a restart, whose window is
/// empty) takes the snapshot slow path, whose atomic revalidation advances the mempool's
/// generation once; the wrapper then forgets the basis WITHOUT a second advance, and the next
/// applied block's re-run advances it once more. Two advances in all, so a submitter overtaken
/// by each of them is still admitted on its third attempt. Through the real wrapper
/// (`handle_ledger_rollback`) on a real node, with a pooled tx so the pass runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_path_switch_advances_the_generation_twice_and_an_honest_tx_is_admitted() {
    crate::node::era_tag_tests::retain_volatile_blocks(2);
    let storage = lsm_storage();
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
    h.node.save_ledger_snapshot().await;
    let saved = Point::Specific(SlotNo(tip.0), tip.1);
    for _ in 0..4 {
        block_no += 1;
        tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
    }
    let (h, _) = restart(h, &storage).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(tip.0), tip.1)
    );

    // A pooled tx, so the rollback's revalidation pass runs (it may evict it; it advances
    // the generation either way).
    let pooled = dugite_serialization::decode_transaction(
        Era::Babbage.to_era_index() as u16,
        &super::era_history_startup_tests::alonzo_family_tx(false),
    )
    .expect("decodes");
    let pooled_hash = pooled.hash;
    let stamp = h.node.mempool.phase2_generation();
    h.node
        .mempool
        .add_tx_at_generation(pooled_hash, pooled, 200, stamp)
        .expect("pooled");

    let before = h.node.mempool.phase2_generation();
    assert!(h.node.handle_ledger_rollback(&saved).await);
    assert_eq!(h.ledger_tip_point().await, saved);
    // The SLOW path and its revalidation pass ran (an in-window rollback revalidates nothing):
    // the pooled tx spends an input the rolled-back ledger does not have, so only the pass
    // can have dropped it.
    assert!(
        !h.node.mempool.contains(&pooled_hash),
        "the revalidation pass ran and evicted the tx that is invalid on the rolled-back ledger"
    );
    assert!(
        h.node.mempool_phase2_basis.lock().unwrap().is_none(),
        "the basis is forgotten"
    );
    let after_rollback = h.node.mempool.phase2_generation();

    // The next applied block re-runs Phase-2 once: one more advance.
    let params = h
        .node
        .ledger_state
        .read()
        .await
        .epochs
        .protocol_params
        .clone();
    let rerun = {
        let mut recorded = h.node.mempool_phase2_basis.lock().unwrap();
        super::observe_phase2_basis(&mut recorded, &h.node.mempool, &params)
    };
    assert!(rerun, "the next block re-runs Phase-2");
    let events = h.node.mempool.phase2_generation() - before;

    // A submitter overtaken by each of them is still admitted: `events` stale attempts, then
    // one that stands.
    // (The pooled tx leaves first: both spend the one input the fixture has.)
    h.node.mempool.remove_tx(&pooled_hash);
    let honest = dugite_serialization::decode_transaction(
        Era::Babbage.to_era_index() as u16,
        &super::era_history_startup_tests::alonzo_family_tx(true),
    )
    .expect("decodes");
    let hash = honest.hash;
    // The validator advances the generation while it validates, as a block applied meanwhile
    // does, for the first `events` attempts.
    struct Overtaken {
        mempool: std::sync::Arc<dugite_mempool::Mempool>,
        left: std::sync::atomic::AtomicU64,
    }
    impl dugite_network::TxValidator for Overtaken {
        // A single submitter: an explicit empty turn.
        fn admission_state(&self) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionState> {
            Box::pin(std::future::ready(dugite_network::AdmissionState::default()))
        }
        fn admission_turn(
            &self,
            _remote: bool,
        ) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionTurn> {
            Box::pin(std::future::ready(dugite_network::AdmissionTurn::default()))
        }
        fn room_version(&self) -> u64 {
            self.mempool.room_version()
        }
        fn room_size(&self) -> (usize, usize) {
            self.mempool.room_size()
        }
        fn room_changed(&self, seen: u64) -> dugite_network::BoxFuture<'_, ()> {
            Box::pin(async move { self.mempool.room_changed(seen).await })
        }
        fn validate_tx(
            &self,
            _era_id: u16,
            _tx_bytes: &[u8],
        ) -> Result<(), dugite_network::TxValidationError> {
            use std::sync::atomic::Ordering::SeqCst;
            if self.left.load(SeqCst) > 0 {
                self.left.fetch_sub(1, SeqCst);
                self.mempool.advance_phase2_generation();
            }
            Ok(())
        }
        fn admission_stamp(&self) -> Option<u64> {
            Some(self.mempool.phase2_generation())
        }
    }
    let validator = Overtaken {
        mempool: h.node.mempool.clone(),
        left: std::sync::atomic::AtomicU64::new(events),
    };
    let admitted = dugite_network::admit_when_room(
        "f1",
        &validator,
        false,
        Era::Babbage.to_era_index() as u16,
        b"",
        |_charge, stamp| {
            h.node
                .mempool
                .add_tx_at_generation(
                    hash,
                    honest.clone(),
                    200,
                    stamp.expect("the validator reads a stamp"),
                )
                .map_err(|e| super::serve::admit_error_of(&e))
        },
    )
    .await
    .expect("not rejected");
    assert!(
        admitted.is_ok(),
        "an honest tx survives a slow-path switch: {admitted:?}"
    );
    assert_eq!(
        after_rollback - before,
        1,
        "the rollback advances once (its pass), not once more for the forgotten basis"
    );
    assert_eq!(events, 2, "a slow-path switch is two advances in all");
}

/// A rollback inside the in-memory window runs no revalidation pass and so opens no sync
/// window, but it forgets the Phase-2 basis and advances the mempool's generation. That
/// advance waits for the submitter that is judging a tx, as a sync does: Haskell's `doAddTx`
/// judges a tx and adds it under the mempool's one state lock, and no change of the ledger
/// makes it judge the tx again or refuse it (ouroboros-consensus 5.5.0.0 `Mempool/Update.hs`
/// L207-317). Before, the generation moved under the submitter, whose insert was then stale;
/// three such rollbacks in a row had a valid tx refused with "ledger changed during
/// validation, resubmit".
#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_inside_the_window_waits_for_the_submitter_that_is_judging() {
    let mut h = Harness::new_with(PV, 2, in_memory()).await;
    let mut tip = h.bootstrap(Era::Conway, PV).await;
    let mut points = Vec::new();
    for block_no in 2..=4 {
        tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
        points.push(tip);
    }
    let target = at(points[1]);
    assert!(
        h.node
            .ledger_seq
            .read()
            .await
            .find_rollback_n(&target)
            .is_some(),
        "control: the target is inside the window, so the rollback takes the fast path"
    );
    assert_eq!(h.ledger_tip_point().await, at(points[2]), "control");

    // The rollback of a fork switch: it runs no pass over the pool (the switch syncs once at
    // its end), so the wait that is seen below is that of the basis's advance alone. Outside a
    // switch the pass's own window waits for the submitter before that.
    h.node
        .switching_fork
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let before = h.node.mempool.phase2_generation();
    // A submitter that has read its stamp and is judging its tx.
    let judging = h.node.mempool.lock_state().await;
    let stamp = h.node.mempool.phase2_generation();
    {
        let mut rollback = std::pin::pin!(h.node.handle_ledger_rollback(&target));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(500), &mut rollback)
                .await
                .is_err(),
            "the rollback does not finish while a submitter is judging"
        );
        assert_eq!(
            h.node.mempool.phase2_generation(),
            stamp,
            "the generation has not moved under the submitter: its insert is not stale"
        );
        // The submitter inserts, and is done.
        drop(judging);
        assert!(rollback.await, "the rollback then completes");
    }
    assert_eq!(h.ledger_tip_point().await, target);
    assert_eq!(
        h.node.mempool.phase2_generation(),
        before + 1,
        "the rollback advances the generation once, after the submitter"
    );
    assert!(
        h.node.mempool_phase2_basis.lock().unwrap().is_none(),
        "the basis is forgotten"
    );
}
