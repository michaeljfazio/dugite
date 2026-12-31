//! Startup replay after a crash, on the LSM UTxO store.
//!
//! The VolatileDB is replayed with `ValidateAll` at startup. After a crash the
//! on-disk UTxO store is ahead of the ledger snapshot just loaded: its flushes
//! land between snapshots, so it holds blocks applied after the snapshot.
//! An honest block that spends an input would then fail validation, be cached
//! as invalid and truncate the chain, and the stake distribution rebuilt from
//! the store would be wrong. These tests drive the real node: blocks
//! from the real forge, `apply_fetched_block`, a drop without a snapshot as
//! the crash, `Node::new` on the same database, and
//! `replay_ledger_from_storage`.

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
use tokio::sync::watch;

use super::era_tag_tests::{build_node, Harness};

const PV: u64 = 10;

pub(super) fn lsm_storage() -> dugite_storage::StorageConfig {
    let mut storage = dugite_storage::StorageConfig::default();
    storage.utxo.backend = dugite_storage::UtxoBackend::Lsm;
    storage.utxo.memtable_size_mb = 16;
    storage.utxo.block_cache_size_mb = 16;
    storage
}

pub(super) fn spender() -> PaymentSigningKey {
    PaymentSigningKey::from_bytes(&[0x44; 32]).expect("key")
}

