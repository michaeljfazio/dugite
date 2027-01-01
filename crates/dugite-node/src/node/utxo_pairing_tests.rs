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
use dugite_primitives::time::SlotNo;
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

pub(super) fn lsm() -> dugite_storage::StorageConfig {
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

pub(super) fn spend(sk: &PaymentSigningKey, input: TransactionInput, coin: u64) -> Transaction {
    spend_into(sk, input, coin, 400_000, OutputDatum::None)
}

/// As [`spend`], with another fee and a datum in the output.
fn spend_into(
    sk: &PaymentSigningKey,
    input: TransactionInput,
    coin: u64,
    fee: u64,
    datum: OutputDatum,
) -> Transaction {
    let mut output = out(sk, coin - fee);
    output.datum = datum;
    spend_to(sk, input, fee, output)
}

/// A transaction that spends `input` into `output` alone.
fn spend_to(
    sk: &PaymentSigningKey,
    input: TransactionInput,
    fee: u64,
    output: TransactionOutput,
) -> Transaction {
    let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
    tx.era = Era::Conway;
    tx.body.inputs = vec![input];
    tx.body.outputs = vec![output];
    tx.body.fee = Lovelace(fee);
    signed(sk, tx)
}

/// `tx` with the hash of its body and the signature of `sk`.
fn signed(sk: &PaymentSigningKey, mut tx: Transaction) -> Transaction {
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
pub(super) async fn deliver_tx(
    h: &mut Harness,
    tip: (u64, Hash32),
    block_no: u64,
    tx: Transaction,
) -> (u64, Hash32) {
    deliver_txs(h, tip, block_no, vec![tx]).await
}

/// As [`deliver_tx`], with all of `txs` in the block.
async fn deliver_txs(
    h: &mut Harness,
    tip: (u64, Hash32),
    block_no: u64,
    txs: Vec<Transaction>,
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
            super::era_tag_tests::wire_block_no(block_no),
            tip.1,
            &nonce,
            txs.clone(),
        )
        .expect("forge");
        let block = h.decode(&cbor).expect("decodes");
        if h.validate_strict(&block).await.is_ok() {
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

/// Write what the UTxO store holds in memory to a run, as its flushes do between
/// two snapshots: a crash after this leaves the store ahead of the snapshot.
pub(super) async fn flush_store(node: &super::Node) {
    let mut ls = node.ledger_state.write().await;
    if let Some(store) = ls.utxo.utxo_set.store_mut() {
        store.flush().expect("flush the UTxO store");
    }
}

pub(super) fn copy_image(src: &std::path::Path, dst: &std::path::Path) {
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

pub(super) async fn sorted_utxo(node: &super::Node) -> Vec<(TransactionInput, TransactionOutput)> {
    let ls = node.ledger_state.read().await;
    let mut v = ls.utxo.utxo_set.iter();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Variant {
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

pub(super) struct Crash {
    pub image: tempfile::TempDir,
    pub hashes: Vec<Hash32>,
    pub final_tip: Point,
    pub live_utxo: Vec<(TransactionInput, TransactionOutput)>,
    pub storage: dugite_storage::StorageConfig,
}

/// Build a chain, snapshot, then apply `n` chained spends live and take a
/// crash image (no shutdown snapshot). The store has all of them in its runs.
pub(super) async fn crash_n_ahead(
    storage: dugite_storage::StorageConfig,
    n: usize,
    variant: Variant,
) -> Crash {
    crash_n_ahead_as(storage, n, variant, OutputDatum::None, Some(n)).await
}

/// A node whose ImmutableDB has a block, its tip and the tip's block number.
async fn node_with_an_immutable_block(
    storage: dugite_storage::StorageConfig,
) -> (Harness, (u64, Hash32), u64) {
    crate::node::era_tag_tests::retain_volatile_blocks(2);
    let mut h = Harness::new_with(PV, 2, storage).await;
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
    (h, tip, block_no)
}

/// As [`crash_n_ahead`], with `datum` in the output of the last block, for a
/// store that wrote its buffer to a run after block `flushed_after`. The blocks
/// after that one are lost to it.
pub(super) async fn crash_n_ahead_as(
    storage: dugite_storage::StorageConfig,
    n: usize,
    variant: Variant,
    datum: OutputDatum,
    flushed_after: Option<usize>,
) -> Crash {
    let (mut h, mut tip, mut block_no) = node_with_an_immutable_block(storage.clone()).await;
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
        let tx = if i == n && datum != OutputDatum::None {
            spend_into(&sk, input.clone(), coin, 800_000, datum.clone())
        } else {
            spend(&sk, input.clone(), coin)
        };
        coin -= tx.body.fee.0;
        input = TransactionInput {
            transaction_id: tx.hash,
            index: 0,
        };
        block_no += 1;
        tip = deliver_tx(&mut h, tip, block_no, tx).await;
        hashes.push(tip.1);
        after_block(&mut h, i, variant).await;
        if flushed_after == Some(i) {
            flush_store(&h.node).await;
        }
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

pub(super) struct Outcome {
    pub tip: Point,
    pub chain_tip: Point,
    pub invalid: usize,
    pub peer_reports: usize,
    pub utxo_matches: bool,
    pub paired: bool,
}

pub(super) async fn restart_and_replay(c: &Crash) -> Outcome {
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
            assert!(!store.has_labelled_snapshot(), "control: no label");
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

pub(super) fn assert_recovered(c: &Crash, o: &Outcome) {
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

/// The same with the last flush after the second spend: the third block is lost
/// to the store, the first two are in a run that the snapshot does not have.
#[tokio::test(flavor = "multi_thread")]
async fn crash_two_flushed_spends_ahead_recovers() {
    let c = crash_n_ahead_as(lsm(), 3, Variant::Paired, OutputDatum::None, Some(2)).await;
    let left = left_in_the_store(&c);
    assert_ne!(left, c.live_utxo, "control: the third block is lost");
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
}

/// The same with nothing written since the snapshot.
#[tokio::test(flavor = "multi_thread")]
async fn crash_without_a_flush_since_the_snapshot_recovers() {
    let c = crash_n_ahead_as(lsm(), 3, Variant::Paired, OutputDatum::None, None).await;
    let left = left_in_the_store(&c);
    assert_ne!(left, c.live_utxo, "control: the three blocks are lost");
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
}

/// What the kill left in the store itself, read from a copy without a restore.
fn left_in_the_store(c: &Crash) -> Vec<(TransactionInput, TransactionOutput)> {
    let copy = tempfile::tempdir().expect("tempdir");
    copy_image(&c.image.path().join("db").join("utxo-store"), copy.path());
    let mut set = dugite_ledger::UtxoSet::new();
    set.attach_store(dugite_ledger::UtxoStore::open(copy.path()).expect("open"));
    let mut left = set.iter();
    left.sort_by(|a, b| a.0.cmp(&b.0));
    left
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

/// A store without a snapshot saved with a ledger snapshot (a kill before the first
/// one was complete, or a store from before snapshots carried their tip) cannot be
/// placed on the chain. The ledger starts from genesis over the stored blocks, on an
/// empty store, so that every block of the VolatileDB is judged. One warning says so
/// and does not ask for the database to be deleted.
///
/// Before, the newest ledger snapshot was used with the store as it was, and the
/// VolatileDB was applied on top without validation.
#[tokio::test(flavor = "multi_thread")]
async fn a_store_without_a_labelled_snapshot_starts_from_genesis() {
    let _serial = super::forge_clock_tests::one_log_test_at_a_time().await;
    for variant in [Variant::LegacyLabel, Variant::NoLsmSnapshot] {
        let c = crash_n_ahead(lsm(), 3, variant).await;
        assert!(
            !lsm_form_snapshots(&c.image.path().join("db")).is_empty(),
            "control: a ledger snapshot"
        );
        let (logs, guard) = super::forge_clock_tests::capture_logs();
        let node = build_node(c.image.path(), c.storage.clone());
        drop(guard);
        {
            let ls = node.ledger_state.read().await;
            assert_eq!(ls.tip.point, Point::Origin, "{variant:?}");
            let store = ls.utxo.utxo_set.store().expect("lsm store");
            assert!(!store.holds_entries(), "{variant:?}: the store is wiped");
            assert!(ls.utxo.utxo_set.store_is_paired(), "{variant:?}");
        }
        assert_eq!(
            node.chain_db.read().await.get_tip().point,
            c.final_tip,
            "{variant:?}: the stored blocks stay"
        );
        let warned = logs.lines_with("from genesis over the stored blocks");
        assert_eq!(warned.len(), 1, "{warned:?}");
        for part in [
            "WARN",
            "no snapshot that was saved with a ledger snapshot",
            "nothing is downloaded again",
            "takes a while",
            "dugite-node mithril-import",
            "older release",
        ] {
            assert!(warned[0].contains(part), "{part}: {warned:?}");
        }
        for line in logs.lines_with("WARN") {
            assert!(
                !line.to_lowercase().contains("delete the database"),
                "{line}"
            );
        }
    }
}

/// An output no block of the chain created: what a block of another fork
/// leaves in a store that nobody can place on the chain.
fn foreign_input() -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([0x7e; 32]),
        index: 3,
    }
}

/// A ledger snapshot that loads, over a store that holds entries but no
/// snapshot saved at its tip: the ledger starts from genesis over an empty
/// store. Nothing the store held is served, least of all an output that no
/// block of the chain created. The one warning names the snapshot and why it
/// is not used.
async fn a_store_without_a_pair_is_rebuilt(variant: Variant, n: usize) {
    let _serial = super::forge_clock_tests::one_log_test_at_a_time().await;
    let c = crash_n_ahead(lsm(), n, variant).await;
    let db = c.image.path().join("db");
    let files = super::start_point::ledger_snapshot_files(&db);
    assert_eq!(files.len(), 1, "control: one ledger snapshot");
    {
        let mut store =
            dugite_ledger::utxo_store::UtxoStore::open(db.join("utxo-store")).expect("open");
        store.insert(foreign_input(), out(&key(), 777_000_000));
        store.flush().expect("flush");
        assert!(!store.has_labelled_snapshot(), "control: no label");
    }
    let (logs, _guard) = super::forge_clock_tests::capture_logs();
    let node = build_node(c.image.path(), c.storage.clone());
    assert_eq!(node.ledger_state.read().await.tip.point, Point::Origin);
    let served = sorted_utxo(&node).await;
    assert!(served.iter().all(|(i, _)| *i != foreign_input()));
    assert!(c
        .live_utxo
        .iter()
        .all(|(i, _)| !served.iter().any(|(s, _)| s == i)));
    assert!(store_paired(&node).await, "the rebuild starts paired");

    let warned = logs.lines_with("from genesis over the stored blocks");
    assert_eq!(warned.len(), 1, "{warned:?}");
    let name = files[0].path.file_name().expect("name").to_string_lossy();
    for part in [name.as_ref(), super::start_point::NO_PAIR] {
        assert!(warned[0].contains(part), "{part}: {warned:?}");
    }
    assert!(!files[0].path.exists(), "the snapshot is set aside");
    assert!(!db.join(super::start_point::LATEST_SNAPSHOT).exists());
    let kept = std::fs::read_dir(&db)
        .expect("read dir")
        .filter(|e| {
            let name = e.as_ref().expect("entry").file_name();
            name.to_string_lossy().contains(name_stem(&files[0].path))
        })
        .count();
    assert!(kept > 0, "set aside, not deleted");
}

fn name_stem(path: &std::path::Path) -> &str {
    path.file_stem().and_then(|s| s.to_str()).expect("stem")
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unlabelled_store_snapshot_is_rebuilt_from_genesis() {
    a_store_without_a_pair_is_rebuilt(Variant::LegacyLabel, 3).await;
}

/// The same for a snapshot that is not k (2) blocks deep.
#[tokio::test(flavor = "multi_thread")]
async fn an_unlabelled_store_under_a_shallow_snapshot_is_rebuilt_from_genesis() {
    a_store_without_a_pair_is_rebuilt(Variant::LegacyLabel, 1).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_store_without_any_snapshot_is_rebuilt_from_genesis() {
    a_store_without_a_pair_is_rebuilt(Variant::NoLsmSnapshot, 3).await;
}

/// The start finds no snapshot final enough, wipes the store and replays from
/// genesis, and the node is killed during that replay. The store then holds a
/// part of the chain and no label, and the ledger snapshot that was not final
/// enough is still there. The next start must not put that snapshot over the
/// store: every output between the kill and the snapshot would be missing.
#[tokio::test(flavor = "multi_thread")]
async fn a_kill_during_a_genesis_replay_does_not_pair_the_store_with_an_old_snapshot() {
    let c = crash_n_ahead(lsm(), 1, Variant::Paired).await;
    let killed = tempfile::tempdir().expect("tempdir");
    {
        let node = build_node(c.image.path(), c.storage.clone());
        assert_eq!(
            node.ledger_state.read().await.tip.point,
            Point::Origin,
            "control: the snapshot is one block deep, short of k"
        );
        node.ledger_state
            .write()
            .await
            .utxo
            .utxo_set
            .insert(key_input(), out(&key(), 5_000_000));
        flush_store(&node).await;
        copy_image(c.image.path(), killed.path());
    }
    let db = killed.path().join("db");
    assert!(
        !super::start_point::ledger_snapshot_files(&db).is_empty(),
        "control: the ledger snapshot is still there"
    );
    {
        let copy = tempfile::tempdir().expect("tempdir");
        copy_image(&db.join("utxo-store"), copy.path());
        let store = dugite_ledger::utxo_store::UtxoStore::open(copy.path()).expect("open");
        assert!(
            store.contains(&key_input()),
            "control: a part of the replay"
        );
        assert!(!store.has_labelled_snapshot(), "control: no label");
    }
    let node = build_node(killed.path(), c.storage.clone());
    assert_eq!(node.ledger_state.read().await.tip.point, Point::Origin);
    let served = sorted_utxo(&node).await;
    assert!(served.iter().all(|(i, _)| *i != key_input()));
}

/// A kill between the wipe of the store and the setting aside of its ledger
/// snapshots: the next start comes to the same rebuild.
#[tokio::test(flavor = "multi_thread")]
async fn a_kill_between_the_wipe_and_the_setting_aside_ends_in_the_same_rebuild() {
    let c = crash_n_ahead(lsm(), 3, Variant::NoLsmSnapshot).await;
    let killed = tempfile::tempdir().expect("tempdir");
    let (from, to) = (c.image.path().to_path_buf(), killed.path().to_path_buf());
    super::tests_store_preflight::AFTER_WIPE.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || copy_image(&from, &to)));
    });
    drop(build_node(c.image.path(), c.storage.clone()));
    let db = killed.path().join("db");
    assert!(
        !db.join("utxo-store").exists() && !lsm_form_snapshots(&db).is_empty(),
        "control: killed after the wipe, before the snapshots were set aside"
    );
    let (tip, lsm_left, tomb_left) = start_over(killed.path(), &c.storage).await;
    assert_eq!(tip, Point::Origin);
    assert!(lsm_left.is_empty(), "the snapshots are set aside");
    assert!(!tomb_left);
}

/// The metadata of the store snapshot that pairs with the ledger snapshot
/// cannot be read. Whether the pair exists is unknown, so the start is
/// refused, names the file, and leaves every file as it was. Once the file can
/// be read again the node starts from the pair.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_store_snapshot_label_refuses_the_start_and_changes_nothing() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let db = c.image.path().join("db");
    let store = db.join("utxo-store");
    let names = dugite_lsm::list_snapshots(&store);
    assert_eq!(names.len(), 1, "control: one store snapshot");
    let meta = dugite_lsm::snapshot_metadata_path(&store, &names[0]);
    let aside = c.image.path().join("metadata.bin");
    std::fs::rename(&meta, &aside).expect("move aside");
    // A directory in place of the file: the read fails for every user.
    std::fs::create_dir(&meta).expect("mkdir");
    let before = all_but_the_volatile_log(&db);
    let msg = refused(&c);
    assert!(msg.contains(&meta.display().to_string()), "{msg}");
    assert!(msg.contains("The UTxO store was not wiped"), "{msg}");
    assert_untouched(&before, &all_but_the_volatile_log(&db), "the database");

    std::fs::remove_dir(&meta).expect("rmdir");
    std::fs::rename(&aside, &meta).expect("move back");
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
}

/// The same for a folder of store snapshots without permission to enter it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_folder_of_store_snapshots_refuses_the_start_and_changes_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let db = c.image.path().join("db");
    let before = all_but_the_volatile_log(&db);
    let snapshots = db.join("utxo-store").join("snapshots");
    let mode = |m| std::fs::set_permissions(&snapshots, std::fs::Permissions::from_mode(m));
    mode(0o000).expect("chmod");
    // chmod does not stop root: skip where the directory is still readable.
    if std::fs::read_dir(&snapshots).is_ok() {
        mode(0o755).expect("chmod back");
        assert!(
            std::env::var_os("CI").is_none(),
            "CI must not run this test as root: it would check nothing"
        );
        eprintln!("skipped: running as a user that ignores directory permissions");
        return;
    }
    let msg = refused(&c);
    mode(0o755).expect("chmod back");
    assert!(msg.contains(&snapshots.display().to_string()), "{msg}");
    assert!(msg.contains("The UTxO store was not wiped"), "{msg}");
    assert_untouched(&before, &all_but_the_volatile_log(&db), "the database");
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
}

/// A database whose store has only a snapshot saved at another tip than its
/// one ledger snapshot's: that ledger snapshot would be set aside.
async fn a_store_with_only_foreign_labels() -> Crash {
    let c = crash_n_ahead(lsm(), 3, Variant::NoLsmSnapshot).await;
    let db = c.image.path().join("db");
    let mut store =
        dugite_ledger::utxo_store::UtxoStore::open(db.join("utxo-store")).expect("open");
    let elsewhere = Point::Specific(SlotNo(1), Hash32::from_bytes([0xab; 32]));
    store
        .save_snapshot_labeled(
            &dugite_ledger::state::utxo_store_snapshot_name(1),
            &dugite_ledger::state::utxo_snapshot_label(&elsewhere),
        )
        .expect("save");
    assert!(store.has_labelled_snapshot(), "control");
    c
}

/// Control for the two refusals below: this start sets the snapshot aside.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_over_foreign_labels_sets_the_snapshot_aside() {
    let c = a_store_with_only_foreign_labels().await;
    let (tip, lsm_left, _) = start_over(c.image.path(), &c.storage).await;
    assert_eq!(tip, Point::Origin);
    assert!(lsm_left.is_empty(), "set aside with the wiped store");
}

/// A start that refuses because a label cannot be read sets nothing aside,
/// not even a snapshot that is known to have no pair.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_refused_for_an_unreadable_label_sets_nothing_aside() {
    let c = a_store_with_only_foreign_labels().await;
    let db = c.image.path().join("db");
    // A second ledger snapshot, whose store snapshot cannot be read.
    let first = super::start_point::ledger_snapshot_files(&db).remove(0);
    let slot = first.slot.expect("slot") + 1000;
    let second = super::start_point::ledger_snapshot_path(&db, first.epoch, slot);
    std::fs::copy(&first.path, &second).expect("copy");
    let sidecar = dugite_ledger::SnapshotMeta::sidecar_path;
    std::fs::copy(sidecar(&first.path), sidecar(&second)).expect("copy");
    let name = dugite_ledger::state::utxo_store_snapshot_name(slot);
    let meta = dugite_lsm::snapshot_metadata_path(&db.join("utxo-store"), &name);
    std::fs::create_dir_all(&meta).expect("mkdir");
    let before = all_but_the_volatile_log(&db);
    let msg = refused(&c);
    assert!(msg.contains(&meta.display().to_string()), "{msg}");
    assert_untouched(&before, &all_but_the_volatile_log(&db), "the database");
}

/// Nor does a start that refuses because another process took the store after
/// the start-up check.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_refused_for_a_held_store_sets_nothing_aside() {
    let c = a_store_with_only_foreign_labels().await;
    let db = c.image.path().join("db");
    let before = store_and_snapshots(&db);
    let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = holder.clone();
    let store = db.join("utxo-store");
    super::tests_store_preflight::AFTER_PREFLIGHT.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            *slot.borrow_mut() =
                Some(dugite_ledger::utxo_store::UtxoStore::open(&store).expect("hold"));
        }));
    });
    let msg = refused(&c);
    assert!(holder.borrow().is_some(), "control: the hook ran");
    assert!(msg.contains("locked by another process"), "{msg}");
    holder.borrow_mut().take();
    assert_untouched(&before, &store_and_snapshots(&db), "store and snapshots");
}

