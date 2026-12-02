//! The UTxO store must be at the ledger tip whenever blocks are validated
//! against it, and a store snapshot is labelled with a ledger tip only when
//! it holds the UTxO set there. These tests drive real nodes through crashes,
//! restarts, interrupted replays and fork switches below the startup tip.
use dugite_crypto::keys::PaymentSigningKey;
use dugite_primitives::address::{Address, EnterpriseAddress};
use dugite_primitives::block::Point;
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_256, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::{
    OutputDatum, Transaction, TransactionInput, TransactionOutput, VKeyWitness,
};
use dugite_primitives::value::{Lovelace, Value};
use tokio::sync::{mpsc, watch};

use super::era_tag_tests::{build_node, pool_credentials, Harness};
use super::startup_replay_tests::{
    copy_crash_image, lsm_storage, output_to, signed_spend, spender,
};

const PV: u64 = 10;

fn lsm() -> dugite_storage::StorageConfig {
    let mut storage = dugite_storage::StorageConfig::default();
    storage.utxo.backend = dugite_storage::UtxoBackend::Lsm;
    storage.utxo.memtable_size_mb = 16;
    storage.utxo.block_cache_size_mb = 16;
    storage
}

pub(super) fn key() -> PaymentSigningKey {
    PaymentSigningKey::from_bytes(&[0x44; 32]).expect("key")
}

pub(super) fn out(sk: &PaymentSigningKey, coin: u64) -> TransactionOutput {
    TransactionOutput {
        address: Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Testnet,
            payment: Credential::VerificationKey(sk.verification_key().hash()),
        }),
        value: Value {
            coin: Lovelace(coin),
            multi_asset: Default::default(),
        },
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

fn spend(sk: &PaymentSigningKey, input: TransactionInput, coin: u64) -> Transaction {
    let fee = 400_000;
    let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
    tx.era = Era::Conway;
    tx.body.inputs = vec![input];
    tx.body.outputs = vec![out(sk, coin - fee)];
    tx.body.fee = Lovelace(fee);
    let raw = dugite_serialization::encode_transaction_body(&tx.body);
    tx.hash = blake2b_256(&raw);
    tx.raw_body_cbor = Some(raw);
    tx.witness_set.vkey_witnesses.push(VKeyWitness {
        vkey: sk.verification_key().to_bytes().to_vec(),
        signature: sk.sign(tx.hash.as_bytes()),
    });
    tx
}

async fn extend(h: &mut Harness, from_slot: u64, block_no: u64, prev: Hash32) -> (u64, Hash32) {
    let (slot, cbor) = h
        .honest_leader_block(Era::Conway, PV, from_slot, from_slot + 200, block_no, prev)
        .await;
    let block = h.deliver(&cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(slot), *block.hash()),
        "block {block_no} must apply"
    );
    (slot, *block.hash())
}

/// Forge + deliver a block carrying `tx` on `tip`; returns (slot, hash).
async fn deliver_tx(
    h: &mut Harness,
    tip: (u64, Hash32),
    block_no: u64,
    tx: Transaction,
) -> (u64, Hash32) {
    let nonce = h
        .node
        .ledger_state
        .read()
        .await
        .epoch_nonce_for_slot(tip.0 + 1);
    for slot in tip.0 + 1..tip.0 + 200 {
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
        let (_, cbor) = crate::forge::forge_block(
            &h.creds,
            &cfg,
            SlotNo(slot),
            dugite_primitives::time::BlockNo(block_no),
            tip.1,
            &nonce,
            vec![tx.clone()],
        )
        .expect("forge");
        let block = h.decode(&cbor).expect("decodes");
        if h.node.validate_peer_header_full(&block).await.is_ok() {
            let b = h.deliver(&cbor).await;
            assert_eq!(
                h.ledger_tip_point().await,
                Point::Specific(SlotNo(slot), *b.hash()),
                "spend block {block_no} applies live"
            );
            return (slot, *b.hash());
        }
    }
    panic!("pool never elected");
}

fn copy_image(src: &std::path::Path, dst: &std::path::Path) {
    for entry in std::fs::read_dir(src).expect("read dir") {
        let entry = entry.expect("entry");
        let to = dst.join(entry.file_name());
        if entry.file_type().expect("type").is_dir() {
            std::fs::create_dir_all(&to).expect("mkdir");
            copy_image(&entry.path(), &to);
        } else if entry.file_name() != "lock" {
            std::fs::copy(entry.path(), &to).expect("copy");
        }
    }
}