pub(super) fn output_to(sk: &PaymentSigningKey, coin: u64) -> TransactionOutput {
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

/// A signed Conway spend of `input`, with its real body hash.
pub(super) fn signed_spend(
    sk: &PaymentSigningKey,
    input: TransactionInput,
    coin: u64,
) -> Transaction {
    signed_spend_with_fee(sk, input, coin, 400_000)
}

/// As [`signed_spend`], paying `fee`.
pub(super) fn signed_spend_with_fee(
    sk: &PaymentSigningKey,
    input: TransactionInput,
    coin: u64,
    fee: u64,
) -> Transaction {
    let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
    tx.era = Era::Conway;
    tx.body.inputs = vec![input];
    tx.body.outputs = vec![output_to(sk, coin - fee)];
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

/// Extend the chain by one honest, empty block and return `(slot, hash)`.
pub(super) async fn extend(
    h: &mut Harness,
    from_slot: u64,
    block_no: u64,
    prev: Hash32,
) -> (u64, Hash32) {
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

/// A crash after an honest spend: the restarted node re-applies the block,
/// caches nothing as invalid and keeps the chain.
#[tokio::test(flavor = "multi_thread")]
async fn crash_after_a_spend_replays_the_volatile_block() {
    // Keep only k blocks volatile, so the maintenance pass below finalises
    // the rest.
    crate::node::era_tag_tests::retain_volatile_blocks(2);
    let mut h = Harness::new_with(PV, 2, lsm_storage()).await;
    let mut tip = h.bootstrap(Era::Conway, PV).await;
    let mut block_no = 1;
    // k = 2: enough blocks for the ImmutableDB to hold some.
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

    // A UTxO to spend, then the ledger snapshot (and its LSM snapshot).
    let sk = spender();
    let input = TransactionInput {
        transaction_id: Hash32::from_bytes([0x45; 32]),
        index: 0,
    };
    {
        let mut ls = h.node.ledger_state.write().await;
        ls.utxo
            .utxo_set
            .insert(input.clone(), output_to(&sk, 10_000_000));
    }
    h.node.save_ledger_snapshot().await;
    let snapshot_tip = tip;
    // k (2) blocks on it, so the restart starts from that snapshot: a start
    // point must be k blocks deep.
    for _ in 0..2 {
        block_no += 1;
        tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
    }

    // The honest spend, applied live with full validation.
    let tx = signed_spend(&sk, input.clone(), 10_000_000);
    block_no += 1;
    let nonce = h
        .node
        .ledger_state
        .read()
        .await
        .epoch_nonce_for_slot(tip.0 + 1);
    let mut spend_cbor = None;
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
            vec![tx.clone()],
        )
        .expect("forge");
        let block = h.decode(&cbor).expect("decodes");
        if h.validate_strict(&block).await.is_ok() {
            spend_cbor = Some((slot, cbor));
            break;
        }
    }
    let (spend_slot, spend_cbor) = spend_cbor.expect("pool elected");
    let spend = h.deliver(&spend_cbor).await;
    let spend_point = Point::Specific(SlotNo(spend_slot), *spend.hash());
    assert_eq!(
        h.ledger_tip_point().await,
        spend_point,
        "the spend applies live"
    );
    assert!(!h
        .node
        .ledger_state
        .read()
        .await
        .utxo
        .utxo_set
        .contains(&input));
    assert!(
        h.node
            .chain_db
            .read()
            .await
            .get_volatile_block_meta(spend.hash())
            .is_some(),
        "the spend is a VolatileDB block"
    );

    // Crash: no shutdown snapshot. The on-disk image is what a kill -9
    // leaves; the live node's tasks keep its lock, so restart on a copy.
    // The ChainDB is made durable first, so the image differs from the live
    // node only in what B1 is about: no ledger snapshot after the spend.
    super::utxo_pairing_tests::flush_store(&h.node).await;
    {
        let mut db = h.node.chain_db.write().await;
        db.persist().expect("persist ImmutableDB");
        db.sync_volatile_wal().expect("sync VolatileDB WAL");
    }
    let crash = tempfile::tempdir().expect("tempdir");
    copy_crash_image(h.dir.path(), crash.path());
    drop(h);

    let mut node = build_node(crash.path(), lsm_storage());
    {
        let ls = node.ledger_state.read().await;
        assert_eq!(
            ls.tip.point,
            Point::Specific(SlotNo(snapshot_tip.0), snapshot_tip.1),
            "the ledger comes back at the snapshot"
        );
        // The store's last flush was after the spend; opening the node
        // restored it to the ledger snapshot.
        assert!(
            ls.utxo.utxo_set.contains(&input),
            "Node::new must restore the store to the ledger snapshot's tip"
        );
        assert!(ls.utxo.utxo_set.store_is_paired());
    }
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    node.replay_ledger_from_storage(shutdown_rx).await;

    assert_eq!(
        node.ledger_state.read().await.tip.point,
        spend_point,
        "the honest spend re-applies on replay"
    );
    assert!(!node
        .ledger_state
        .read()
        .await
        .utxo
        .utxo_set
        .contains(&input));
    assert_eq!(
        node.chain_db.read().await.get_tip().point,
        spend_point,
        "chain kept"
    );
    let handle = node.chain_sel_handle.as_ref().expect("chain sel");
    assert!(
        handle
            .invalid_cache
            .write()
            .await
            .get(spend.hash())
            .is_none(),
        "the honest block must not be cached as invalid"
    );
}

/// Copy a database tree as a crash leaves it, without the process locks.
pub(super) fn copy_crash_image(src: &std::path::Path, dst: &std::path::Path) {
    for entry in std::fs::read_dir(src).expect("read dir") {
        let entry = entry.expect("entry");
        let to = dst.join(entry.file_name());
        if entry.file_type().expect("type").is_dir() {
            std::fs::create_dir_all(&to).expect("mkdir");
            copy_crash_image(&entry.path(), &to);
        } else if entry.file_name() != "lock" {
            std::fs::copy(entry.path(), &to).expect("copy");
        }
    }
}

// ---------------------------------------------------------------------------
// Chunk replay stops at a block it cannot decode
// ---------------------------------------------------------------------------

/// [`extend`], returning the block's bytes too.
pub(super) async fn extend_with_bytes(
    h: &mut Harness,
    from_slot: u64,
    block_no: u64,
    prev: Hash32,
) -> (u64, Hash32, Vec<u8>) {
    let (slot, cbor) = h
        .honest_leader_block(Era::Conway, PV, from_slot, from_slot + 200, block_no, prev)
        .await;
    let block = h.deliver(&cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(slot), *block.hash()),
        "block {block_no} must apply"
    );
    (slot, *block.hash(), cbor)
}