/// A ledger snapshot that keeps its UTxOs in the store, beside a sidecar that
/// says it carries them. Its content decides: it is not used without a pair,
/// and the node starts from genesis instead of refusing at every start.
#[tokio::test(flavor = "multi_thread")]
async fn a_sidecar_that_wrongly_says_in_memory_does_not_stop_the_start() {
    let c = crash_n_ahead(lsm(), 3, Variant::NoLsmSnapshot).await;
    let db = c.image.path().join("db");
    let file = super::start_point::ledger_snapshot_files(&db).remove(0);
    let mut meta = dugite_ledger::SnapshotMeta::load(&file.path).expect("sidecar");
    meta.backend = dugite_ledger::SnapshotBackend::DugiteMem.as_tag().into();
    meta.write_atomic(&file.path).expect("write");
    let node = build_node(c.image.path(), c.storage.clone());
    assert_eq!(node.ledger_state.read().await.tip.point, Point::Origin);
}

/// Such a sidecar does not make a failed read of the pair harmless either: the
/// snapshot needs that pair, so the start is refused and the store is kept.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_label_under_a_sidecar_that_says_in_memory_refuses_the_start() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let db = c.image.path().join("db");
    let file = super::start_point::ledger_snapshot_files(&db).remove(0);
    let mut sidecar = dugite_ledger::SnapshotMeta::load(&file.path).expect("sidecar");
    sidecar.backend = dugite_ledger::SnapshotBackend::DugiteMem.as_tag().into();
    sidecar.write_atomic(&file.path).expect("write");
    let store = db.join("utxo-store");
    let name = dugite_lsm::list_snapshots(&store).remove(0);
    let meta = dugite_lsm::snapshot_metadata_path(&store, &name);
    std::fs::remove_file(&meta).expect("remove");
    std::fs::create_dir(&meta).expect("mkdir");
    let before = all_but_the_volatile_log(&db);
    let msg = refused(&c);
    assert!(msg.contains(&meta.display().to_string()), "{msg}");
    assert_untouched(&before, &all_but_the_volatile_log(&db), "the database");
}

/// A label that can be read but not decoded stops the start, which changes nothing: the
/// snapshot is damaged, not missing. (cardano-node: the exception of
/// `openTableFromSnapshotWith` is lifted past the failures that `initialize` handles,
/// ouroboros-consensus 5.5.0.0 `LedgerDB/V2/LSM.hs` L574-581.)
#[tokio::test(flavor = "multi_thread")]
async fn a_corrupt_store_snapshot_label_stops_the_start() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let db = c.image.path().join("db");
    let store = db.join("utxo-store");
    let name = dugite_lsm::list_snapshots(&store).remove(0);
    let meta = dugite_lsm::snapshot_metadata_path(&store, &name);
    let whole = std::fs::read(&meta).expect("read");
    std::fs::write(&meta, &whole[..5]).expect("write");
    let before = store_and_snapshots(&db);
    let msg = refused(&c);
    assert!(msg.contains(&meta.display().to_string()), "{msg}");
    assert_untouched(&before, &store_and_snapshots(&db), "store and snapshots");
    std::fs::write(&meta, &whole).expect("write");
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
}

/// One failed listing of the database folder, whichever it is, never costs the
/// store: the start is refused, or it goes on from the ledger snapshot. With an
/// empty list instead of the error it would begin at genesis and wipe the store.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_listing_of_the_database_folder_never_costs_the_store() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let (mut refusals, mut reads) = (0, 0);
    loop {
        let dir = tempfile::tempdir().expect("tempdir");
        copy_image(c.image.path(), dir.path());
        let db = dir.path().join("db");
        let before = all_but_the_volatile_log(&db);
        super::start_point::tests_failed_read::arm(&db, libc::EACCES, reads);
        let started = super::era_tag_tests::try_build_node(dir.path(), c.storage.clone());
        if super::start_point::tests_failed_read::disarm() {
            break;
        }
        match started {
            Ok(node) => {
                let tip = node.ledger_state.read().await.tip.point.clone();
                assert_ne!(tip, Point::Origin, "read {reads}");
            }
            Err(e) => {
                let msg = e.to_string();
                assert!(msg.contains(&db.display().to_string()), "{msg}");
                assert!(msg.contains("The UTxO store was not wiped"), "{msg}");
                assert_untouched(&before, &all_but_the_volatile_log(&db), "the database");
                refusals += 1;
            }
        }
        reads += 1;
    }
    assert!(
        refusals >= 2,
        "{refusals} of {reads} reads refuse the start"
    );
}

/// The same on a real folder that can be entered but not listed.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_database_folder_that_cannot_be_listed_refuses_the_start() {
    use std::os::unix::fs::PermissionsExt;
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let db = c.image.path().join("db");
    let before = all_but_the_volatile_log(&db);
    let mode = |m| std::fs::set_permissions(&db, std::fs::Permissions::from_mode(m));
    mode(0o300).expect("chmod");
    if std::fs::read_dir(&db).is_ok() {
        mode(0o755).expect("chmod back");
        assert!(
            std::env::var_os("CI").is_none(),
            "CI must not run this test as root: it would check nothing"
        );
        eprintln!(
            "NOT CHECKED: this user (root?) ignores directory permissions; \
             a_failed_listing_of_the_database_folder_never_costs_the_store covers the case"
        );
        return;
    }
    let started = super::era_tag_tests::try_build_node(c.image.path(), c.storage.clone());
    mode(0o755).expect("chmod back");
    assert!(started.is_err(), "Node::new must refuse to start");
    assert_untouched(&before, &all_but_the_volatile_log(&db), "the database");
}

/// A store folder that cannot be read refuses the start, also when every ledger
/// snapshot says (here: wrongly) that it carries its own UTxOs.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_store_folder_refuses_the_start_whatever_the_sidecar_says() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let db = c.image.path().join("db");
    let store = db.join("utxo-store");
    let file = super::start_point::ledger_snapshot_files(&db).remove(0);
    for backend in [
        dugite_ledger::SnapshotBackend::DugiteLsm,
        dugite_ledger::SnapshotBackend::DugiteMem,
    ] {
        let mut sidecar = dugite_ledger::SnapshotMeta::load(&file.path).expect("sidecar");
        sidecar.backend = backend.as_tag().into();
        sidecar.write_atomic(&file.path).expect("write");
        // The start reads the folder twice: before its first change, and again
        // when no other process can hold the store.
        for (os_error, after) in [(libc::EACCES, 0), (libc::EIO, 0), (libc::EIO, 1)] {
            let before = all_but_the_volatile_log(&db);
            super::start_point::tests_failed_read::arm(&store, os_error, after);
            let msg = refused(&c);
            assert!(msg.contains("Failed to open the UTxO store"), "{msg}");
            assert_untouched(&before, &all_but_the_volatile_log(&db), "the database");
        }
    }
}

/// Without a file handle left the advice is a higher limit, never to delete
/// anything: the database starts with one.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_that_cannot_be_read_for_want_of_a_file_handle_names_the_limit() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let db = c.image.path().join("db");
    for folder in [db.clone(), db.join("utxo-store")] {
        super::start_point::tests_failed_read::arm(&folder, libc::EMFILE, 0);
        let msg = refused(&c);
        assert!(msg.contains("ulimit -n"), "{msg}");
        assert!(msg.contains(&folder.display().to_string()), "{msg}");
        assert!(!msg.to_lowercase().contains("delete"), "{msg}");
    }
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
}

/// Leave the snapshot at `numbered` only as `ledger-snapshot.bin`.
fn keep_only_as_latest(db: &std::path::Path, numbered: &std::path::Path) {
    let latest = db.join(super::start_point::LATEST_SNAPSHOT);
    let sidecar = dugite_ledger::SnapshotMeta::sidecar_path;
    for (from, to) in [
        (sidecar(numbered), sidecar(&latest)),
        (numbered.to_path_buf(), latest),
    ] {
        // Renaming one link of a file over another one does nothing.
        if to.exists() {
            std::fs::remove_file(&to).expect("remove");
        }
        std::fs::rename(&from, &to).expect("rename");
        assert!(!from.exists(), "control: only the latest file is left");
    }
}