async fn sorted_utxo(node: &super::Node) -> Vec<(TransactionInput, TransactionOutput)> {
    let ls = node.ledger_state.read().await;
    let mut v = ls.utxo.utxo_set.iter();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Variant {
    /// ledger snapshot + LSM snapshot taken together, then N blocks, crash.
    Paired,
    /// The store snapshot re-saved under the pre-PR name "ledger" and label "utxo".
    LegacyLabel,
    /// LSM snapshot re-saved after block 1 (LSM snapshot newer than ledger snapshot).
    LsmNewer,
    /// Ledger snapshot re-written after block 1 without the LSM snapshot.
    LedgerNewer,
    /// No store snapshot at all.
    NoLsmSnapshot,
}

struct Crash {
    pub image: tempfile::TempDir,
    pub hashes: Vec<Hash32>,
    pub final_tip: Point,
    pub live_utxo: Vec<(TransactionInput, TransactionOutput)>,
    pub storage: dugite_storage::StorageConfig,
}

/// Build a chain, snapshot, then apply `n` chained spends live and take a
/// crash image (no shutdown snapshot).
async fn crash_n_ahead(
    storage: dugite_storage::StorageConfig,
    n: usize,
    variant: Variant,
) -> Crash {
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
        assert!(block_no < 20, "ImmutableDB never received a block");
        tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
        h.node.run_background_maintenance().await;
    }
    let sk = key();
    let mut input = TransactionInput {
        transaction_id: Hash32::from_bytes([0x45; 32]),
        index: 0,
    };
    {
        let mut ls = h.node.ledger_state.write().await;
        ls.utxo
            .utxo_set
            .insert(input.clone(), out(&sk, 100_000_000));
    }
    h.node.save_ledger_snapshot().await;
    after_block(&mut h, 0, variant).await;

    let mut coin = 100_000_000u64;
    let mut hashes = Vec::new();
    for i in 1..=n {
        let tx = spend(&sk, input.clone(), coin);
        coin -= 400_000;
        input = TransactionInput {
            transaction_id: tx.hash,
            index: 0,
        };
        block_no += 1;
        tip = deliver_tx(&mut h, tip, block_no, tx).await;
        hashes.push(tip.1);
        after_block(&mut h, i, variant).await;
    }
    let live_utxo = sorted_utxo(&h.node).await;
    assert!(
        live_utxo.iter().any(|(i, _)| *i == input),
        "final output live"
    );
    {
        let mut db = h.node.chain_db.write().await;
        db.persist().expect("persist ImmutableDB");
        db.sync_volatile_wal().expect("sync VolatileDB WAL");
    }
    let image = tempfile::tempdir().expect("tempdir");
    copy_image(h.dir.path(), image.path());
    let final_tip = Point::Specific(SlotNo(tip.0), tip.1);
    drop(h);
    Crash {
        image,
        hashes,
        final_tip,
        live_utxo,
        storage,
    }
}

struct Outcome {
    pub tip: Point,
    pub chain_tip: Point,
    pub invalid: usize,
    pub peer_reports: usize,
    pub utxo_matches: bool,
    pub paired: bool,
}

async fn restart_and_replay(c: &Crash) -> Outcome {
    let mut node = build_node(c.image.path(), c.storage.clone());
    let (peer_tx, mut peer_rx) = mpsc::channel(64);
    node.peer_failure_tx = Some(peer_tx);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    node.replay_ledger_from_storage(shutdown_rx).await;
    let tip = node.ledger_state.read().await.tip.point.clone();
    let chain_tip = node.chain_db.read().await.get_tip().point;
    let handle = node.chain_sel_handle.as_ref().expect("chain sel");
    let mut invalid = 0;
    for h in &c.hashes {
        if handle.invalid_cache.write().await.get(h).is_some() {
            invalid += 1;
        }
    }
    let mut peer_reports = 0;
    while peer_rx.try_recv().is_ok() {
        peer_reports += 1;
    }
    let utxo_matches = sorted_utxo(&node).await == c.live_utxo;
    let paired = node
        .ledger_state
        .read()
        .await
        .utxo
        .utxo_set
        .store_is_paired();
    let o = Outcome {
        tip,
        chain_tip,
        invalid,
        peer_reports,
        utxo_matches,
        paired,
    };
    eprintln!(
        "outcome ledger_tip={:?} chain_tip={:?} expected={:?} invalid_cached={} peer_reports={} utxo_matches={}",
        o.tip, o.chain_tip, c.final_tip, o.invalid, o.peer_reports, o.utxo_matches
    );
    o
}