/// How many blocks the crash image holds past the ledger snapshot.
const PAST: usize = 8;

/// A database as a crash leaves it, with the ledger behind the chain: the
/// ledger snapshot is [`PAST`] blocks old, and those blocks are in the
/// ImmutableDB's chunk files (all but the last k = 2, which the ChainDB keeps
/// volatile). Returns the image, the snapshot tip and the blocks after it as
/// `(slot, hash, bytes)`.
async fn crash_image_with_the_ledger_behind() -> (
    tempfile::TempDir,
    (u64, Hash32),
    Vec<(u64, Hash32, Vec<u8>)>,
) {
    crate::node::era_tag_tests::retain_volatile_blocks(2);
    let mut h = Harness::new_with(PV, 2, lsm_storage()).await;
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
    h.node.save_ledger_snapshot().await;
    let snapshot_tip = tip;
    let mut past = Vec::new();
    for _ in 0..PAST {
        block_no += 1;
        let (slot, hash, cbor) = extend_with_bytes(&mut h, tip.0 + 1, block_no, tip.1).await;
        tip = (slot, hash);
        past.push((slot, hash, cbor));
        h.node.run_background_maintenance().await;
    }
    super::utxo_pairing_tests::flush_store(&h.node).await;
    {
        let mut db = h.node.chain_db.write().await;
        db.persist().expect("persist ImmutableDB");
        db.sync_volatile_wal().expect("sync VolatileDB WAL");
    }
    let crash = tempfile::tempdir().expect("tempdir");
    copy_crash_image(h.dir.path(), crash.path());
    drop(h);
    (crash, snapshot_tip, past)
}

/// The chunk file under `db` that holds `bytes`, and where.
pub(super) fn find_in_chunk_files(
    db: &std::path::Path,
    bytes: &[u8],
) -> Option<(std::path::PathBuf, usize)> {
    for entry in std::fs::read_dir(db.join("immutable")).expect("immutable dir") {
        let path = entry.expect("entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("chunk") {
            continue;
        }
        let chunk = std::fs::read(&path).expect("read chunk");
        if let Some(at) = chunk.windows(bytes.len()).position(|w| w == bytes) {
            return Some((path, at));
        }
    }
    None
}

/// Replace the era tag of the block `cbor` inside the chunk file that holds
/// it with one that names no era. The block stays one well-formed item of the
/// same length at the same offset, so the chunk layout and the secondary
/// index are untouched: only its decode fails. With `record_crc`, the index
/// entry's CRC is rewritten to match the damaged bytes, so the stored block
/// looks intact to the CRC check: the shape of a decoder that refuses a block
/// that really is on the chain.
fn make_undecodable_in_chunk_files(db: &std::path::Path, cbor: &[u8], record_crc: bool) {
    use std::io::{Seek, SeekFrom, Write};
    assert_eq!(&cbor[..2], &[0x82, 0x07], "forged Conway block");
    let (path, at) = find_in_chunk_files(db, cbor).expect("the block is in a chunk file");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("open chunk");
    f.seek(SeekFrom::Start(at as u64 + 1)).expect("seek");
    f.write_all(&[20]).expect("overwrite era tag");
    f.sync_all().expect("sync");
    if record_crc {
        let mut damaged = cbor.to_vec();
        damaged[1] = 20;
        let secondary = path.with_extension("secondary");
        let mut index = std::fs::read(&secondary).expect("secondary index");
        let entry = index
            .chunks_exact_mut(56)
            .find(|e| u64::from_be_bytes(e[0..8].try_into().unwrap()) == at as u64)
            .expect("the index lists the block");
        entry[12..16].copy_from_slice(&crc32fast::hash(&damaged).to_be_bytes());
        std::fs::write(&secondary, index).expect("rewrite index");
    }
}