/// A `ledger-snapshot.bin` that is no copy of a numbered snapshot, but an older
/// one of its own, is a snapshot like any other: the start uses it, and it is
/// not set aside with the newer one that lost its pair.
#[tokio::test(flavor = "multi_thread")]
async fn an_older_latest_file_without_a_twin_is_a_snapshot_of_its_own() {
    let s = switch_image_with(6, 0, StoreAt::Unlabelled, Some(3)).await;
    let db = s.image.path().join("db");
    let files = super::start_point::ledger_snapshot_files(&db);
    assert_eq!(
        files.len(),
        2,
        "control: a newer LSM-form, an older mem one"
    );
    assert_eq!(files[1].slot, s.snapshot_tip.slot().map(|s| s.0));
    keep_only_as_latest(&db, &files[1].path);
    let node = build_node(s.image.path(), s.storage.clone());
    assert_eq!(node.ledger_state.read().await.tip.point, s.snapshot_tip);
    assert!(!files[0].path.exists(), "the newer one is set aside");
    assert!(files[1].path.exists(), "the older one has its name again");
    assert!(db.join(super::start_point::LATEST_SNAPSHOT).exists());
}

/// The only snapshot, beside the sidecar of another file, is deleted as any other: the
/// ledger is replayed from genesis, as cardano-node does with no snapshot left
/// (ouroboros-consensus 5.5.0.0, `LedgerDB/API.hs` L636-639).
#[tokio::test(flavor = "multi_thread")]
async fn the_only_snapshot_is_deleted_beside_a_foreign_sidecar() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let db = c.image.path().join("db");
    let file = super::start_point::ledger_snapshot_files(&db).remove(0);
    let mut foreign = dugite_ledger::SnapshotMeta::load(&file.path).expect("sidecar");
    foreign.state_checksum = "a5".repeat(32);
    foreign.write_atomic(&file.path).expect("write");
    let (logs, guard) = super::forge_clock_tests::capture_logs();
    let node = build_node(c.image.path(), c.storage.clone());
    drop(guard);
    assert_eq!(node.ledger_state.read().await.tip.point, Point::Origin);
    assert!(!file.path.exists());
    let warned = logs.lines_with("THE WHOLE CHAIN IS NOW REPLAYED FROM GENESIS");
    assert_eq!(warned.len(), 1, "{warned:?}");
    for part in ["WARN", "very long", "`dugite-node mithril-import`"] {
        assert!(warned[0].contains(part), "{warned:?}");
    }
    let name = file.path.file_name().unwrap().to_string_lossy().to_string();
    let deleted = logs.lines_with("is damaged, and is deleted");
    assert!(
        deleted.len() == 1 && deleted[0].contains(&name) && deleted[0].contains("expected a5a5"),
        "{deleted:?}"
    );
}

/// Its name may be that of a snapshot that is gone and has left its sidecar: the file
/// gets its own, and the start uses it.
#[tokio::test(flavor = "multi_thread")]
async fn a_latest_file_without_a_twin_does_not_get_a_foreign_sidecar() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let db = c.image.path().join("db");
    let file = super::start_point::ledger_snapshot_files(&db).remove(0);
    let mut foreign = dugite_ledger::SnapshotMeta::load(&file.path).expect("sidecar");
    keep_only_as_latest(&db, &file.path);
    foreign.state_checksum = "a5".repeat(32);
    foreign.write_atomic(&file.path).expect("write");
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
    let sidecar = dugite_ledger::SnapshotMeta::load(&file.path).expect("sidecar");
    assert!(sidecar.describes(&file.path).expect("read"));
}

/// Remove `ledger-snapshot.bin` and its sidecar.
fn remove_latest(db: &std::path::Path) {
    let latest = db.join(super::start_point::LATEST_SNAPSHOT);
    for gone in [dugite_ledger::SnapshotMeta::sidecar_path(&latest), latest] {
        std::fs::remove_file(gone).expect("remove");
    }
}

/// `ledger-snapshot.bin` alone and without a sidecar: the named file gets one made of its
/// content, and the start uses it.
#[tokio::test(flavor = "multi_thread")]
async fn a_latest_file_without_a_sidecar_is_named_with_one() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let db = c.image.path().join("db");
    let file = super::start_point::ledger_snapshot_files(&db).remove(0);
    let sidecar = dugite_ledger::SnapshotMeta::sidecar_path(&file.path);
    let saved = std::fs::read(&sidecar).expect("read");
    keep_only_as_latest(&db, &file.path);
    let latest = db.join(super::start_point::LATEST_SNAPSHOT);
    std::fs::remove_file(dugite_ledger::SnapshotMeta::sidecar_path(&latest)).expect("remove");
    super::start_point::adopt_standalone_latest(&db).expect("adopt");
    assert!(file.path.exists());
    assert!(std::fs::read(&sidecar).expect("read") == saved);
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
}

/// `ledger-snapshot.bin` is the named file already, which has no sidecar: it gets one.
#[tokio::test(flavor = "multi_thread")]
async fn a_half_named_latest_file_gets_its_sidecar() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let db = c.image.path().join("db");
    let file = super::start_point::ledger_snapshot_files(&db).remove(0);
    remove_latest(&db);
    let latest = db.join(super::start_point::LATEST_SNAPSHOT);
    std::fs::hard_link(&file.path, &latest).expect("link");
    let sidecar = dugite_ledger::SnapshotMeta::sidecar_path(&file.path);
    std::fs::remove_file(&sidecar).expect("remove");
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
    assert!(dugite_ledger::SnapshotMeta::load(&file.path).is_some());
}

/// A sidecar that cannot be written stops the start, whichever of the two needs it. Nothing
/// is wiped, and the next start goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_sidecar_that_cannot_be_written_stops_the_start() {
    for named_already in [false, true] {
        let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
        let db = c.image.path().join("db");
        let file = super::start_point::ledger_snapshot_files(&db).remove(0);
        let sidecar = dugite_ledger::SnapshotMeta::sidecar_path(&file.path);
        if named_already {
            remove_latest(&db);
            let latest = db.join(super::start_point::LATEST_SNAPSHOT);
            std::fs::hard_link(&file.path, latest).expect("link");
            std::fs::remove_file(&sidecar).expect("remove");
        } else {
            keep_only_as_latest(&db, &file.path);
        }
        // A folder where its temporary file goes: no user can write that.
        let mut staging = sidecar.into_os_string();
        staging.push(".tmp");
        let staging = std::path::PathBuf::from(staging);
        std::fs::create_dir(&staging).expect("mkdir");
        let before = store_and_snapshots(&db);
        let msg = refused(&c);
        assert!(msg.contains(&file.path.display().to_string()), "{msg}");
        assert_untouched(&before, &store_and_snapshots(&db), "store and snapshots");
        std::fs::remove_dir(&staging).expect("rmdir");
        let o = restart_and_replay(&c).await;
        assert_recovered(&c, &o);
    }
}

/// And one that keeps its UTxOs in the store and has no pair is set aside as
/// one, under both names.
#[tokio::test(flavor = "multi_thread")]
async fn a_latest_file_without_a_twin_and_without_a_pair_is_set_aside() {
    let c = crash_n_ahead(lsm(), 3, Variant::NoLsmSnapshot).await;
    let db = c.image.path().join("db");
    let file = super::start_point::ledger_snapshot_files(&db).remove(0);
    keep_only_as_latest(&db, &file.path);
    let node = build_node(c.image.path(), c.storage.clone());
    assert_eq!(node.ledger_state.read().await.tip.point, Point::Origin);
    assert!(!file.path.exists());
    assert!(!db.join(super::start_point::LATEST_SNAPSHOT).exists());
}

/// Put a folder in place of `file` while `check` runs: the file is there, and
/// reading it fails for every user.
fn while_unreadable<R>(file: &std::path::Path, check: impl FnOnce() -> R) -> R {
    let aside = tempfile::tempdir().expect("tempdir");
    let copy = aside.path().join("file");
    std::fs::rename(file, &copy).expect("move aside");
    std::fs::create_dir(file).expect("mkdir");
    let result = check();
    std::fs::remove_dir(file).expect("rmdir");
    std::fs::rename(&copy, file).expect("move back");
    result
}

/// The start is refused over an unreadable `file`, names it, and leaves the
/// database as it was.
fn assert_unreadable_refuses(c: &Crash, file: &std::path::Path) {
    let db = c.image.path().join("db");
    while_unreadable(file, || {
        let before = all_but_the_volatile_log(&db);
        let msg = refused(c);
        assert!(msg.contains(&file.display().to_string()), "{msg}");
        assert!(msg.contains("The UTxO store was not wiped"), "{msg}");
        assert_untouched(&before, &all_but_the_volatile_log(&db), "the database");
    });
}

/// A ledger snapshot, or its sidecar, that cannot be read is not a missing
/// one. Nothing older is taken for it, and the store is not wiped.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_ledger_snapshot_or_sidecar_refuses_the_start() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let db = c.image.path().join("db");
    let file = super::start_point::ledger_snapshot_files(&db).remove(0);
    let sidecar = dugite_ledger::SnapshotMeta::sidecar_path(&file.path);
    let latest = db.join(super::start_point::LATEST_SNAPSHOT);
    assert_unreadable_refuses(&c, &sidecar);
    // The folder in its place is not the file `ledger-snapshot.bin` links to.
    for alias in [
        dugite_ledger::SnapshotMeta::sidecar_path(&latest),
        latest.clone(),
    ] {
        std::fs::remove_file(alias).expect("remove the alias");
    }
    assert_unreadable_refuses(&c, &file.path);
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
}

/// Without a tip in the sidecar (v2.8.0 wrote none) and without a store snapshot the tip is
/// read from the ledger snapshot itself. When that read fails the start is refused as well.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_ledger_snapshot_without_a_recorded_tip_refuses_the_start() {
    let c = crash_n_ahead(lsm(), 3, Variant::NoLsmSnapshot).await;
    let db = c.image.path().join("db");
    let file = super::start_point::ledger_snapshot_files(&db).remove(0);
    let latest = db.join(super::start_point::LATEST_SNAPSHOT);
    for gone in [dugite_ledger::SnapshotMeta::sidecar_path(&latest), latest] {
        std::fs::remove_file(gone).expect("remove");
    }
    let mut sidecar = dugite_ledger::SnapshotMeta::load(&file.path).expect("sidecar");
    sidecar.tip_hash = None;
    sidecar.write_atomic(&file.path).expect("write");
    assert_unreadable_refuses(&c, &file.path);
}

/// The same when the only snapshot is `ledger-snapshot.bin`, as after an import.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_latest_file_refuses_the_start() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let db = c.image.path().join("db");
    let file = super::start_point::ledger_snapshot_files(&db).remove(0);
    keep_only_as_latest(&db, &file.path);
    let latest = db.join(super::start_point::LATEST_SNAPSHOT);
    let sidecar = dugite_ledger::SnapshotMeta::sidecar_path(&latest);
    assert_unreadable_refuses(&c, &sidecar);
    std::fs::remove_file(&sidecar).expect("remove");
    assert_unreadable_refuses(&c, &latest);
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
}

/// Whether a snapshot's tip is on the chain is looked up in the ImmutableDB. A
/// lookup that fails passes none over.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_lookup_of_a_snapshots_tip_refuses_the_start() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let db = c.image.path().join("db");
    let immutable = db.join("immutable");
    let before = all_but_the_volatile_log(&db);
    for (os_error, handles) in [(libc::EIO, false), (libc::EMFILE, true)] {
        super::start_point::tests_failed_read::arm(&immutable, os_error, 0);
        let msg = refused(&c);
        assert!(msg.contains(&immutable.display().to_string()), "{msg}");
        assert!(msg.contains("no ledger snapshot was set aside"), "{msg}");
        assert_eq!(msg.contains("ulimit -n"), handles, "{msg}");
        assert_untouched(&before, &all_but_the_volatile_log(&db), "the database");
    }
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
}

/// A `ledger-snapshot.bin` of another version is set aside when it is read. A
/// refusal after that does not say that none was.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_after_a_snapshot_was_set_aside_does_not_deny_it() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let db = c.image.path().join("db");
    let latest = db.join(super::start_point::LATEST_SNAPSHOT);
    std::fs::remove_file(dugite_ledger::SnapshotMeta::sidecar_path(&latest)).expect("remove");
    std::fs::remove_file(&latest).expect("remove");
    let mut old = b"DUGT\x01".to_vec();
    old.extend_from_slice(&[0; 64]);
    std::fs::write(&latest, old).expect("write");
    super::start_point::tests_failed_read::arm(&db.join("immutable"), libc::EIO, 0);
    let msg = refused(&c);
    assert!(!latest.exists(), "control: set aside");
    assert!(msg.contains("The UTxO store was not wiped"), "{msg}");
    assert!(!msg.contains("set aside"), "{msg}");
}

/// A `ledger-snapshot.bin` that cannot be given its numbered name is no reason
/// to begin at genesis. The rename the message asks for works.
#[tokio::test(flavor = "multi_thread")]
async fn a_latest_file_that_cannot_be_named_refuses_the_start() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let db = c.image.path().join("db");
    let file = super::start_point::ledger_snapshot_files(&db).remove(0);
    keep_only_as_latest(&db, &file.path);
    let before = all_but_the_volatile_log(&db);
    super::start_point::tests_failed_read::arm(&file.path, libc::EPERM, 0);
    let msg = refused(&c);
    let latest = db.join(super::start_point::LATEST_SNAPSHOT);
    for path in [&latest, &file.path] {
        assert!(msg.contains(&path.display().to_string()), "{msg}");
    }
    assert_untouched(&before, &all_but_the_volatile_log(&db), "the database");
    let sidecar = dugite_ledger::SnapshotMeta::sidecar_path;
    std::fs::rename(sidecar(&latest), sidecar(&file.path)).expect("rename");
    std::fs::rename(&latest, &file.path).expect("rename");
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
}

/// With the store gone, the snapshots that need it are set aside. Which ones do is
/// read first: when one read fails, all of them stay.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_read_sets_no_snapshot_aside_when_the_store_is_gone() {
    let s = switch_image_with(6, 0, StoreAt::Unlabelled, Some(3)).await;
    let db = s.image.path().join("db");
    std::fs::remove_dir_all(db.join("utxo-store")).expect("remove the store");
    let files = super::start_point::ledger_snapshot_files(&db);
    assert_eq!(
        files.len(),
        2,
        "control: a newer LSM-form, an older mem one"
    );
    let sidecar = dugite_ledger::SnapshotMeta::sidecar_path(&files[1].path);
    for unreadable in [&sidecar, &files[1].path] {
        while_unreadable(unreadable, || {
            let before = all_but_the_volatile_log(&db);
            let msg = super::era_tag_tests::try_build_node(s.image.path(), s.storage.clone())
                .err()
                .expect("Node::new must refuse to start")
                .to_string();
            assert!(msg.contains(&unreadable.display().to_string()), "{msg}");
            assert_untouched(&before, &all_but_the_volatile_log(&db), "the database");
        });
    }
    let node = build_node(s.image.path(), s.storage.clone());
    assert_eq!(node.ledger_state.read().await.tip.point, s.snapshot_tip);
}