async fn after_block(h: &mut Harness, i: usize, variant: Variant) {
    let mut ls = h.node.ledger_state.write().await;
    match (variant, i) {
        (Variant::LegacyLabel, 0) => {
            let name =
                dugite_ledger::state::utxo_store_snapshot_name(ls.tip.point.slot().unwrap().0);
            let store = ls.utxo.utxo_set.store_mut().expect("lsm store");
            store.delete_snapshot(&name).expect("delete");
            store.save_snapshot("ledger").expect("legacy save");
            assert_eq!(store.list_snapshots(), vec!["ledger".to_string()]);
            assert!(!store.has_labelled_snapshot(), "control: a pre-label store");
        }
        (Variant::NoLsmSnapshot, 0) => {
            let name =
                dugite_ledger::state::utxo_store_snapshot_name(ls.tip.point.slot().unwrap().0);
            let store = ls.utxo.utxo_set.store_mut().expect("lsm store");
            store.delete_snapshot(&name).expect("delete");
            assert!(
                store.list_snapshots().is_empty(),
                "control: no store snapshot"
            );
        }
        (Variant::LsmNewer, 1) => {
            ls.save_utxo_snapshot().expect("utxo snapshot");
        }
        (Variant::LedgerNewer, 1) => {
            let path = h.dir.path().join("db").join("ledger-snapshot.bin");
            ls.save_snapshot(&path).expect("ledger snapshot only");
        }
        _ => {}
    }
}

fn assert_recovered(c: &Crash, o: &Outcome) {
    assert_eq!(o.invalid, 0, "honest blocks cached invalid");
    assert_eq!(o.peer_reports, 0, "peers reported");
    assert_eq!(o.tip, c.final_tip, "ledger must reach the pre-crash tip");
    assert_eq!(o.chain_tip, c.final_tip, "chain kept");
    assert!(o.utxo_matches, "UTxO set must equal the live pre-crash set");
}

/// The store is ahead of the ledger snapshot by three chained spends.
#[tokio::test(flavor = "multi_thread")]
async fn crash_three_spends_ahead_recovers() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
}

/// The same with the in-memory backend, whose UTxO set is in the snapshot.
#[tokio::test(flavor = "multi_thread")]
async fn crash_three_spends_ahead_recovers_in_memory() {
    let mut storage = dugite_storage::StorageConfig::default();
    storage.utxo.backend = dugite_storage::UtxoBackend::InMemory;
    let c = crash_n_ahead(storage, 3, Variant::Paired).await;
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
}

/// A second crash right after `Node::new` restored the store (before any
/// replay), then a normal start: the restore must be repeatable.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_crash_right_after_the_restore_recovers() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    {
        let node = build_node(c.image.path(), c.storage.clone());
        let second = tempfile::tempdir().expect("tempdir");
        copy_image(c.image.path(), second.path());
        drop(node);
        let c2 = Crash {
            image: second,
            hashes: c.hashes.clone(),
            final_tip: c.final_tip.clone(),
            live_utxo: c.live_utxo.clone(),
            storage: c.storage.clone(),
        };
        let o = restart_and_replay(&c2).await;
        assert_recovered(&c2, &o);
    }
}

/// Start-up states with no store snapshot at the ledger tip: the replay must
/// not validate against the ahead store, and must still converge with
/// nothing cached invalid. Validating here is what the pairing gate stops.
#[tokio::test(flavor = "multi_thread")]
async fn unlabelled_store_snapshot_replays_without_validation() {
    let c = crash_n_ahead(lsm(), 3, Variant::LegacyLabel).await;
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
    assert!(
        o.paired,
        "once the replay reaches the ChainDB tip the store is at the ledger tip again"
    );
}