/// Positive control: with the chunk files intact, startup replay brings the
/// ledger to the tip and nothing halts. Without it the test below could pass
/// because every replay halts.
#[tokio::test(flavor = "multi_thread")]
async fn chunk_replay_of_an_intact_database_reaches_the_tip() {
    let (crash, snapshot_tip, past) = crash_image_with_the_ledger_behind().await;
    let mut node = build_node(crash.path(), lsm_storage());
    assert_eq!(
        node.ledger_state.read().await.tip.point,
        Point::Specific(SlotNo(snapshot_tip.0), snapshot_tip.1),
        "the ledger comes back at the snapshot"
    );
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    node.replay_ledger_from_storage(shutdown_rx).await;

    assert!(node.ledger_halted().is_none(), "{:?}", node.ledger_halted());
    let (slot, hash, _) = past.last().unwrap();
    assert_eq!(
        node.ledger_state.read().await.tip.point,
        Point::Specific(SlotNo(*slot), *hash),
        "an intact database replays to its tip"
    );
}

/// Corrupt the third block after the snapshot in the chunk files, replay, and
/// return what the node halted with. Checks the ledger stopped at the block
/// before it.
async fn halt_message_after_corrupting_a_listed_block(record_crc: bool) -> String {
    let (crash, snapshot_tip, past) = crash_image_with_the_ledger_behind().await;
    let mut node = build_node(crash.path(), lsm_storage());
    assert_eq!(
        node.ledger_state.read().await.tip.point,
        Point::Specific(SlotNo(snapshot_tip.0), snapshot_tip.1),
        "the ledger comes back at the snapshot"
    );

    // The third block after the snapshot, with a block after it in the same
    // chunk files, so that stepping over it would be possible.
    let bad = 2;
    assert!(
        find_in_chunk_files(&crash.path().join("db"), &past[bad + 1].2).is_some(),
        "a block after the corrupted one is in a chunk file"
    );
    make_undecodable_in_chunk_files(&crash.path().join("db"), &past[bad].2, record_crc);

    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    node.replay_ledger_from_storage(shutdown_rx).await;

    let halted = node.ledger_halted().expect("the node must halt");
    let why = if record_crc {
        ["ledger halted: ", "does not decode"]
    } else {
        ["storage failure: ", "is damaged"]
    };
    assert!(why.iter().all(|w| halted.contains(w)), "{halted}");
    let (slot, hash, _) = &past[bad - 1];
    assert_eq!(
        node.ledger_state.read().await.tip.point,
        Point::Specific(SlotNo(*slot), *hash),
        "the ledger stops at the block before the undecodable one"
    );
    halted
}

/// A block that is in a chunk file, listed by its secondary index, and does
/// not decode: the ledger stops at the block before it and the node halts
/// with a re-import hint. It does not step over the block, apply the ones
/// after it, or fall through to the LSM replay that would.
#[tokio::test(flavor = "multi_thread")]
async fn chunk_replay_halts_at_a_listed_block_that_does_not_decode() {
    let halted = halt_message_after_corrupting_a_listed_block(false).await;
    assert!(
        halted.contains("mithril-import"),
        "damaged bytes: the hint is to re-import: {halted}"
    );
}

/// The same block, with the index CRC matching the stored bytes: the chunk is
/// not damaged, the decoder refused a block that is on the chain, and
/// re-importing the same bytes cannot help. The halt says to report it.
#[tokio::test(flavor = "multi_thread")]
async fn chunk_replay_halt_says_report_when_the_stored_block_is_intact() {
    let halted = halt_message_after_corrupting_a_listed_block(true).await;
    assert!(
        halted.contains("report it") && !halted.contains("mithril-import"),
        "intact bytes: the hint is to report the rejection: {halted}"
    );
}