/// The ledger state of a Mithril import that cannot be listed is not taken for
/// none.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_haskell_ledger_folder_refuses_the_start() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let db = c.image.path().join("db");
    let import = db.join("haskell-ledger");
    // Later than the node's own ledger snapshots, or it would not be looked at.
    let files = import.join(u64::MAX.to_string());
    std::fs::create_dir_all(&files).expect("mkdir");
    let before = all_but_the_volatile_log(&db);
    super::start_point::tests_failed_read::arm(&import, libc::EIO, 0);
    let msg = refused(&c);
    assert!(msg.contains(&import.display().to_string()), "{msg}");
    // A file of it that cannot be read.
    std::fs::create_dir(files.join("state")).expect("mkdir");
    let msg = refused(&c);
    assert!(msg.contains("reading state file"), "{msg}");
    std::fs::remove_dir(files.join("state")).expect("rmdir");
    assert_untouched(&before, &all_but_the_volatile_log(&db), "the database");
    // One that is not there is no reason to stop.
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
}

/// Without its list of ledger snapshots the pruner would take every store
/// snapshot for one that pairs with nothing.
#[tokio::test(flavor = "multi_thread")]
async fn the_pruner_deletes_nothing_when_it_cannot_list_the_folder() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let db = c.image.path().join("db");
    let slot = super::start_point::ledger_snapshot_files(&db)[0]
        .slot
        .expect("slot");
    // It keeps none but the newest ledger snapshot and its store snapshot.
    let keep = super::start_point::Keep {
        floor: slot + 1,
        older: vec![],
    };
    let before = store_and_snapshots(&db);
    super::start_point::tests_failed_read::arm(&db, libc::EIO, 0);
    super::start_point::prune_snapshots(&db, Some(&keep), 1);
    assert!(!super::start_point::tests_failed_read::disarm(), "control");
    assert_eq!(store_and_snapshots(&db), before);
}

/// A store that cannot be created refuses the start of a new node too. It does
/// not go on with the UTxO set in memory.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_store_that_does_not_open_is_not_replaced_by_memory() {
    let s = switch_image(4, 0, StoreAt::Missing).await;
    let db = s.image.path().join("db");
    // A dangling link: nothing to read, and no folder can be made in its place.
    std::os::unix::fs::symlink(db.join("no/such/folder"), db.join("utxo-store")).expect("link");
    let msg = super::era_tag_tests::try_build_node(s.image.path(), s.storage.clone())
        .err()
        .expect("Node::new must refuse to start")
        .to_string();
    assert!(msg.contains("Failed to open the UTxO store"), "{msg}");
    assert!(msg.contains("in memory"), "{msg}");
    std::fs::remove_file(db.join("utxo-store")).expect("remove the link");
    let node = build_node(s.image.path(), s.storage.clone());
    assert_eq!(node.ledger_state.read().await.tip.point, s.snapshot_tip);
    assert!(node.ledger_state.read().await.utxo.utxo_set.has_store());
}

/// No file handle left is a failed read too, and the remedy is the limit.
#[test]
fn an_unreadable_label_for_want_of_a_file_handle_names_the_limit() {
    let e = dugite_ledger::state::UnreadableStoreSnapshot {
        path: "snapshots/slot-1/metadata.bin".into(),
        error: "Too many open files".to_string(),
        out_of_file_handles: true,
        damaged: false,
    };
    let msg = super::Node::unreadable_store_snapshot_error(&e, false).to_string();
    assert!(msg.contains("ulimit -n"), "{msg}");
    assert!(msg.contains("slot-1"), "{msg}");
}

fn refused(c: &Crash) -> String {
    super::era_tag_tests::try_build_node(c.image.path(), c.storage.clone())
        .err()
        .expect("Node::new must refuse to start")
        .to_string()
}

/// A snapshot without a sidecar was not saved to the end, whatever its form: it is passed
/// over and kept. (cardano-node: `MetadataFileDoesNotExist`, ouroboros-consensus 5.5.0.0
/// `LedgerDB/API.hs` L618-620.)
#[tokio::test(flavor = "multi_thread")]
async fn a_mem_snapshot_without_a_sidecar_is_passed_over_and_kept() {
    let s = switch_image(4, 0, StoreAt::Tip).await;
    let db = s.image.path().join("db");
    let files = super::start_point::ledger_snapshot_files(&db);
    assert!(!files.is_empty(), "control");
    for file in &files {
        std::fs::remove_file(dugite_ledger::SnapshotMeta::sidecar_path(&file.path))
            .expect("remove sidecar");
    }
    remove_latest(&db);
    let node = build_node(s.image.path(), s.storage.clone());
    assert_eq!(node.ledger_state.read().await.tip.point, Point::Origin);
    for file in &files {
        assert!(file.path.exists(), "{}", file.path.display());
    }
}

// ── Every regular way to a save has a paired store ──────────────────────────

/// The store snapshot saved at `tip` exists in the database at `db`.
fn has_pair_at(db: &std::path::Path, tip: &Point) -> bool {
    let slot = tip.slot().expect("not at Origin").0;
    let label = dugite_ledger::state::utxo_store_snapshot_label(
        &db.join("utxo-store"),
        &dugite_ledger::state::utxo_store_snapshot_name(slot),
    );
    label.expect("readable") == Some(dugite_ledger::state::utxo_snapshot_label(tip))
}

/// A node on a new database starts from genesis with a paired store, and a
/// save works before and after the first block.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_from_genesis_saves_with_a_pair() {
    let mut h = Harness::new_with(PV, 2, lsm()).await;
    let db = h.dir.path().join("db");
    assert_eq!(h.ledger_tip_point().await, Point::Origin);
    assert!(store_paired(&h.node).await);
    {
        let mut ls = h.node.ledger_state.write().await;
        super::epoch::save_snapshot_files(&mut ls, &db).expect("a save at genesis");
    }
    let tip = h.bootstrap(Era::Conway, PV).await;
    assert!(store_paired(&h.node).await);
    h.node.save_ledger_snapshot().await;
    assert!(has_pair_at(&db, &Point::Specific(SlotNo(tip.0), tip.1)));
}

/// The save at the end of the startup replay: after a restore of the pair,
/// after an in-memory snapshot replaced a store (a conversion), after one
/// without a store (an import), and after a killed drain.
#[tokio::test(flavor = "multi_thread")]
async fn the_save_after_the_startup_replay_has_a_pair() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
    assert!(has_pair_at(&c.image.path().join("db"), &c.final_tip));

    for store_at in [StoreAt::Tip, StoreAt::Missing, StoreAt::PartialDrain] {
        let s = switch_image(4, 0, store_at).await;
        let db = s.image.path().join("db");
        assert!(!has_pair_at(&db, &s.final_tip), "control: {store_at:?}");
        let c = Crash {
            image: s.image,
            hashes: vec![],
            final_tip: s.final_tip,
            live_utxo: s.live_utxo,
            storage: s.storage,
        };
        let o = restart_and_replay(&c).await;
        assert_recovered(&c, &o);
        assert!(has_pair_at(&db, &c.final_tip), "{store_at:?}");
    }
}

/// The save after a rollback that went back to a snapshot.
#[tokio::test(flavor = "multi_thread")]
async fn a_save_after_a_rollback_to_a_snapshot_has_a_pair() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let mut node = build_node(c.image.path(), c.storage.clone());
    let at_start = node.ledger_state.read().await.tip.point.clone();
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    node.replay_ledger_from_storage(shutdown_rx).await;
    let slot = at_start.slot().expect("control: not genesis").0;
    let adopted = node.adopt_paired_snapshot(slot).await;
    assert!(matches!(
        adopted,
        super::sync::PairedSnapshot::Adopted { .. }
    ));
    assert_eq!(node.ledger_state.read().await.tip.point, at_start);
    let db = c.image.path().join("db");
    let mut ls = node.ledger_state.write().await;
    super::epoch::save_snapshot_files(&mut ls, &db).expect("save");
    assert!(has_pair_at(&db, &at_start));
}

/// A store that is not known to be at the ledger tip is not saved, and no
/// ledger file is written without its pair. The refusal does not stop the
/// node, so it cannot make it stop at every start.
#[tokio::test(flavor = "multi_thread")]
async fn a_save_with_an_unpaired_store_writes_nothing_and_does_not_halt() {
    let mut h = Harness::new_with(PV, 2, lsm()).await;
    let tip = h.bootstrap(Era::Conway, PV).await;
    let db = h.dir.path().join("db");
    let paired = |yes| {
        let ledger = h.node.ledger_state.clone();
        async move { ledger.write().await.utxo.utxo_set.set_store_paired(yes) }
    };
    paired(false).await;
    h.node.save_ledger_snapshot().await;
    {
        let mut ls = h.node.ledger_state.write().await;
        super::epoch::save_snapshot_files(&mut ls, &db).expect_err("refused");
    }
    assert!(super::start_point::ledger_snapshot_files(&db).is_empty());
    assert!(!db.join(super::start_point::LATEST_SNAPSHOT).exists());
    assert!(h.node.ledger_halted().is_none(), "the node goes on");
    // Control: the same save with the store paired.
    paired(true).await;
    h.node.save_ledger_snapshot().await;
    assert!(!super::start_point::ledger_snapshot_files(&db).is_empty());
    extend(&mut h, tip.0 + 1, 2, tip.1).await;
}

pub(super) async fn store_paired(node: &crate::node::Node) -> bool {
    node.ledger_state
        .read()
        .await
        .utxo
        .utxo_set
        .store_is_paired()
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
        super::era_tag_tests::wire_block_no(block_no),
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
        flush_store(&h.node).await;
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
/// so the node refuses to start rather than run on an empty one. A file in the
/// place of the store cannot say whether the snapshot has its pair either.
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
        err.to_string().contains("The store was not changed")
            && err.to_string().contains(&store.display().to_string()),
        "{err}"
    );
}

// ── An in-memory snapshot converted under the LSM backend (#1285) ───────────
//
// A `dugite-mem` ledger snapshot carries its whole UTxO set inline and the
// node drains it into the LSM store on start. Whatever the store held before
// must not survive that: it is the set at some other slot, and an output in it
// that the snapshot's set lacks would be a phantom the node accepts spends of.
// Haskell never reads another run's live tables: the V2 LedgerDB loader takes
// the tables from the snapshot being loaded. These tests build real database
// images and restart the real `Node::new` over them.

/// What the LSM store holds when the node restarts over the mem snapshot.
#[derive(Clone, Copy, PartialEq, Debug)]
enum StoreAt {
    /// The tip, after every block (the store is AHEAD of the snapshot: B < A).
    Tip,
    /// After block 1 (the store is BEHIND the snapshot: B > A).
    Behind,
    /// The same slot as the snapshot (the positive control).
    SnapshotSlot,
    /// A drain that crashed part-way, over what a genesis replay then wrote.
    PartialDrain,
    /// A wipe that crashed after moving the store aside, half-deleted.
    CrashedWipe,
    /// No `utxo-store` directory at all.
    Missing,
    /// A store directory that holds entries and no labelled snapshot.
    Unlabelled,
}

struct SwitchImage {
    image: tempfile::TempDir,
    final_tip: Point,
    /// The tip of the in-memory snapshot the node can start from.
    snapshot_tip: Point,
    live_utxo: Vec<(TransactionInput, TransactionOutput)>,
    storage: dugite_storage::StorageConfig,
    phantom: TransactionInput,
}

/// How many UTxOs the snapshot's inline set holds besides the spend chain's.
const EXTRAS: u8 = 8;

fn extra_input(i: u8) -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([0x60 + i; 32]),
        index: 0,
    }
}

/// Re-save every ledger snapshot file under `db` as an in-memory snapshot
/// that carries `utxos` inline, as `mithril-import` writes one.
fn rewrite_snapshots_as_mem(
    db: &std::path::Path,
    utxos: &[(TransactionInput, TransactionOutput)],
    keep_newest_lsm: bool,
) {
    let mut paths: Vec<std::path::PathBuf> = super::start_point::ledger_snapshot_files(db)
        .into_iter()
        .map(|f| f.path)
        .collect();
    if keep_newest_lsm {
        // The newest file, and `ledger-snapshot.bin` that links to it, stay in
        // the LSM form.
        paths.remove(0);
    } else {
        let latest = db.join(super::start_point::LATEST_SNAPSHOT);
        if latest.exists() {
            paths.push(latest);
        }
    }
    assert!(!paths.is_empty(), "a ledger snapshot to convert");
    for path in paths {
        let mut state = dugite_ledger::LedgerState::load_snapshot(&path).expect("load snapshot");
        assert!(state.utxo.utxo_set.is_empty(), "control: an LSM-form file");
        for (i, o) in utxos {
            state.utxo.utxo_set.insert(i.clone(), o.clone());
        }
        // Remove the file first: `save_snapshot` renames over it, and a
        // hard-linked `latest` must not keep the old form alive.
        std::fs::remove_file(&path).expect("remove");
        state.save_snapshot(&path).expect("save as mem");
        let meta = dugite_ledger::SnapshotMeta::load(&path).expect("sidecar");
        assert_eq!(meta.backend, "dugite-mem", "control: a mem snapshot");
    }
}

/// Chain of `n` spends. The ledger snapshot is taken after block `snap_after`
/// and converted to an in-memory snapshot carrying the UTxO set at that tip.
/// The store ends up as `store_at` says, plus one phantom output no block ever
/// created.
async fn switch_image(n: usize, snap_after: usize, store_at: StoreAt) -> SwitchImage {
    switch_image_with(n, snap_after, store_at, None).await
}