/// A store written before labels keeps the released start rule: the newest
/// snapshot on the selected chain, of any depth. Here it is one block deep,
/// short of k, which under the paired rule would start from genesis (and a
/// genesis replay cannot rebuild this harness's injected UTxO).
#[tokio::test(flavor = "multi_thread")]
async fn unlabelled_store_starts_from_a_shallow_snapshot() {
    let c = crash_n_ahead(lsm(), 1, Variant::LegacyLabel).await;
    {
        let node = build_node(c.image.path(), c.storage.clone());
        let start = node.ledger_state.read().await.tip.point.clone();
        assert_ne!(start, Point::Origin, "the shallow snapshot, not genesis");
        drop(node);
    }
}

async fn store_paired(node: &crate::node::Node) -> bool {
    node.ledger_state
        .read()
        .await
        .utxo
        .utxo_set
        .store_is_paired()
}

/// The store is taken as holding the UTxO set at the ledger tip only once
/// the ledger has reached the ChainDB tip: below it, an unpaired store may
/// still be ahead of the ledger.
#[tokio::test(flavor = "multi_thread")]
async fn the_store_is_paired_only_at_the_chain_tip() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let node = build_node(c.image.path(), c.storage.clone());
    node.ledger_state
        .write()
        .await
        .utxo
        .utxo_set
        .set_store_paired(false);
    let ledger_tip = node.ledger_state.read().await.tip.point.clone();
    assert_ne!(
        ledger_tip, c.final_tip,
        "control: the ledger is behind the chain"
    );
    node.pair_utxo_store_at_chain_tip(&c.final_tip).await;
    assert!(
        !store_paired(&node).await,
        "a ledger below the chain tip leaves the store unpaired"
    );
    node.pair_utxo_store_at_chain_tip(&ledger_tip).await;
    assert!(
        store_paired(&node).await,
        "a ledger at the chain tip pairs it"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_store_snapshot_replays_without_validation() {
    let c = crash_n_ahead(lsm(), 3, Variant::NoLsmSnapshot).await;
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
}

#[tokio::test(flavor = "multi_thread")]
async fn store_snapshot_newer_than_the_ledger_snapshot_recovers() {
    let c = crash_n_ahead(lsm(), 3, Variant::LsmNewer).await;
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
}

#[tokio::test(flavor = "multi_thread")]
async fn ledger_snapshot_newer_than_the_store_snapshot_recovers() {
    let c = crash_n_ahead(lsm(), 3, Variant::LedgerNewer).await;
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
}

/// An unpaired start (the store ahead of the ledger snapshot) whose replay
/// saves before it has caught up: this runs the two calls the replay's
/// post-loop save makes, on a node whose ledger is at the snapshot and whose
/// store is at the crash tip. Saving the store snapshot under the ledger tip
/// here would make the next start trust a store that is not there, validate
/// against it and reject the honest spends.
#[tokio::test(flavor = "multi_thread")]
async fn an_unpaired_store_is_never_labelled_with_the_ledger_tip() {
    let c = crash_n_ahead(lsm(), 3, Variant::LegacyLabel).await;
    {
        let node = build_node(c.image.path(), c.storage.clone());
        let mut ls = node.ledger_state.write().await;
        ls.save_utxo_snapshot().expect("post-loop utxo save");
        ls.save_snapshot(&c.image.path().join("db").join("ledger-snapshot.bin"))
            .expect("post-loop ledger save");
        drop(ls);
        let second = tempfile::tempdir().expect("tempdir");
        copy_image(c.image.path(), second.path());
        drop(node);
        let c2 = Crash {
            image: second,
            hashes: c.hashes.clone(),
            final_tip: c.final_tip.clone(),
            live_utxo: c.live_utxo.clone(),
            storage: c.storage.clone(),
        };
        let o = restart_and_replay(&c2).await;
        assert_recovered(&c2, &o);
    }
}

/// The same through the real code: an unpaired start runs the replay, which
/// saves snapshots, and stops before it reaches the ChainDB tip
/// (`DUGITE_REPLAY_LIMIT=0`; a SIGTERM or a kill stops it the same way). The
/// next start must still find the store unpaired and recover.
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_unpaired_replay_leaves_the_next_start_unpaired() {
    let c = crash_n_ahead(lsm(), 3, Variant::LegacyLabel).await;
    let mut node = build_node(c.image.path(), c.storage.clone());
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    // A limit of 0 for this task only: a process-wide `set_var` stopped the
    // replays of other tests running at the same time.
    super::sync::REPLAY_LIMIT_FOR_TEST
        .scope(0, node.replay_ledger_from_storage(shutdown_rx))
        .await;
    let second = tempfile::tempdir().expect("tempdir");
    copy_image(c.image.path(), second.path());
    drop(node);
    let c2 = Crash {
        image: second,
        hashes: c.hashes.clone(),
        final_tip: c.final_tip.clone(),
        live_utxo: c.live_utxo.clone(),
        storage: c.storage.clone(),
    };
    let o = restart_and_replay(&c2).await;
    assert_recovered(&c2, &o);
}

/// Restoring the store at open empties its address index. The index must be
/// rebuilt there, before any replay: address queries over N2C would
/// otherwise answer from an empty index. The snapshot is k (2) blocks deep,
/// so the restart starts from it.
#[tokio::test(flavor = "multi_thread")]
async fn address_index_is_rebuilt_when_the_store_is_restored() {
    let c = crash_n_ahead(lsm(), 2, Variant::Paired).await;
    let mut node = build_node(c.image.path(), c.storage.clone());
    let addr = out(&key(), 1).address;
    let (size0, at0, n0) = {
        let ls = node.ledger_state.read().await;
        (
            ls.utxo.utxo_set.address_index_size(),
            ls.utxo.utxo_set.utxos_at_address(&addr).len(),
            ls.utxo.utxo_set.len(),
        )
    };
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    node.replay_ledger_from_storage(shutdown_rx).await;
    let (size1, at1) = {
        let ls = node.ledger_state.read().await;
        (
            ls.utxo.utxo_set.address_index_size(),
            ls.utxo.utxo_set.utxos_at_address(&addr).len(),
        )
    };
    assert_eq!(n0, 1, "one UTxO in the store");
    assert_eq!(size0, 1, "the restore at open rebuilds the address index");
    assert_eq!(at0, 1, "the UTxO is found by address once the node is open");
    assert_eq!(size1, 1);
    assert_eq!(at1, 1, "and still after start-up");
}

// ── Fork switches below the startup tip ─────────────────────────────────────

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

/// Leader slot >= from for a block on `prev`, then the block with `txs`.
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

async fn scenario(storage: dugite_storage::StorageConfig, restart: bool) {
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
    h.node.save_ledger_snapshot().await;

    let tx_a = signed_spend(&sk, a.clone(), 10_000_000);
    let tx_b = signed_spend(&sk, b.clone(), 10_000_000);
    // T1 spends A, T2 spends B: both volatile, both after the snapshot.
    let (s1, c1) = block_on(&mut h, tip.0 + 1, block_no + 1, tip.1, vec![tx_a]).await;
    let b1 = h.deliver(&c1).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(s1), *b1.hash())
    );
    let (s2, c2) = block_on(&mut h, s1 + 1, block_no + 2, *b1.hash(), vec![tx_b.clone()]).await;
    let b2 = h.deliver(&c2).await;
    let t2 = Point::Specific(SlotNo(s2), *b2.hash());
    assert_eq!(h.ledger_tip_point().await, t2);

    let mut h = if restart {
        {
            let mut db = h.node.chain_db.write().await;
            db.persist().expect("persist");
            db.sync_volatile_wal().expect("sync");
        }
        let crash = tempfile::tempdir().expect("tempdir");
        copy_crash_image(h.dir.path(), crash.path());
        drop(h);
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
        let (_stx, srx) = watch::channel(false);
        let pushed = h.node.replay_ledger_from_storage(srx).await;
        assert_eq!(
            h.ledger_tip_point().await,
            t2,
            "startup replay reaches the pre-crash tip"
        );
        // What `Node::run` does right after the replay (mod.rs, "startup replay complete").
        if !pushed {
            h.node.reanchor_ledger_seq("startup replay complete").await;
        }
        h
    } else {
        h
    };

    // A competing branch off T1: T2' (the same spend of B, another slot) and T3'.
    let (s2p, c2p) = block_on(&mut h, s2 + 1, block_no + 2, *b1.hash(), vec![tx_b]).await;
    let b2p = h.deliver(&c2p).await;
    let (s3p, c3p) = block_on(&mut h, s2p + 1, block_no + 3, *b2p.hash(), vec![]).await;
    let b3p = h.deliver(&c3p).await;
    let want = Point::Specific(SlotNo(s3p), *b3p.hash());

    let ledger = h.ledger_tip_point().await;
    let chain = h.chain_db_tip_point().await;
    let inv2 = h.is_marked_invalid(b2p.hash()).await;
    let inv3 = h.is_marked_invalid(b3p.hash()).await;
    let mut reports = 0;
    while h.peer_rx.try_recv().is_ok() {
        reports += 1;
    }
    assert!(!inv2 && !inv3, "an honest fork block was cached invalid");
    assert_eq!(reports, 0, "an honest peer was reported");
    assert_eq!(chain, want, "the longer honest fork is the selected chain");
    assert_eq!(ledger, want, "and the ledger follows it");
}