/// The tail chunk of the ImmutableDB torn by a crash: its last block is cut
/// short, so the last secondary-index entry lists bytes the chunk no longer
/// has. Opening the database repairs both files to the verified prefix, and
/// startup replay then neither halts nor loses the blocks before the torn
/// one. Without the repair the chunk replay reads an index entry past the end
/// of the chunk and halts on an ordinary torn write.
#[tokio::test(flavor = "multi_thread")]
async fn a_torn_tail_chunk_is_repaired_on_open_and_replay_does_not_halt() {
    let (crash, snapshot_tip, past) = crash_image_with_the_ledger_behind().await;
    let immutable = crash.path().join("db").join("immutable");

    let tail = std::fs::read_dir(&immutable)
        .expect("immutable dir")
        .filter_map(|e| {
            let name = e.ok()?.file_name().to_string_lossy().into_owned();
            name.strip_suffix(".chunk")?.parse::<u64>().ok()
        })
        .max()
        .expect("a chunk file");
    let chunk_path = immutable.join(format!("{tail:05}.chunk"));
    let secondary_path = immutable.join(format!("{tail:05}.secondary"));
    let entries: Vec<Vec<u8>> = std::fs::read(&secondary_path)
        .expect("secondary index")
        .chunks_exact(56)
        .map(|e| e.to_vec())
        .collect();
    assert!(entries.len() >= 3, "the tail chunk holds several blocks");
    let last_start = u64::from_be_bytes(entries[entries.len() - 1][0..8].try_into().unwrap());
    let intact_tip: [u8; 32] = entries[entries.len() - 2][16..48].try_into().unwrap();
    let intact_tip = Hash32::from_bytes(intact_tip);
    assert_ne!(
        intact_tip, snapshot_tip.1,
        "blocks past the snapshot are intact"
    );

    // The torn write: the last block is cut inside, its index entry stays.
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&chunk_path)
        .expect("open chunk");
    file.set_len(last_start + 10).expect("tear the chunk");
    file.sync_all().expect("sync");
    drop(file);

    let mut node = build_node(crash.path(), lsm_storage());
    // Opening trimmed the INDEX as well as the data: one entry fewer, and
    // the chunk ends where the last intact block does.
    let trimmed = std::fs::read(&secondary_path).expect("secondary index");
    assert_eq!(
        trimmed.len(),
        (entries.len() - 1) * 56,
        "index entry dropped"
    );
    assert_eq!(
        std::fs::metadata(&chunk_path).unwrap().len(),
        last_start,
        "chunk truncated to the last intact block"
    );

    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    node.replay_ledger_from_storage(shutdown_rx).await;

    assert!(
        node.ledger_halted().is_none(),
        "a torn tail must not halt startup: {:?}",
        node.ledger_halted()
    );
    // The torn block is still in the VolatileDB (it is within k of the tip),
    // so the chain, and with it the ledger, loses nothing: the ledger ends
    // on the ChainDB tip, past the last intact block of the chunk.
    let tip = node.ledger_state.read().await.tip.point.clone();
    let chain_tip = node.chain_db.read().await.get_tip().point;
    assert_eq!(tip, chain_tip, "the ledger reaches the chain tip");
    assert_ne!(tip.hash().copied(), Some(snapshot_tip.1));
    let intact_slot = past
        .iter()
        .find(|b| b.1 == intact_tip)
        .map(|b| b.0)
        .expect("the intact block is one of the blocks past the snapshot");
    assert!(
        tip.slot().expect("a tip slot").0 >= intact_slot,
        "the ledger is at or past the last intact block of the chunk"
    );
}

// ---------------------------------------------------------------------------
// A ledger at the origin goes on with the chain's first block, whatever its slot
// ---------------------------------------------------------------------------

/// Store honest blocks, the first in slot 0, that the ledger, which stays at the origin,
/// has not applied: `(slot, hash)` of each.
async fn stored_from_slot_0(blocks: u64) -> (Harness, Vec<Point>) {
    let mut h = super::forge_origin_tests::leader_of_slot_0(40).await;
    let mut points = Vec::new();
    let (mut from, mut prev) = (0, Hash32::ZERO);
    for position in 1..=blocks {
        let (slot, cbor) = h
            .honest_leader_block(Era::Conway, PV, from, from + 200, position, prev)
            .await;
        store(&h, &cbor).await;
        prev = *h.decode(&cbor).expect("decodes").hash();
        points.push(Point::Specific(SlotNo(slot), prev));
        from = slot + 1;
    }
    assert_eq!(points[0].slot(), Some(SlotNo(0)), "control");
    assert_eq!(h.chain_db_tip_point().await, *points.last().unwrap());
    assert_eq!(h.ledger_tip_point().await, Point::Origin, "control");
    (h, points)
}