/// [`switch_image`], with a second ledger snapshot in the LSM form taken after
/// block `newer_lsm_after` (later than the in-memory one), left as it is.
async fn switch_image_with(
    n: usize,
    snap_after: usize,
    store_at: StoreAt,
    newer_lsm_after: Option<usize>,
) -> SwitchImage {
    crate::node::era_tag_tests::retain_volatile_blocks(2);
    let storage = lsm();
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
        for i in 0..EXTRAS {
            ls.utxo
                .utxo_set
                .insert(extra_input(i), out(&sk, 1_000_000 + i as u64));
        }
    }
    let store_dir = h.dir.path().join("db").join("utxo-store");
    let behind = tempfile::tempdir().expect("tempdir");
    let mut snapshot_set = Vec::new();
    let mut snapshot_tip = Point::Origin;
    let mut coin = 100_000_000u64;
    for i in 0..=n {
        if i > 0 {
            let tx = spend(&sk, input.clone(), coin);
            coin -= 400_000;
            input = TransactionInput {
                transaction_id: tx.hash,
                index: 0,
            };
            block_no += 1;
            tip = deliver_tx(&mut h, tip, block_no, tx).await;
        }
        if i == snap_after {
            snapshot_set = sorted_utxo(&h.node).await;
            snapshot_tip = Point::Specific(SlotNo(tip.0), tip.1);
            h.node.save_ledger_snapshot().await;
        }
        if newer_lsm_after == Some(i) {
            assert!(i > snap_after, "control: the LSM snapshot is the newer one");
            h.node.save_ledger_snapshot().await;
        }
        if i == 1 {
            // A coherent copy of the store as it is after block 1.
            h.node
                .ledger_state
                .write()
                .await
                .save_utxo_snapshot()
                .expect("flush store");
            copy_image(&store_dir, behind.path());
        }
    }
    let live_utxo = sorted_utxo(&h.node).await;
    flush_store(&h.node).await;
    {
        let mut db = h.node.chain_db.write().await;
        db.persist().expect("persist ImmutableDB");
        db.sync_volatile_wal().expect("sync VolatileDB WAL");
    }
    let image = tempfile::tempdir().expect("tempdir");
    copy_image(h.dir.path(), image.path());
    let final_tip = Point::Specific(SlotNo(tip.0), tip.1);
    drop(h);

    let db = image.path().join("db");
    rewrite_snapshots_as_mem(&db, &snapshot_set, newer_lsm_after.is_some());

    // The store the restart finds.
    let store_dir = db.join("utxo-store");
    let phantom = TransactionInput {
        transaction_id: Hash32::from_bytes([0x7f; 32]),
        index: 9,
    };
    match store_at {
        StoreAt::Tip | StoreAt::CrashedWipe | StoreAt::Missing | StoreAt::Unlabelled => {
            // The store of another run keeps no snapshot at this ledger's tip
            // (with one, the open would restore the store from it and mask
            // the layering).
            let store = dugite_ledger::utxo_store::UtxoStore::open(&store_dir).expect("open");
            for name in store.list_snapshots() {
                store.delete_snapshot(&name).expect("delete snapshot");
            }
            assert!(store.list_snapshots().is_empty(), "control: unlabelled");
        }
        StoreAt::Behind => {
            std::fs::remove_dir_all(&store_dir).expect("remove store");
            std::fs::create_dir_all(&store_dir).expect("mkdir");
            copy_image(behind.path(), &store_dir);
        }
        StoreAt::SnapshotSlot | StoreAt::PartialDrain => {
            std::fs::remove_dir_all(&store_dir).expect("remove store");
            let mut store = dugite_ledger::utxo_store::UtxoStore::open(&store_dir).expect("open");
            let take = if store_at == StoreAt::PartialDrain {
                3
            } else {
                snapshot_set.len()
            };
            for (i, o) in snapshot_set.iter().take(take) {
                store.insert(i.clone(), o.clone());
            }
            store.flush().expect("flush");
        }
    }
    if store_at != StoreAt::SnapshotSlot {
        let mut store = dugite_ledger::utxo_store::UtxoStore::open(&store_dir).expect("open");
        store.insert(phantom.clone(), out(&sk, 777_000_000));
        store.flush().expect("flush");
    }
    // Control: the store the node will find is not empty, and its stale
    // content really differs from the snapshot's set (a phantom to find).
    {
        let store = dugite_ledger::utxo_store::UtxoStore::open(&store_dir).expect("open");
        assert!(store.holds_entries(), "control: a populated store");
        assert_eq!(
            store.contains(&phantom),
            store_at != StoreAt::SnapshotSlot,
            "control: the phantom is where it should be"
        );
    }
    assert!(
        !snapshot_set.iter().any(|(i, _)| *i == phantom),
        "control: the snapshot never held the phantom"
    );
    if store_at == StoreAt::CrashedWipe {
        // The state a crash part-way through deleting the store leaves: the
        // store moved aside, its labelled snapshots gone, the rest still there.
        let tomb = db.join(super::start_point::WIPE_TOMBSTONE);
        std::fs::rename(&store_dir, &tomb).expect("move aside");
        let _ = std::fs::remove_dir_all(tomb.join("snapshots"));
        assert!(
            !store_dir.exists() && tomb.is_dir(),
            "control: half-deleted"
        );
    }
    if store_at == StoreAt::Missing {
        std::fs::remove_dir_all(&store_dir).expect("remove store");
        assert!(!store_dir.exists(), "control: no store directory");
    }
    SwitchImage {
        image,
        final_tip,
        snapshot_tip,
        live_utxo,
        storage,
        phantom,
    }
}

/// Restart over the image (real `Node::new`, then the startup replay) and
/// require exactly the live UTxO set at the tip: no phantom, nothing lost.
async fn assert_restart_converges(s: &SwitchImage) {
    let c = Crash {
        image: tempfile::tempdir().expect("tempdir"),
        hashes: vec![],
        final_tip: s.final_tip.clone(),
        live_utxo: s.live_utxo.clone(),
        storage: s.storage.clone(),
    };
    copy_image(s.image.path(), c.image.path());
    let o = restart_and_replay(&c).await;
    assert_eq!(
        o.tip, c.final_tip,
        "the ledger must reach the pre-switch tip"
    );
    assert!(
        o.utxo_matches,
        "the UTxO set after the restart must be exactly the live set"
    );
    assert!(
        !c.image
            .path()
            .join("db")
            .join(super::start_point::WIPE_TOMBSTONE)
            .exists(),
        "no wipe tombstone is left behind"
    );
    // `utxo_matches` compares against the live set, which never held the
    // phantom: equality means the phantom did not survive the conversion.
    assert!(
        !s.live_utxo.iter().any(|(i, _)| *i == s.phantom),
        "control: the live set has no phantom"
    );
}

/// Store AHEAD of the snapshot (B < A).
#[tokio::test(flavor = "multi_thread")]
async fn mem_snapshot_behind_an_lsm_store_rebuilds_the_store() {
    let s = switch_image(4, 0, StoreAt::Tip).await;
    assert_restart_converges(&s).await;
}

/// Store BEHIND the snapshot (B > A).
#[tokio::test(flavor = "multi_thread")]
async fn mem_snapshot_ahead_of_an_lsm_store_rebuilds_the_store() {
    let s = switch_image(6, 3, StoreAt::Behind).await;
    assert_restart_converges(&s).await;
}

/// A drain that crashed part-way: the restart finishes it from the snapshot.
#[tokio::test(flavor = "multi_thread")]
async fn a_crashed_drain_is_redone_from_the_snapshot() {
    let s = switch_image(4, 0, StoreAt::PartialDrain).await;
    assert_restart_converges(&s).await;
}

/// Positive control: the store and the snapshot agree.
#[tokio::test(flavor = "multi_thread")]
async fn mem_snapshot_over_a_store_that_agrees_converges() {
    let s = switch_image(4, 0, StoreAt::SnapshotSlot).await;
    assert_restart_converges(&s).await;
}

/// A wipe that crashed half-way: the store was moved aside and half deleted.
/// The restart deletes the leftover and rebuilds from the snapshot.
#[tokio::test(flavor = "multi_thread")]
async fn a_half_deleted_store_from_a_crashed_wipe_is_not_used() {
    let s = switch_image(4, 0, StoreAt::CrashedWipe).await;
    assert_restart_converges(&s).await;
}

/// If the stale store cannot be wiped, the node does not start: layering the
/// snapshot over it would invent outputs. The wipe is blocked here by a
/// leftover tombstone that cannot be deleted (a read-only directory).
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn an_unwipeable_stale_store_stops_the_node() {
    use std::os::unix::fs::PermissionsExt;
    let s = switch_image(4, 0, StoreAt::Tip).await;
    let locked = s
        .image
        .path()
        .join("db")
        .join(super::start_point::WIPE_TOMBSTONE)
        .join("locked");
    std::fs::create_dir_all(&locked).expect("mkdir");
    std::fs::write(locked.join("f"), b"x").expect("write");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).expect("chmod");
    // chmod does not stop root: skip where the directory is still writable.
    if std::fs::write(locked.join("probe"), b"x").is_ok() {
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).ok();
        assert!(
            std::env::var_os("CI").is_none(),
            "CI must not run this test as root: it would check nothing"
        );
        eprintln!("skipped: running as a user that ignores directory permissions");
        return;
    }
    let r = super::era_tag_tests::try_build_node(s.image.path(), s.storage.clone());
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).expect("chmod back");
    let err = r.err().expect("Node::new must refuse to start");
    assert!(
        err.to_string()
            .contains("Failed to wipe the stale UTxO store"),
        "{err}"
    );
}

// ── A missing UTxO store ────────────────────────────────────────────────────
//
// With no `utxo-store` directory an LSM-form ledger snapshot has nothing to
// pair with. Whether the directory was deleted or a crash hit the wipe between
// moving the store aside and creating the new one, the node must start by
// itself from a snapshot that carries its own UTxOs, else from genesis. It
// must neither halt on the empty store nor throw away such a snapshot.

/// The ledger snapshot files in `db` that keep their UTxOs in the store.
fn lsm_form_snapshots(db: &std::path::Path) -> Vec<std::path::PathBuf> {
    super::start_point::ledger_snapshot_files(db)
        .into_iter()
        .map(|f| f.path)
        .filter(|p| {
            !dugite_ledger::SnapshotMeta::load(p)
                .is_some_and(|m| m.backend == dugite_ledger::SnapshotBackend::DugiteMem.as_tag())
        })
        .collect()
}

/// Real `Node::new` over a copy of `image`: the ledger tip it starts at, and
/// whether it started with LSM-form snapshots left on disk.
async fn start_over(
    image: &std::path::Path,
    storage: &dugite_storage::StorageConfig,
) -> (Point, Vec<std::path::PathBuf>, bool) {
    let dir = tempfile::tempdir().expect("tempdir");
    copy_image(image, dir.path());
    let node = build_node(dir.path(), storage.clone());
    let ls = node.ledger_state.read().await;
    let tip = ls.tip.point.clone();
    let tomb = dir
        .path()
        .join("db")
        .join(super::start_point::WIPE_TOMBSTONE);
    (
        tip,
        lsm_form_snapshots(&dir.path().join("db")),
        tomb.exists(),
    )
}

/// A snapshot that carries its own UTxOs is the start point; the store is
/// rebuilt from it and the node ends at the chain tip with the live set.
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_store_starts_from_a_mem_snapshot() {
    let s = switch_image(4, 0, StoreAt::Missing).await;
    let (tip, lsm, _) = start_over(s.image.path(), &s.storage).await;
    assert_eq!(tip, s.snapshot_tip, "the mem snapshot, not genesis");
    assert!(lsm.is_empty(), "control: no LSM-form snapshot in the image");
    assert_restart_converges(&s).await;
}

/// An LSM-form snapshot alone: nothing to pair with, so it is set aside and
/// the node starts from genesis instead of refusing to start.
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_store_under_an_lsm_snapshot_starts_from_genesis() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let db = c.image.path().join("db");
    std::fs::remove_dir_all(db.join("utxo-store")).expect("remove store");
    assert!(
        !lsm_form_snapshots(&db).is_empty(),
        "control: an LSM-form snapshot is on disk"
    );
    let (tip, lsm_left, _) = start_over(c.image.path(), &c.storage).await;
    assert_eq!(tip, Point::Origin, "the ledger starts from genesis");
    assert!(lsm_left.is_empty(), "the LSM-form snapshots are set aside");
}

/// A newer LSM-form snapshot beside an older in-memory one: the in-memory one
/// is used, not genesis.
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_store_falls_back_past_an_lsm_snapshot_to_a_mem_snapshot() {
    let s = switch_image_with(6, 0, StoreAt::Missing, Some(3)).await;
    let db = s.image.path().join("db");
    assert_eq!(lsm_form_snapshots(&db).len(), 1, "control: one LSM-form");
    assert_eq!(
        super::start_point::ledger_snapshot_files(&db).len(),
        2,
        "control: and one in-memory snapshot"
    );
    let (tip, lsm_left, _) = start_over(s.image.path(), &s.storage).await;
    assert_eq!(tip, s.snapshot_tip, "the older mem snapshot, not genesis");
    assert!(lsm_left.is_empty(), "the LSM-form snapshot is set aside");
    assert_restart_converges(&s).await;
}

/// Starts on the same database, one after another: the first sets the
/// LSM-form snapshots aside; neither the alias `ledger-snapshot.bin` nor a
/// store that is still empty (or holds one entry) may bring them back on a
/// later start. Each start must come up, at genesis.
#[tokio::test(flavor = "multi_thread")]
async fn a_removed_store_is_not_brought_back_by_the_latest_alias_on_later_starts() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let db = c.image.path().join("db");
    let latest = db.join(super::start_point::LATEST_SNAPSHOT);
    assert!(latest.exists(), "control: the alias is on disk");
    std::fs::remove_dir_all(db.join("utxo-store")).expect("remove store");

    // Each start runs on a copy of the database the previous one left.
    let mut current = db.clone();
    let mut keep = Vec::new();
    for start in 1..=3 {
        if start == 3 {
            // A store holding one entry, as a half-finished rebuild leaves.
            let mut store = dugite_ledger::utxo_store::UtxoStore::open(current.join("utxo-store"))
                .expect("open");
            store.insert(key_input(), out(&key(), 5_000_000));
            store.flush().expect("flush");
        }
        let next = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(next.path().join("db")).expect("mkdir");
        copy_image(&current, &next.path().join("db"));
        // The harness keeps genesis files beside `db`.
        for entry in std::fs::read_dir(c.image.path()).expect("read dir") {
            let entry = entry.expect("entry");
            if entry.file_name() != "db" && entry.file_type().expect("type").is_file() {
                std::fs::copy(entry.path(), next.path().join(entry.file_name())).expect("copy");
            }
        }
        let node = build_node(next.path(), c.storage.clone());
        assert_eq!(
            node.ledger_state.read().await.tip.point,
            Point::Origin,
            "start {start}: genesis, never an LSM snapshot over a store that disagrees"
        );
        // The third start opens the store that this node has.
        super::era_tag_tests::close_node(node).await;
        let ndb = next.path().join("db");
        assert!(
            !ndb.join(super::start_point::LATEST_SNAPSHOT).exists()
                && lsm_form_snapshots(&ndb).is_empty(),
            "start {start}: nothing LSM-form can be adopted"
        );
        current = ndb;
        keep.push(next);
    }
}