fn in_memory() -> dugite_storage::StorageConfig {
    let mut s = dugite_storage::StorageConfig::default();
    s.utxo.backend = dugite_storage::UtxoBackend::InMemory;
    s
}

/// A fork switch that rolls back a block applied after the last snapshot.
/// Without a restart the in-memory window serves the rollback.
#[tokio::test(flavor = "multi_thread")]
async fn fork_switch_below_the_tip_live_lsm() {
    scenario(lsm_storage(), false).await;
}

/// After a crash and restart the window starts at the startup tip, so the
/// rollback reloads a ledger snapshot. Its UTxO set must come from the store
/// snapshot saved with it, not the newest one, or the fork's spend of an
/// input the rolled-back block also spent fails as a missing input and the
/// honest fork is cached invalid.
#[tokio::test(flavor = "multi_thread")]
async fn fork_switch_below_the_startup_tip_after_a_crash_lsm() {
    scenario(lsm_storage(), true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn fork_switch_below_the_startup_tip_after_a_crash_in_memory() {
    scenario(in_memory(), true).await;
}

/// A store whose snapshots are labelled, none of them at the tip of any
/// ledger snapshot on disk (the newer ledger file was written without its
/// store snapshot): no ledger file is a start point, so the node starts from
/// genesis and wipes the store rather than replay over a UTxO set of unknown
/// position.
#[tokio::test(flavor = "multi_thread")]
async fn a_labelled_store_that_pairs_with_no_ledger_snapshot_starts_from_genesis() {
    let c = crash_n_ahead(lsm(), 3, Variant::LedgerNewer).await;
    let db = c.image.path().join("db");
    let pairs = dugite_ledger::state::utxo_store_pair_tips(&db.join("utxo-store"));
    assert!(
        !pairs.is_empty(),
        "control: the store has labelled snapshots"
    );
    let mut removed = 0;
    for e in std::fs::read_dir(&db).unwrap().flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if pairs
            .iter()
            .any(|(slot, _)| name.ends_with(&format!("-slot{slot}.bin")))
        {
            std::fs::remove_file(e.path()).unwrap();
            removed += 1;
        }
    }
    assert!(removed > 0, "control: the paired ledger files are gone");
    assert!(
        db.join(super::start_point::LATEST_SNAPSHOT).exists(),
        "control: the unpaired ledger file is still there"
    );
    let node = build_node(c.image.path(), c.storage.clone());
    let ls = node.ledger_state.read().await;
    assert_eq!(
        ls.tip.point,
        Point::Origin,
        "the ledger starts from genesis"
    );
    let store = ls.utxo.utxo_set.store().expect("lsm store");
    assert!(!store.holds_entries(), "the UTxO store is wiped");
}

/// The UTxO store cannot be opened while the ledger snapshot holds no UTxOs
/// (an LSM-mode snapshot keeps them in the store): the UTxO set is unknown,
/// so the node refuses to start rather than run on an empty one.
#[tokio::test(flavor = "multi_thread")]
async fn an_unopenable_store_under_an_lsm_ledger_snapshot_is_refused() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let store = c.image.path().join("db").join("utxo-store");
    std::fs::remove_dir_all(&store).unwrap();
    std::fs::write(&store, b"not a directory").unwrap();
    let err = super::era_tag_tests::try_build_node(c.image.path(), c.storage.clone())
        .err()
        .expect("Node::new must refuse to run without the UTxO set");
    assert!(
        err.to_string().contains("Failed to open the UTxO store"),
        "{err}"
    );
}