async fn store(h: &Harness, cbor: &[u8]) {
    let b = h.decode(cbor).expect("decodes");
    let mut db = h.node.chain_db.write().await;
    db.add_block(
        *b.hash(),
        b.slot(),
        b.block_number(),
        *b.prev_hash(),
        cbor.to_vec(),
    )
    .expect("store");
}

/// The ledger and the chain are at the last of `points`, and none is held to be invalid.
async fn assert_all_applied(h: &Harness, points: &[Point], what: &str) {
    for point in points {
        let hash = point.hash().expect("a block");
        assert!(!h.is_marked_invalid(hash).await, "{what}: {point:?}");
    }
    let tip = points.last().unwrap();
    assert_eq!(h.ledger_tip_point().await, *tip, "{what}: ledger");
    assert_eq!(h.chain_db_tip_point().await, *tip, "{what}: chain");
    assert_eq!(h.node.ledger_halted(), None, "{what}");
}

/// A restart with an empty ImmutableDB and no snapshot replays the whole chain. The first
/// block can be in slot 0, and can be all there is.
#[tokio::test(flavor = "multi_thread")]
async fn the_replay_from_the_origin_begins_with_the_block_in_slot_0() {
    for blocks in [3, 1] {
        let (mut h, points) = stored_from_slot_0(blocks).await;
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);

        h.node.replay_ledger_from_storage(shutdown_rx).await;

        assert_all_applied(&h, &points, &format!("{blocks} stored")).await;
    }
}

/// The other two ways up from the origin: over the ImmutableDB after a replay that did not
/// get there, and to the target of a chain switch.
#[tokio::test(flavor = "multi_thread")]
async fn the_ledger_is_brought_up_from_the_origin_over_the_block_in_slot_0() {
    for blocks in [3, 1] {
        let (h, points) = stored_from_slot_0(blocks).await;
        {
            let mut db = h.node.chain_db.write().await;
            db.shown()
                .flush_to_immutable_batch_retain(0, u64::MAX)
                .unwrap();
            let immutable = db.get_immutable_tip().point;
            assert_eq!(immutable, *points.last().unwrap(), "control");
        }
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        h.node.settle_chain_db_with_ledger(&shutdown_rx).await;
        assert_all_applied(&h, &points, &format!("{blocks} immutable")).await;
        // Applied without validation, the later ones reach the tip without the first.
        let counted = h.node.ledger_state.read().await.consensus.epoch_block_count;
        assert_eq!(counted, blocks, "{blocks} immutable: applied");

        let (h, points) = stored_from_slot_0(blocks).await;
        let target = points.last().unwrap();
        assert!(h.node.handle_ledger_rollback(target).await);
        assert_all_applied(&h, &points, &format!("bridge over {blocks}")).await;
    }
}

/// Preprod's own first blocks: the boundary block of epoch 0, in slot 0, and what follows.
#[tokio::test(flavor = "multi_thread")]
async fn the_replay_from_the_origin_begins_with_the_byron_boundary_block() {
    let mut h = super::block_no_tests::preprod_harness().await;
    let mut points = Vec::new();
    for cbor in &super::block_no_tests::preprod_byron_era()[..5] {
        let block = h.decode(cbor).expect("decodes");
        store(&h, cbor).await;
        points.push(Point::Specific(block.slot(), *block.hash()));
    }
    assert_eq!(points[0].slot(), Some(SlotNo(0)), "control");
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);

    h.node.replay_ledger_from_storage(shutdown_rx).await;

    assert_all_applied(&h, &points, "preprod").await;
}