fn key_input() -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([0x71; 32]),
        index: 0,
    }
}

/// An existing but empty store directory (`rm -rf utxo-store/*`, a fresh
/// volume mounted over it, a crash after `create_dir_all`) is a missing store.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_store_directory_under_an_lsm_snapshot_starts_from_genesis() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let store = c.image.path().join("db").join("utxo-store");
    std::fs::remove_dir_all(&store).expect("remove store");
    std::fs::create_dir_all(&store).expect("empty dir");
    let node = build_node(c.image.path(), c.storage.clone());
    assert_eq!(node.ledger_state.read().await.tip.point, Point::Origin);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_empty_store_directory_falls_back_to_a_mem_snapshot() {
    let s = switch_image_with(6, 0, StoreAt::Missing, Some(3)).await;
    std::fs::create_dir_all(s.image.path().join("db").join("utxo-store")).expect("empty dir");
    let (tip, lsm_left, _) = start_over(s.image.path(), &s.storage).await;
    assert_eq!(tip, s.snapshot_tip, "the mem snapshot, not genesis");
    assert!(lsm_left.is_empty());
}

/// A store that was opened (it has its schema marker) but holds nothing, under
/// an LSM snapshot: it has no pair either, and the ledger starts from genesis.
#[tokio::test(flavor = "multi_thread")]
async fn an_opened_but_empty_store_under_an_lsm_snapshot_starts_from_genesis() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let store = c.image.path().join("db").join("utxo-store");
    std::fs::remove_dir_all(&store).expect("remove store");
    drop(dugite_ledger::utxo_store::UtxoStore::open(&store).expect("open"));
    assert!(
        !dugite_ledger::utxo_store::UtxoStore::is_new_store_dir(&store).unwrap(),
        "control: not a new directory"
    );
    let (tip, lsm_left, _) = start_over(c.image.path(), &c.storage).await;
    assert_eq!(tip, Point::Origin);
    assert!(lsm_left.is_empty(), "the LSM-form snapshots are set aside");
}

/// A crash between moving the store aside and creating the new one, with its
/// labelled snapshots already deleted: the same as a missing store.
#[tokio::test(flavor = "multi_thread")]
async fn a_crashed_wipe_under_an_lsm_snapshot_starts_from_genesis() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let db = c.image.path().join("db");
    let tomb = db.join(super::start_point::WIPE_TOMBSTONE);
    std::fs::rename(db.join("utxo-store"), &tomb).expect("move aside");
    let _ = std::fs::remove_dir_all(tomb.join("snapshots"));
    assert!(
        !db.join("utxo-store").exists() && tomb.is_dir(),
        "control: half-deleted"
    );
    assert!(!lsm_form_snapshots(&db).is_empty(), "control: LSM-form");
    let (tip, lsm_left, tomb_left) = start_over(c.image.path(), &c.storage).await;
    assert_eq!(tip, Point::Origin, "the ledger starts from genesis");
    assert!(lsm_left.is_empty(), "the LSM-form snapshots are set aside");
    assert!(!tomb_left, "the tombstone is deleted");
}

/// A store without a labelled snapshot disqualifies the LSM-form snapshots, not the
/// in-memory one beside them: the search goes on.
#[tokio::test(flavor = "multi_thread")]
async fn an_unlabelled_store_does_not_end_the_search_before_a_mem_snapshot() {
    let s = switch_image_with(6, 0, StoreAt::Unlabelled, Some(3)).await;
    assert_eq!(
        lsm_form_snapshots(&s.image.path().join("db")).len(),
        1,
        "control: a newer LSM-form snapshot"
    );
    let (tip, lsm_left, _) = start_over(s.image.path(), &s.storage).await;
    assert_eq!(tip, s.snapshot_tip, "the older mem snapshot, not genesis");
    assert!(lsm_left.is_empty(), "it lost its store and is set aside");
    assert_restart_converges(&s).await;
}

// ── A clean drain leaves the store paired ───────────────────────────────────

/// Draining an in-memory snapshot into a freshly wiped store leaves a store
/// that holds exactly the set at the ledger tip, so the startup replay must
/// validate the VolatileDB suffix over it.
///
/// Observed through the replay itself: a stored copy at the chain tip whose
/// body does not bind to its header is discarded (chain cut back, hash not
/// cached) only when the replay validates; under `ApplyOnly` the copy would be
/// applied and the ledger tip would end on it.
#[tokio::test(flavor = "multi_thread")]
async fn a_clean_drain_leaves_the_store_paired_and_the_volatile_replay_validated() {
    let s = switch_image(4, 0, StoreAt::Tip).await;
    let dir = tempfile::tempdir().expect("tempdir");
    copy_image(s.image.path(), dir.path());
    let node = build_node(dir.path(), s.storage.clone());
    {
        let ls = node.ledger_state.read().await;
        assert_ne!(
            ls.tip.point, s.final_tip,
            "control: the ledger starts behind the chain, from the mem snapshot"
        );
        assert_ne!(ls.tip.point, Point::Origin, "control: not a genesis start");
        assert!(
            ls.utxo
                .utxo_set
                .store()
                .is_some_and(|st| st.holds_entries()),
            "control: the snapshot's set was drained into the store"
        );
        assert!(
            !ls.utxo.utxo_set.contains(&s.phantom),
            "control: the store held nothing stale"
        );
        assert!(
            ls.utxo.utxo_set.store_is_paired(),
            "a clean drain provably holds the set at the ledger tip: the store is paired"
        );
    }
    let (tx, rx) = mpsc::channel(16);
    let (peer_tx, peer_rx) = mpsc::channel(16);
    let mut h = Harness {
        node,
        creds: pool_credentials().0,
        tx,
        peer_rx,
        dir,
    };
    h.node.fetched_blocks_rx = Some(rx);
    h.node.peer_failure_tx = Some(peer_tx);

    // A stored copy on the chain tip whose body is not its header's.
    let Point::Specific(tip_slot, tip_hash) = s.final_tip.clone() else {
        panic!("control: a specific tip");
    };
    // `honest_and_substituted` takes a harness POSITION (wire number + 1,
    // `era_tag_tests::wire_block_no`); the tip's stored number is a WIRE number,
    // so the block after it is at position `wire + 2` (wire number `wire + 1`).
    let tip_block_no = h.node.chain_db.read().await.get_tip().block_number.0;
    let (_, honest, bad) = super::body_binding_tests::honest_and_substituted(
        &mut h,
        (tip_slot.0, tip_hash),
        tip_block_no + 2,
    )
    .await;
    let bad_block = h.decode(&bad).expect("decodes");
    let honest_block = h.decode(&honest).expect("decodes");
    assert!(!super::body_bound_to_header(&bad_block), "control");
    h.node
        .chain_db
        .write()
        .await
        .add_block(
            *bad_block.hash(),
            bad_block.slot(),
            bad_block.block_number(),
            *bad_block.prev_hash(),
            bad,
        )
        .expect("store the copy");
    assert_eq!(
        h.chain_db_tip_point().await,
        Point::Specific(bad_block.slot(), *bad_block.hash()),
        "control: the copy is the chain tip"
    );

    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    h.node.replay_ledger_from_storage(shutdown_rx).await;

    assert_eq!(
        h.ledger_tip_point().await,
        s.final_tip,
        "the validated replay stops before the copy"
    );
    assert_eq!(h.chain_db_tip_point().await, s.final_tip, "chain cut back");
    assert!(
        !h.node.chain_db.read().await.has_block(bad_block.hash()),
        "the copy is removed"
    );
    assert!(
        !h.is_marked_invalid(bad_block.hash()).await,
        "an unbound copy never blacklists the honest hash"
    );
    assert_eq!(
        sorted_utxo(&h.node).await,
        s.live_utxo,
        "the UTxO set at the tip is exactly the live one"
    );
    let ok = h.deliver(&honest).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(ok.slot(), *honest_block.hash()),
        "the honest copy then applies"
    );
}

// ── A UTxO store that cannot be opened ──────────────────────────────────────
//
// A store another process holds is neither quarantined nor wiped: the node
// refuses to start. A store whose tree is damaged (a run its manifest names is
// gone or cut short, or a snapshot restore never finished) is put back to the
// store snapshot paired with the ledger snapshot when there is one; without
// one it is never read as it is: the node replays from genesis over a wiped
// store, or refuses to start, and never serves the part of the UTxO set that
// survived.

/// The run data files of the live store in `image`, sorted.
fn live_run_files(image: &std::path::Path) -> Vec<std::path::PathBuf> {
    let active = image.join("db").join("utxo-store").join("active");
    let mut runs: Vec<_> = std::fs::read_dir(&active)
        .expect("active dir")
        .map(|e| e.expect("entry").path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("run-") && n.ends_with(".data"))
        })
        .collect();
    runs.sort();
    assert!(!runs.is_empty(), "control: the live store has runs");
    runs
}

/// Damage the live store in `image` the two ways a run is lost, and check
/// that the store no longer opens.
///
/// A run file is a hard link shared with the store snapshots in a real store
/// (the image copy breaks the link): it is replaced, never written through, so
/// the snapshot stays whole either way.
fn damage_live_run(image: &std::path::Path, truncate: bool) {
    let run = live_run_files(image).remove(0);
    if truncate {
        let bytes = std::fs::read(&run).expect("read run");
        std::fs::remove_file(&run).expect("unlink run");
        std::fs::write(&run, &bytes[..bytes.len() / 2]).expect("write half a run");
    } else {
        std::fs::remove_file(&run).expect("delete run");
    }
    let err = dugite_ledger::utxo_store::UtxoStore::open(image.join("db").join("utxo-store"))
        .expect_err("control: the damaged store must not open");
    assert!(
        err.is_damaged(),
        "control: damage, not something else: {err}"
    );
}

/// Delete the live store's `MANIFEST` in `image` (a copy of the crashed
/// database), and check that the store no longer opens and that no run file
/// is deleted by the refusal.
fn damage_live_manifest(image: &std::path::Path) -> super::StoreOpenFailure {
    let store = image.join("db").join("utxo-store");
    let runs_before = live_run_files(image);
    std::fs::remove_file(store.join("MANIFEST")).expect("delete manifest");
    let err = dugite_ledger::utxo_store::UtxoStore::open(&store)
        .expect_err("control: a store with runs and no manifest must not open");
    assert!(
        err.is_damaged(),
        "control: damage, not something else: {err}"
    );
    assert_eq!(
        live_run_files(image),
        runs_before,
        "control: the refused open deletes no run"
    );
    // The route the node takes for a damaged store: not a lock refusal, not
    // an "other" failure that sets the snapshots aside and replays.
    super::classify_store_open_failure(&err)
}

/// Every file under `dir` with its length, sorted.
fn tree_listing(dir: &std::path::Path) -> Vec<(std::path::PathBuf, u64)> {
    fn walk(dir: &std::path::Path, out: &mut Vec<(std::path::PathBuf, u64)>) {
        for entry in std::fs::read_dir(dir).expect("read dir") {
            let entry = entry.expect("entry");
            if entry.file_type().expect("type").is_dir() {
                walk(&entry.path(), out);
            } else {
                out.push((entry.path(), entry.metadata().expect("meta").len()));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, &mut out);
    out.sort();
    out
}

/// Every file of the database at `db` but the VolatileDB's log. Opening the
/// ChainDB, which comes before the start point is chosen, drops blocks from it
/// that no chain can reach any more.
fn all_but_the_volatile_log(db: &std::path::Path) -> Vec<(std::path::PathBuf, u64)> {
    let mut all = tree_listing(db);
    let listed = all.len();
    all.retain(|(p, _)| p.file_name().is_none_or(|n| n != "volatile-wal.bin"));
    assert_eq!(all.len() + 1, listed, "control: one log is left out");
    all
}

/// The store and the ledger snapshots of the database at `db`.
fn store_and_snapshots(db: &std::path::Path) -> Vec<(std::path::PathBuf, u64)> {
    let mut all = tree_listing(&db.join("utxo-store"));
    all.extend(
        tree_listing(db)
            .into_iter()
            .filter(|(p, _)| p.parent() == Some(db))
            .filter(|(p, _)| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("ledger-snapshot"))
            }),
    );
    all
}

/// Everything in `before` is still there, unchanged. The `lock` file that a
/// holder's own open adds is allowed.
fn assert_untouched(
    before: &[(std::path::PathBuf, u64)],
    after: &[(std::path::PathBuf, u64)],
    what: &str,
) {
    for entry in before {
        assert!(
            after.contains(entry),
            "{what}: {entry:?} changed or is gone"
        );
    }
    for (p, len) in after.iter().filter(|e| !before.contains(e)) {
        let own = p.file_name().is_some_and(|n| n == "lock");
        assert!(own, "{what}: {p:?} ({len} bytes) was added");
    }
}

/// A manifest that names a deleted run, with the paired store snapshot on
/// disk: the node restores the snapshot, replays the blocks after it, and ends
/// at the pre-damage tip with the pre-damage UTxO set.
#[tokio::test(flavor = "multi_thread")]
async fn a_store_with_a_deleted_run_is_restored_from_its_paired_snapshot() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    damage_live_run(c.image.path(), false);
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
    assert!(
        o.paired,
        "the replay after a repair is validated (store paired)"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_store_with_a_truncated_run_is_restored_from_its_paired_snapshot() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    damage_live_run(c.image.path(), true);
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
    assert!(
        o.paired,
        "the replay after a repair is validated (store paired)"
    );
}

/// A deleted manifest next to the runs it named, with the paired store
/// snapshot on disk: the node restores the snapshot, replays the blocks after
/// it, and ends at the pre-damage tip with the pre-damage UTxO set. Before, the
/// store opened as an empty one and every run was deleted as an orphan.
///
/// The damaged-store route is asserted directly (`StoreOpenFailure::Damaged`,
/// the classification `Node::new` dispatches the paired restore on), and the
/// recovery is asserted on the real replay: the helper's own control asserts
/// are a second gate, not the only one.
#[tokio::test(flavor = "multi_thread")]
async fn a_store_with_a_deleted_manifest_is_restored_from_its_paired_snapshot() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    assert_eq!(
        damage_live_manifest(c.image.path()),
        super::StoreOpenFailure::Damaged,
        "a lost manifest must take the damaged-store route"
    );
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
    assert!(
        o.paired,
        "the replay after a repair is validated (store paired)"
    );
}

/// With no store snapshot to restore, a store that lost its manifest or a run is not
/// read as it is: the ledger replays from genesis over a wiped store, and the part of
/// the set that survived is never served.
#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_store_with_no_paired_snapshot_starts_from_genesis() {
    for lost_manifest in [true, false] {
        let c = crash_n_ahead(lsm(), 3, Variant::NoLsmSnapshot).await;
        if lost_manifest {
            damage_live_manifest(c.image.path());
        } else {
            damage_live_run(c.image.path(), false);
        }
        let node = build_node(c.image.path(), c.storage.clone());
        assert_eq!(
            node.ledger_state.read().await.tip.point,
            Point::Origin,
            "genesis, not a snapshot over a store that cannot be read"
        );
        let live = sorted_utxo(&node).await;
        assert!(live.is_empty(), "no output of the damaged store: {live:?}");
        assert!(
            lsm_form_snapshots(&c.image.path().join("db")).is_empty(),
            "the snapshots that read it are set aside"
        );
    }
}

/// A restore that began and never finished leaves a marker and a store in
/// neither state; restoring the paired snapshot again completes it.
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_store_restore_is_completed_from_the_paired_snapshot() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    // The marker `LsmTree::open_snapshot` writes before it wipes anything.
    let store = c.image.path().join("db").join("utxo-store");
    std::fs::write(store.join("RESTORE-IN-PROGRESS"), b"").expect("marker");
    let err = dugite_ledger::utxo_store::UtxoStore::open(&store)
        .expect_err("control: a marked store must not open");
    assert!(
        err.is_damaged() && err.to_string().contains("restore was interrupted"),
        "control: {err}"
    );
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
    assert!(
        o.paired,
        "the replay after a repair is validated (store paired)"
    );
    assert!(
        !store.join("RESTORE-IN-PROGRESS").exists(),
        "marker cleared"
    );
}

/// No file handle left to open the store with: the node takes the route that
/// refuses to start, which moves, restores and wipes nothing, and says what to
/// do about it.
#[cfg(unix)]
#[test]
fn a_store_no_file_handle_is_left_for_is_refused_not_repaired() {
    let e = std::io::Error::from_raw_os_error(libc::EMFILE).into();
    assert_eq!(
        super::classify_store_open_failure(&e),
        super::StoreOpenFailure::Locked
    );
    let msg = super::Node::utxo_store_locked_error(std::path::Path::new("utxo-store"), &e, true)
        .to_string();
    assert!(msg.contains("ulimit -n"), "{msg}");
    assert!(!msg.contains("locked"), "{msg}");
}

/// Give every snapshot of the store in `image`, and the live store, `runs` run
/// files. The contents of the snapshots stay as they are.
#[cfg(unix)]
fn spread_over_runs(image: &std::path::Path, runs: usize) {
    use dugite_lsm::{Key, LsmConfig, LsmTree};
    let config = LsmConfig {
        size_ratio: usize::MAX, // never compacts
        ..LsmConfig::default()
    };
    let store = image.join("db").join("utxo-store");
    let mut tree = LsmTree::open(&store, config).expect("open");
    let names = tree.list_snapshots();
    assert!(!names.is_empty(), "control: the store has a snapshot");
    for name in names {
        let label = tree.snapshot_label(&name).expect("label");
        tree.restore_from_snapshot(&name).expect("restore");
        let (key, value) = tree
            .range(&Key::from([0; 1]), &Key::from([0xFF; 64]))
            .expect("range")
            .next()
            .expect("control: the snapshot has an entry");
        for _ in 0..runs {
            tree.insert(&key, &value).expect("insert");
            tree.flush().expect("flush");
        }
        tree.save_snapshot(&name, &label).expect("save");
    }
    drop(tree);
    assert!(live_run_files(image).len() >= runs, "control");
}

/// Start a node on `image` in a process of its own that may open `more` files
/// beyond the ones it starts with, and return why it did not start.
#[cfg(unix)]
fn start_with_handles(image: &std::path::Path, more: usize) -> String {
    let child = std::process::Command::new(std::env::current_exe().expect("exe"))
        .args(["--exact", "--nocapture", "--include-ignored"])
        .arg("node::utxo_pairing_tests::a_start_with_few_file_handles_child")
        .env(FEW_HANDLES_IMAGE, image)
        .env(FEW_HANDLES_MORE, more.to_string())
        .output()
        .expect("child");
    let out = String::from_utf8_lossy(&child.stdout).into_owned();
    let err = String::from_utf8_lossy(&child.stderr);
    assert!(child.status.success(), "{out}{err}");
    let refused = out
        .lines()
        .find_map(|l| l.split_once("REFUSED: "))
        .unwrap_or_else(|| panic!("the node started with {more} handles: {out}{err}"));
    refused.1.to_string()
}

#[cfg(unix)]
const FEW_HANDLES_IMAGE: &str = "DUGITE_TEST_FEW_HANDLES_IMAGE";
#[cfg(unix)]
const FEW_HANDLES_MORE: &str = "DUGITE_TEST_FEW_HANDLES_MORE";

/// The process [`start_with_handles`] runs.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by the file handle tests in a process of its own"]
async fn a_start_with_few_file_handles_child() {
    let Some(image) = std::env::var_os(FEW_HANDLES_IMAGE) else {
        return;
    };
    let more: u64 = std::env::var(FEW_HANDLES_MORE)
        .expect("set together")
        .parse()
        .expect("a number");
    let open = std::fs::read_dir("/dev/fd").expect("/dev/fd").count() as u64;
    let limit = libc::rlimit {
        rlim_cur: open + more,
        rlim_max: open + more,
    };
    // SAFETY: `limit` is a valid `rlimit` for the whole call.
    let set = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) };
    assert_eq!(set, 0, "setrlimit: {}", std::io::Error::last_os_error());
    if let Err(e) = super::era_tag_tests::try_build_node(std::path::Path::new(&image), lsm()) {
        println!("REFUSED: {}", e.to_string().replace('\n', " "));
    }
}

/// A start that really runs out of file handles on the store, whole or
/// damaged, changes neither the store nor the ledger snapshots, and says what
/// to do. With enough handles the same database starts and recovers.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_start_without_enough_file_handles_changes_nothing() {
    const RUNS: usize = 100;
    for damaged in [false, true] {
        let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
        spread_over_runs(c.image.path(), RUNS);
        if damaged {
            damage_live_manifest(c.image.path());
        }
        let db = c.image.path().join("db");
        let before = store_and_snapshots(&db);
        let msg = start_with_handles(c.image.path(), RUNS - 20);
        assert!(msg.contains("ulimit -n"), "damaged={damaged}: {msg}");
        assert_untouched(&before, &store_and_snapshots(&db), "store and snapshots");
        assert!(
            !db.join("utxo-store").join("RESTORE-IN-PROGRESS").exists(),
            "damaged={damaged}: no restore began"
        );
        let o = restart_and_replay(&c).await;
        assert_recovered(&c, &o);
    }
}

/// There are file handles for the store, but not for its snapshot beside it,
/// as the restore at start needs. The node must not advise to delete a database
/// that a higher limit starts from.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_at_start_without_enough_file_handles_asks_for_more() {
    const RUNS: usize = 100;
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    spread_over_runs(c.image.path(), RUNS);
    let msg = start_with_handles(c.image.path(), RUNS + RUNS / 2);
    assert!(msg.contains("ulimit -n"), "{msg}");
    assert!(msg.contains("restore"), "{msg}");
    assert!(!msg.to_lowercase().contains("delete"), "{msg}");
    let o = restart_and_replay(&c).await;
    assert_recovered(&c, &o);
}

/// A live session holds a store without labels: the snapshots are not set
/// aside and the store is not wiped out from under it.
#[tokio::test(flavor = "multi_thread")]
async fn a_store_held_by_a_live_session_is_refused_at_start_and_not_wiped() {
    let c = crash_n_ahead(lsm(), 3, Variant::NoLsmSnapshot).await;
    let db = c.image.path().join("db");
    let before = store_and_snapshots(&db);
    let holder = dugite_ledger::utxo_store::UtxoStore::open(db.join("utxo-store")).expect("hold");
    let err = super::era_tag_tests::try_build_node(c.image.path(), c.storage.clone())
        .err()
        .expect("Node::new must refuse a held store");
    let msg = err.to_string();
    assert!(msg.contains("locked by another process"), "{msg}");
    assert!(msg.contains("utxo-store"), "{msg}");
    drop(holder);
    assert_untouched(&before, &store_and_snapshots(&db), "store and snapshots");
    assert!(
        !db.join(super::start_point::WIPE_TOMBSTONE).exists(),
        "nothing was moved aside"
    );
}

/// A held store under a ledger that starts from genesis is not wiped for the
/// replay either.
#[tokio::test(flavor = "multi_thread")]
async fn a_store_held_by_a_live_session_is_not_wiped_for_a_genesis_replay() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let db = c.image.path().join("db");
    // No ledger snapshot at all: the ledger starts from genesis and the store
    // would be wiped for the replay.
    for entry in std::fs::read_dir(&db).expect("read dir") {
        let entry = entry.expect("entry");
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("ledger-snapshot") {
            std::fs::remove_file(entry.path()).expect("remove snapshot file");
        }
    }
    assert!(
        super::start_point::ledger_snapshot_files(&db).is_empty(),
        "control: no ledger snapshot"
    );
    let before = store_and_snapshots(&db);
    let holder = dugite_ledger::utxo_store::UtxoStore::open(db.join("utxo-store")).expect("hold");
    let err = super::era_tag_tests::try_build_node(c.image.path(), c.storage.clone())
        .err()
        .expect("Node::new must refuse a held store");
    assert!(
        err.to_string().contains("locked by another process"),
        "{err}"
    );
    drop(holder);
    assert_untouched(&before, &store_and_snapshots(&db), "the held store");
}

/// A held store under a paired LSM-form snapshot: refused, snapshots intact.
#[tokio::test(flavor = "multi_thread")]
async fn a_store_held_by_a_live_session_under_a_paired_snapshot_is_refused() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let db = c.image.path().join("db");
    let snapshots_before = lsm_form_snapshots(&db);
    assert!(!snapshots_before.is_empty(), "control");
    let _holder = dugite_ledger::utxo_store::UtxoStore::open(db.join("utxo-store")).expect("hold");
    let err = super::era_tag_tests::try_build_node(c.image.path(), c.storage.clone())
        .err()
        .expect("Node::new must refuse a held store");
    assert!(
        err.to_string().contains("locked by another process"),
        "{err}"
    );
    assert_eq!(
        lsm_form_snapshots(&db),
        snapshots_before,
        "snapshots intact"
    );
}

/// The run is damaged in the live store AND in the pair snapshot: in a real
/// store they are one hard link, so truncating in place hurts both. (The test
/// image is a copy, which breaks the link, so both files are truncated here.)
/// There is nothing to restore: the node refuses to start, and the store is
/// left byte-identical.
#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_pair_snapshot_refuses_to_start_and_leaves_the_store_as_it_was() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let db = c.image.path().join("db");
    let mut runs = live_run_files(c.image.path());
    let snap_dir = db.join("utxo-store").join("snapshots");
    for entry in std::fs::read_dir(&snap_dir).expect("snapshots") {
        let dir = entry.expect("entry").path();
        for f in std::fs::read_dir(&dir).expect("snapshot dir") {
            let f = f.expect("entry").path();
            if f.extension().is_some_and(|e| e == "data") {
                runs.push(f);
            }
        }
    }
    for run in &runs {
        let len = std::fs::metadata(run).expect("meta").len();
        std::fs::OpenOptions::new()
            .write(true)
            .open(run)
            .expect("open run")
            .set_len(len / 2)
            .expect("truncate in place");
    }
    let err = dugite_ledger::utxo_store::UtxoStore::open(db.join("utxo-store"))
        .expect_err("control: the damaged store must not open");
    assert!(err.is_damaged(), "control: {err}");
    let before = store_and_snapshots(&db);
    let err = super::era_tag_tests::try_build_node(c.image.path(), c.storage.clone())
        .err()
        .expect("Node::new must refuse");
    let msg = err.to_string();
    assert!(msg.contains("no paired store snapshot"), "{msg}");
    assert!(
        msg.contains("older"),
        "the message says how to go on: {msg}"
    );
    assert_untouched(&before, &store_and_snapshots(&db), "the damaged store");
}

/// A holder that takes the store AFTER the start-up check and before the
/// ledger starts from genesis: the wipe re-checks and refuses.
#[tokio::test(flavor = "multi_thread")]
async fn a_store_taken_after_the_start_up_check_is_not_wiped_for_a_genesis_replay() {
    let c = crash_n_ahead(lsm(), 3, Variant::Paired).await;
    let db = c.image.path().join("db");
    for entry in std::fs::read_dir(&db).expect("read dir") {
        let entry = entry.expect("entry");
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("ledger-snapshot")
        {
            std::fs::remove_file(entry.path()).expect("remove snapshot file");
        }
    }
    let before = store_and_snapshots(&db);
    let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = holder.clone();
    let store = db.join("utxo-store");
    super::tests_store_preflight::AFTER_PREFLIGHT.with(|c| {
        *c.borrow_mut() = Some(Box::new(move || {
            *slot.borrow_mut() =
                Some(dugite_ledger::utxo_store::UtxoStore::open(&store).expect("hold"));
        }));
    });
    let err = super::era_tag_tests::try_build_node(c.image.path(), c.storage.clone())
        .err()
        .expect("Node::new must refuse a store taken after the check");
    assert!(holder.borrow().is_some(), "control: the hook ran");
    let msg = err.to_string();
    assert!(msg.contains("locked by another process"), "{msg}");
    // The wipe's own refusal is a lock refusal, not a disk failure: it must
    // not tell the operator to delete a store a live process holds.
    assert!(
        !msg.contains("Failed to wipe") && !msg.contains("by hand"),
        "{msg}"
    );
    assert!(
        !msg.contains("Nothing was changed"),
        "the start-up check did not refuse this one: {msg}"
    );
    holder.borrow_mut().take();
    assert_untouched(&before, &store_and_snapshots(&db), "the held store");
}

/// The same holder over a store without labels, whose ledger snapshots would
/// be set aside: the wipe refuses first, and they stay.
#[tokio::test(flavor = "multi_thread")]
async fn an_unlabelled_store_taken_after_the_start_up_check_changes_nothing() {
    let c = crash_n_ahead(lsm(), 3, Variant::NoLsmSnapshot).await;
    let db = c.image.path().join("db");
    let before = store_and_snapshots(&db);
    let holder = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = holder.clone();
    let store = db.join("utxo-store");
    super::tests_store_preflight::AFTER_PREFLIGHT.with(|c| {
        *c.borrow_mut() = Some(Box::new(move || {
            *slot.borrow_mut() =
                Some(dugite_ledger::utxo_store::UtxoStore::open(&store).expect("hold"));
        }));
    });
    let err = super::era_tag_tests::try_build_node(c.image.path(), c.storage.clone())
        .err()
        .expect("Node::new must refuse");
    assert!(holder.borrow().is_some(), "control: the hook ran");
    assert!(
        err.to_string().contains("locked by another process"),
        "{err}"
    );
    holder.borrow_mut().take();
    assert_untouched(&before, &store_and_snapshots(&db), "the held store");
    assert!(
        !lsm_form_snapshots(&db).is_empty(),
        "snapshots not set aside"
    );
}

/// The output, with stake for [`staker`], that [`saved_with_an_output`] adds.
fn staked_output() -> TransactionOutput {
    let mut output = out(&key(), 5_000_000);
    output.address = Address::Base(dugite_primitives::address::BaseAddress {
        network: NetworkId::Testnet,
        payment: staker(),
        stake: staker(),
    });
    output
}

fn staker() -> Credential {
    Credential::VerificationKey(dugite_primitives::hash::Hash28::from_bytes([7; 28]))
}

/// The database of a node that was killed k blocks after it saved a ledger snapshot, with
/// that snapshot's tip and that of an older one. A start can use both. The newer one has
/// [`staked_output`] and its stake, and what `edit` did to the ledger before the save.
async fn saved_with_an_output(
    edit: impl FnOnce(&mut dugite_ledger::LedgerState),
) -> (tempfile::TempDir, Point, Point) {
    let (mut h, mut tip, mut block_no) = node_with_an_immutable_block(lsm()).await;
    h.node.save_ledger_snapshot().await;
    let older = h.ledger_tip_point().await;
    block_no += 1;
    tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
    {
        let mut ls = h.node.ledger_state.write().await;
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x46; 32]),
            index: 0,
        };
        ls.utxo.utxo_set.insert(input, staked_output());
        let stake = &mut ls.certs.stake_distribution.stake_map;
        stake.insert(staker().to_typed_hash32(), Lovelace(5_000_000));
        edit(&mut ls);
    }
    h.node.save_ledger_snapshot().await;
    let saved = h.ledger_tip_point().await;
    // k = 2 blocks more: a start takes only a snapshot that deep.
    for number in block_no + 1..=block_no + 2 {
        tip = extend(&mut h, tip.0 + 1, number, tip.1).await;
    }
    {
        let mut db = h.node.chain_db.write().await;
        db.persist().expect("persist ImmutableDB");
        db.sync_volatile_wal().expect("sync VolatileDB WAL");
    }
    let image = tempfile::tempdir().expect("tempdir");
    copy_image(h.dir.path(), image.path());
    (image, older, saved)
}

/// A start reads the whole UTxO set once, for the address index and the stake together.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_reads_the_utxo_set_once() {
    let (image, _, saved) = saved_with_an_output(|_| {}).await;
    let node = build_node(image.path(), lsm());
    let mut ls = node.ledger_state.write().await;
    assert_eq!(ls.tip.point, saved, "control: from the snapshot");
    let kept = &ls.certs.stake_distribution.stake_map;
    let stake = kept.get(&staker().to_typed_hash32());
    assert_eq!(stake, Some(&Lovelace(5_000_000)));
    let kept = kept.clone();
    let address = staked_output().address;
    assert_eq!(ls.utxo.utxo_set.utxos_at_address(&address).len(), 1);
    assert_eq!(ls.utxo.utxo_set.store().unwrap().full_scans(), 1);
    ls.rebuild_stake_distribution();
    assert!(ls.certs.stake_distribution.stake_map == kept);
}

/// An output of [`key`] whose stake goes to `stake`.
fn staked_by(stake: u8, coin: u64) -> TransactionOutput {
    let mut output = out(&key(), coin);
    output.address = Address::Base(dugite_primitives::address::BaseAddress {
        network: NetworkId::Testnet,
        payment: Credential::VerificationKey(key().verification_key().hash()),
        stake: Credential::VerificationKey(dugite_primitives::hash::Hash28::from_bytes(
            [stake; 28],
        )),
    });
    output
}

/// A transaction with a script that fails, as it says: it takes `collateral` and makes
/// `back` of it, and neither spends `input` nor makes `output`.
fn failed(
    input: TransactionInput,
    output: TransactionOutput,
    collateral: TransactionInput,
    back: TransactionOutput,
) -> Transaction {
    use dugite_primitives::transaction::{ExUnits, PlutusData, Redeemer, RedeemerTag};
    let lam = |body| dugite_uplc::term::Term::Lam(std::rc::Rc::new(body));
    let script = dugite_uplc::Program {
        version: dugite_uplc::Program::version_triple(1, 0, 0),
        term: lam(lam(dugite_uplc::term::Term::Error)),
    }
    .to_cbor()
    .expect("encodes");
    let policy = dugite_primitives::hash::blake2b_224_tagged(1, &script);
    let name = dugite_primitives::value::AssetName(b"T".to_vec());

    let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
    tx.era = Era::Conway;
    tx.is_valid = false;
    tx.body.fee = Lovelace(400_000);
    tx.body.inputs = vec![input];
    tx.body.outputs = vec![output];
    let token = std::collections::BTreeMap::from([(name.clone(), 1)]);
    tx.body.outputs[0].value.multi_asset.insert(policy, token);
    tx.body
        .mint
        .insert(policy, std::collections::BTreeMap::from([(name, 1)]));
    tx.body.collateral = vec![collateral];
    tx.body.collateral_return = Some(back);
    tx.witness_set.plutus_v1_scripts = vec![script];
    tx.witness_set.redeemers = vec![Redeemer {
        tag: RedeemerTag::Mint,
        index: 0,
        data: PlutusData::Integer(0.into()),
        ex_units: ExUnits {
            mem: 100_000,
            steps: 50_000_000,
        },
    }];
    tx.body.script_data_hash = Some(dugite_serialization::compute_script_data_hash(
        &tx.witness_set.redeemers,
        &[],
        &plutus_v1_costs(),
        true,
        false,
        false,
        None,
        None,
        true,
    ));
    signed(&key(), tx)
}

fn plutus_v1_costs() -> dugite_primitives::transaction::CostModels {
    dugite_primitives::transaction::CostModels {
        plutus_v1: Some(vec![100; 166]),
        ..Default::default()
    }
}

/// The replay of a start keeps the address index, the count and the stake by itself: they
/// are those of the outputs, and the set was read only when the store was opened. The
/// replayed blocks move stake from one credential to another and back, through the chunk
/// files as well as through the VolatileDB. In each half one block has an output that is
/// made and spent in it, and a transaction that fails and gets a part of its collateral back.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_with_a_replay_reads_the_utxo_set_once() {
    let (mut h, mut tip, mut number) = node_with_an_immutable_block(lsm()).await;
    let mut input = TransactionInput {
        transaction_id: Hash32::from_bytes([0x46; 32]),
        index: 0,
    };
    let mut coin = 50_000_000;
    let mut pledge = TransactionInput {
        transaction_id: Hash32::from_bytes([0x47; 32]),
        index: 0,
    };
    let mut pledged = 20_000_000;
    {
        let mut ls = h.node.ledger_state.write().await;
        let output = staked_by(1, coin);
        ls.utxo.utxo_set.insert(input.clone(), output);
        let output = staked_by(4, pledged);
        ls.utxo.utxo_set.insert(pledge.clone(), output);
        ls.epochs.protocol_params.cost_models = plutus_v1_costs();
        ls.rebuild_stake_distribution();
    }
    h.node.save_ledger_snapshot().await;
    let saved = h.ledger_tip_point().await;
    for (block, stake) in [2, 1, 2, 3, 1, 3].into_iter().enumerate() {
        number += 1;
        let mut txs = vec![];
        // The first is in the chunk files, the last in the VolatileDB.
        if block == 0 || block == 5 {
            pledged -= 1_000_000;
            let back = staked_by(if block == 0 { 5 } else { 6 }, pledged);
            let tx = failed(input.clone(), staked_by(7, coin - 400_000), pledge, back);
            pledge = TransactionInput {
                transaction_id: tx.hash,
                index: 1,
            };
            coin -= 400_000;
            let passing = spend_to(&key(), input, 400_000, staked_by(8, coin));
            input = TransactionInput {
                transaction_id: passing.hash,
                index: 0,
            };
            txs.extend([tx, passing]);
        }
        coin -= 400_000;
        let tx = spend_to(&key(), input, 400_000, staked_by(stake, coin));
        input = TransactionInput {
            transaction_id: tx.hash,
            index: 0,
        };
        txs.push(tx);
        tip = deliver_txs(&mut h, tip, number, txs).await;
        h.node.run_background_maintenance().await;
    }
    {
        let mut db = h.node.chain_db.write().await;
        db.persist().expect("persist ImmutableDB");
        db.sync_volatile_wal().expect("sync VolatileDB WAL");
        let immutable = db.get_immutable_tip_point().expect("blocks");
        assert!(immutable.slot() > saved.slot(), "control: chunk files too");
        assert!(
            immutable.slot() < Some(SlotNo(tip.0)),
            "control: and volatile"
        );
    }
    let image = tempfile::tempdir().expect("tempdir");
    copy_image(h.dir.path(), image.path());

    let mut node = build_node(image.path(), lsm());
    assert_eq!(node.ledger_state.read().await.tip.point, saved);
    let (_stop, stopped) = watch::channel(false);
    node.replay_ledger_from_storage(stopped).await;

    let mut ls = node.ledger_state.write().await;
    assert_eq!(ls.tip.point, Point::Specific(SlotNo(tip.0), tip.1));
    let set = &ls.utxo.utxo_set;
    assert_eq!(set.store().unwrap().full_scans(), 1);
    let at = |set: &dugite_ledger::utxo::UtxoSet| {
        let found = |stake| set.utxos_at_address(&staked_by(stake, 1).address).len();
        let found = [1, 2, 3, 4, 5, 6, 7, 8].map(found);
        (set.len(), set.address_index_size(), found)
    };
    let kept = at(set);
    assert_eq!(kept.2, [0, 0, 1, 0, 0, 1, 0, 0]);
    // A credential that has lost all its stake may be left with none.
    let with_stake = |ls: &dugite_ledger::LedgerState| {
        let mut stake = ls.certs.stake_distribution.stake_map.clone();
        stake.retain(|_, coin| coin.0 > 0);
        (stake, ls.epochs.ptr_stake.clone())
    };
    let stake = with_stake(&ls);
    ls.rebuild_address_index_and_stake();
    assert_eq!(at(&ls.utxo.utxo_set), kept);
    assert!(with_stake(&ls) == stake);
    drop(ls);
    assert_eq!(sorted_utxo(&node).await, sorted_utxo(&h.node).await);
}

/// A short replay keeps the index of a store. The index of a set in memory has a list for each
/// address, in which a spent output is searched for: that one is made at the end.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_store_keeps_its_index_in_a_short_replay() {
    let mut in_memory = lsm();
    in_memory.utxo.backend = dugite_storage::UtxoBackend::InMemory;
    for (storage, keeps) in [(lsm(), true), (in_memory, false)] {
        let (h, _, _) = node_with_an_immutable_block(storage).await;
        let tip = h.node.ledger_state.read().await.tip.clone();
        assert!(tip.point != Point::Origin);
        assert_eq!(h.node.replay_keeps_index(&tip).await, keeps);
    }
}

/// The ledger snapshots and the store's snapshots in `db`, with what is in them. (A start
/// makes the live files of the store again from its snapshot.)
fn saved_files(db: &std::path::Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    store_and_snapshots(db)
        .into_iter()
        .map(|(path, _)| path)
        .filter(|path| {
            let saved = path.components().any(|c| c.as_os_str() == "snapshots");
            saved || path.parent() == Some(db)
        })
        .map(|path| (path.clone(), std::fs::read(&path).expect("read")))
        .collect()
}

/// The stake in the ledger snapshot is not that of its outputs. Every start ends, with the
/// facts and the ways out, and does not take the older snapshot, which it could use.
#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_with_another_stake_than_its_outputs_stops_every_start() {
    type Edit = fn(&mut dugite_ledger::LedgerState);
    let credential: Edit = |ls| {
        let stake = &mut ls.certs.stake_distribution.stake_map;
        stake.insert(staker().to_typed_hash32(), Lovelace(4_999_998));
    };
    let pointer: Edit = |ls| {
        let pointer = dugite_primitives::credentials::Pointer {
            slot: 77,
            tx_index: 1,
            cert_index: 2,
        };
        ls.epochs.ptr_stake.insert(pointer, 3);
    };
    let of_credential = format!(
        "1 credentials and 0 pointers differ, by 2 lovelace in all; the largest: credential {}: \
         held 4999998, outputs 5000000. ",
        staker().to_typed_hash32().to_hex()
    );
    let of_pointer = "0 credentials and 1 pointers differ, by 3 lovelace in all; the largest: \
                      pointer 77/1/2: held 3, outputs 0. ";
    for (edit, difference) in [(credential, &*of_credential), (pointer, of_pointer)] {
        let (image, older, saved) = saved_with_an_output(edit).await;
        let db = image.path().join("db");
        let before = saved_files(&db);
        for part in ["ledger-snapshot", "snapshots"] {
            let found = before
                .iter()
                .any(|(p, _)| p.to_string_lossy().contains(part));
            assert!(found, "control: {part}");
        }
        for _ in 0..3 {
            let error = super::era_tag_tests::try_build_node(image.path(), lsm());
            let error = error.err().expect("the start ends").to_string();
            for part in [
                &*format!("The start stops: the stake in the ledger snapshot at {saved} "),
                difference,
                "A restart does not change that. ",
                "`dugite-node mithril-import`",
                "move `utxo-store` and every `ledger-snapshot*` out of",
            ] {
                assert!(error.contains(part), "{part} in {error}");
            }
            assert!(saved_files(&db) == before, "the saved files are the same");
        }

        // Control: the older one can be used, so passing over the newer one would show.
        let slot = saved.slot().expect("a block").0;
        for (path, _) in &before {
            let name = path.file_name().unwrap().to_string_lossy();
            let newest = name.starts_with("ledger-snapshot.");
            let of_the_slot = name.contains(&format!("-slot{slot}."));
            if path.parent() == Some(&db) && (newest || of_the_slot) {
                std::fs::remove_file(path).expect("remove");
            }
        }
        let node = build_node(image.path(), lsm());
        let tip = node.ledger_state.read().await.tip.point.clone();
        assert_eq!(tip, older);
        super::era_tag_tests::close_node(node).await;
    }
}
