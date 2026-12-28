//! Damaged or unreadable chunk files met by the startup replay.
//!
//! The replay reads the chunk files itself, so it has to notice what a lookup of
//! the ImmutableDB would: the node stops, the database is not closed as clean, the
//! next start checks every stored block and cuts the chain at the damage, and once
//! the blocks are back the ledger is that of a node whose disk was never damaged.
//!
//! cardano-node (ouroboros-consensus 5.5.0.0): the replay streams `GetBlock`
//! (`ImmutableDB/Stream.hs`), whose `readBlock` compares the CRC and throws
//! `ChecksumMismatchError` (`ImmutableDB/Impl/Iterator.hs`); the node shuts down
//! (`Node/RethrowPolicy.hs`) and, without the clean marker, validates all chunks
//! at the next start (`Node.hs`).

use std::path::{Path, PathBuf};

use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};

use super::announce_order_tests::{fund, input};
use super::era_tag_tests::{
    close_node, pool_credentials, try_build_node, try_build_node_with_config, Harness, EPOCH_LENGTH,
};
use super::restart_rollback_tests::node_config_with;
use super::startup_replay_tests::{
    copy_crash_image, extend, find_in_chunk_files, lsm_storage, signed_spend, spender,
};
use super::Node;

const PV: u64 = 10;
const FEE: u64 = 400_000;
/// The output of the one transaction, which spends all that [`fund`] gives it.
const COIN: u64 = 10_000_000 - FEE;
/// The first slot of the second chunk: the test network has no Byron genesis, so a
/// chunk holds the default 10 * 2160 slots.
const SECOND_CHUNK: u64 = 21_600;

/// Where the chain of [`image_of`] lies.
struct Layout {
    /// k of the Byron genesis, which makes a chunk 10 * k slots; the default without one.
    byron_k: Option<u64>,
    first_slot: u64,
    end: u64,
    /// The chain ends with this many blocks from `end` on.
    after_end: usize,
}

const TWO_CHUNKS: Layout = Layout {
    byron_k: None,
    first_slot: SECOND_CHUNK - 50,
    end: SECOND_CHUNK,
    after_end: 6,
};

/// Chunks of 20 slots. The later snapshot of [`image_of`] is in the fourth one, and the
/// stored chain goes on into the next.
const SMALL_CHUNKS: Layout = Layout {
    byron_k: Some(2),
    first_slot: 1,
    end: 60,
    after_end: 12,
};

/// The node on the database in `dir`, with the genesis files that are there.
fn build_node(dir: &Path, storage: dugite_storage::StorageConfig) -> Node {
    let byron_k = dir
        .join("byron-genesis.json")
        .exists()
        .then_some(SMALL_CHUNKS.byron_k)
        .flatten();
    try_build_node_with_config(dir, storage, node_config_with(dir, byron_k))
        .expect("Node::new on a temp database")
}

/// The number of slots in a chunk of the ImmutableDB in `dir`, as recorded there.
fn chunk_size(dir: &Path) -> u64 {
    let recorded = std::fs::read_to_string(dir.join("db/immutable/chunk_size")).unwrap();
    recorded.trim().parse().unwrap()
}

struct Stored {
    slot: u64,
    hash: Hash32,
    prev: Hash32,
    block_no: u64,
    cbor: Vec<u8>,
}

impl Stored {
    fn point(&self) -> Point {
        Point::Specific(SlotNo(self.slot), self.hash)
    }
}

/// A cleanly closed database whose ledger snapshot is older than most of its
/// chain, and that chain from the first block after the snapshot. Block 1 of it
/// holds a transaction and is in the first chunk; the last blocks are in the second.
async fn image(storage: &dugite_storage::StorageConfig) -> (tempfile::TempDir, Vec<Stored>) {
    image_of(storage, false, &TWO_CHUNKS).await
}

/// [`image`] with this `layout`, and if asked for with one more ledger snapshot: at the
/// third block from `layout.end` on, which holds another transaction. The chain is the
/// same either way.
async fn image_of(
    storage: &dugite_storage::StorageConfig,
    later_snapshot: bool,
    layout: &Layout,
) -> (tempfile::TempDir, Vec<Stored>) {
    // All of it in epoch 0, or the pool's stake would be gone at the second chunk.
    let long_epoch = |genesis: String| {
        let from = format!("\"epochLength\": {EPOCH_LENGTH},");
        assert!(genesis.contains(&from));
        genesis.replace(&from, "\"epochLength\": 100000,")
    };
    let config = |dir: &Path| node_config_with(dir, layout.byron_k);
    let mut h = Harness::new_with_config(PV, 2, storage.clone(), long_epoch, config).await;
    h.node.volatile_retain_override = Some(2);
    let mut tip = extend(&mut h, layout.first_slot, 1, Hash32::ZERO).await;
    let mut block_no = 1;
    let immutable = |h: &Harness| {
        let db = h.node.chain_db.clone();
        async move { db.read().await.get_immutable_tip_point().is_some() }
    };
    while !immutable(&h).await {
        block_no += 1;
        tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
        h.node.run_background_maintenance().await;
    }
    fund(&h, &[1, 2]).await;
    h.node.save_ledger_snapshot().await;

    let mut chain: Vec<Stored> = Vec::new();
    // Without a jump to the second chunk: k = 2 lets a header be at most 12 slots after
    // the tip. The last two blocks stay out of the ImmutableDB.
    loop {
        let at_the_end = chain.iter().filter(|b| b.slot >= layout.end).count();
        if at_the_end == layout.after_end {
            break;
        }
        let n = chain.len();
        block_no += 1;
        let (from, prev) = (tip.0 + 3, tip.1);
        let (slot, mut cbor) = h
            .honest_leader_block(Era::Conway, PV, from, from + 200, block_no, prev)
            .await;
        let spent = match (n, at_the_end) {
            (1, _) => Some(1),
            (_, 2) => Some(2),
            _ => None,
        };
        if let Some(tag) = spent {
            let tx = signed_spend(&spender(), input(tag), COIN + FEE);
            cbor = h
                .forge_at_with_txs(Era::Conway, PV, slot, block_no, prev, vec![tx])
                .await;
        }
        let hash = *h.deliver(&cbor).await.hash();
        tip = (slot, hash);
        chain.push(Stored {
            slot,
            hash,
            prev,
            block_no,
            cbor,
        });
        assert_eq!(h.ledger_tip_point().await, chain[n].point(), "block {n}");
        if later_snapshot && at_the_end == 2 {
            h.node.save_ledger_snapshot().await;
        }
        h.node.run_background_maintenance().await;
    }
    super::utxo_pairing_tests::flush_store(&h.node).await;
    {
        let mut db = h.node.chain_db.write().await;
        db.persist().expect("persist");
        db.sync_volatile_wal().expect("sync");
    }
    let dir = tempfile::tempdir().expect("tempdir");
    copy_crash_image(h.dir.path(), dir.path());
    assert!(clean_marker(dir.path()).exists(), "control: closed cleanly");
    let chunk = |b: &Stored| {
        let (path, _) = find_in_chunk_files(&dir.path().join("db"), &b.cbor)?;
        path.file_stem()?.to_str()?.parse::<u64>().ok()
    };
    let before_the_end = chain.iter().filter(|b| b.slot < layout.end).count();
    assert!(before_the_end >= 4, "control: {before_the_end}");
    let slots = chunk_size(dir.path());
    assert_eq!(slots, layout.byron_k.map_or(SECOND_CHUNK, |k| 10 * k));
    for b in &chain[..chain.len() - 2] {
        assert_eq!(chunk(b), Some(b.slot / slots), "control: slot {}", b.slot);
    }
    (dir, chain)
}

fn copy_of(dir: &Path) -> tempfile::TempDir {
    let copy = tempfile::tempdir().expect("tempdir");
    copy_crash_image(dir, copy.path());
    copy
}

fn clean_marker(dir: &Path) -> PathBuf {
    dir.join("db/immutable/clean")
}

/// The name of every chunk and index file with its bytes.
fn chunk_files(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files: Vec<_> = std::fs::read_dir(dir.join("db/immutable"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .is_some_and(|e| e == "chunk" || e == "secondary")
        })
        .map(|p| (p.file_name().unwrap().into(), std::fs::read(&p).unwrap()))
        .collect();
    files.sort();
    files
}

/// The database in `dir` has the chunk files of the one in `undamaged`.
fn has_the_chunk_files(dir: &Path, undamaged: &Path, what: &str) {
    let (found, expected) = (chunk_files(dir), chunk_files(undamaged));
    let names: std::collections::BTreeSet<_> = found
        .iter()
        .chain(&expected)
        .map(|(name, _)| name)
        .collect();
    let bytes = |files: &[(PathBuf, Vec<u8>)], name: &PathBuf| {
        let file = files.iter().find(|(n, _)| n == name);
        file.map(|(_, bytes)| bytes.clone())
    };
    let mut differs = Vec::new();
    for name in names {
        match (bytes(&found, name), bytes(&expected, name)) {
            (Some(a), Some(b)) if a != b => {
                let at = a.iter().zip(&b).take_while(|(a, b)| a == b).count();
                let (len, instead_of) = (a.len(), b.len());
                differs.push(format!(
                    "{name:?}: {len} bytes instead of {instead_of}, other from offset {at}"
                ));
            }
            (Some(a), None) => differs.push(format!("{name:?}: {} bytes, not expected", a.len())),
            (None, Some(b)) => differs.push(format!("{name:?}: missing, {} bytes", b.len())),
            _ => {}
        }
    }
    assert!(found == expected, "{what}: other chunk files: {differs:#?}");
}

/// The real start, up to the end of the replay.
async fn start(node: &mut Node) -> Result<(), String> {
    node.stop_run_after_replay_for_test = true;
    node.run().await.map_err(|e| e.to_string())
}

/// Everything in the ledger state, in no particular order.
async fn ledger(node: &Node) -> Vec<String> {
    let ls = node.ledger_state.read().await;
    let mut utxo: Vec<_> = ls
        .utxo
        .utxo_set
        .iter()
        .iter()
        .map(|(i, o)| format!("{i:?} {:?} {:?}", o.address, o.value))
        .collect();
    utxo.sort();
    let mut rest: Vec<_> = [
        format!("{:#?}", ls.tip),
        format!("{:#?}", ls.epoch),
        format!("{:#?}", ls.utxo.epoch_fees),
        format!("{:#?}", ls.certs),
        format!("{:#?}", ls.gov),
        format!("{:#?}", ls.consensus),
        format!("{:#?}", ls.epochs),
    ]
    .iter()
    .flat_map(|part| part.lines().map(str::to_owned).collect::<Vec<_>>())
    .collect();
    rest.sort();
    utxo.append(&mut rest);
    utxo
}

/// `node` has the ledger `expected`, which another node's [`ledger`] is.
async fn has_the_ledger(node: &Node, expected: &[String], what: &str) {
    let found = ledger(node).await;
    let only_in = |a: &[String], b: &[String]| -> Vec<String> {
        a.iter()
            .filter(|l| !b.contains(l))
            .take(8)
            .cloned()
            .collect()
    };
    let (gone, new) = (only_in(expected, &found), only_in(&found, expected));
    assert!(
        found == expected,
        "{what}: another ledger than that of an undamaged run. {} lines instead of {}. \
         Missing: {gone:#?}, instead: {new:#?}",
        found.len(),
        expected.len()
    );
}

/// Change a byte of `block` in its chunk file. Returns the chunk.
fn damage(dir: &Path, block: &Stored, at: usize, to: u8) -> u64 {
    let (path, offset) = find_in_chunk_files(&dir.join("db"), &block.cbor).expect("stored");
    let mut data = std::fs::read(&path).unwrap();
    data[offset + at] = to;
    std::fs::write(&path, data).unwrap();
    path.file_stem().unwrap().to_str().unwrap().parse().unwrap()
}

fn last_chunk(dir: &Path) -> u64 {
    let files = chunk_files(dir);
    let last = files.last().unwrap().0.file_stem().unwrap();
    last.to_str().unwrap().parse().unwrap()
}

/// The ledger of a start on the undamaged database in `clean`.
async fn undamaged_ledger(
    clean: &Path,
    storage: &dugite_storage::StorageConfig,
    chain: &[Stored],
) -> Vec<String> {
    let dir = copy_of(clean);
    let mut node = build_node(dir.path(), storage.clone());
    assert!(
        node.ledger_state.read().await.tip.point.slot() < Some(SlotNo(chain[0].slot)),
        "control: the blocks are replayed"
    );
    start(&mut node).await.expect("an undamaged start");
    let tip = node.ledger_state.read().await.tip.point.clone();
    assert_eq!(tip, chain.last().unwrap().point());
    ledger(&node).await
}

async fn damage_is_repaired(storage: dugite_storage::StorageConfig) {
    let (clean, chain) = image(&storage).await;
    let bad = &chain[1];
    // Where the block holds the amount, and its last byte.
    let coin = [&[0x1a][..], &(COIN as u32).to_be_bytes()].concat();
    let at: Vec<usize> = (0..bad.cbor.len())
        .filter(|&i| bad.cbor[i..].starts_with(&coin))
        .collect();
    assert_eq!(at.len(), 1, "control: the amount appears once");
    let amount = at[0] + 4;

    let undamaged = undamaged_ledger(clean.path(), &storage, &chain).await;
    assert!(
        undamaged.iter().any(|l| l.contains(&COIN.to_string())),
        "control: the amount is in the ledger"
    );

    // The amount with one bit changed, and a byte that is no CBOR.
    for (what, at, to) in [
        ("an amount", amount, bad.cbor[amount] ^ 1),
        ("the CBOR", 2, 0xff),
    ] {
        let mut changed = bad.cbor.clone();
        changed[at] = to;
        assert_eq!(
            dugite_serialization::decode_block_minimal(&changed).is_ok(),
            what == "an amount",
            "control: {what}"
        );
        for blocks_in_the_log in [true, false] {
            let what = format!("{what}, in the log: {blocks_in_the_log}");
            let dir = copy_of(clean.path());
            if !blocks_in_the_log {
                std::fs::remove_dir_all(dir.path().join("db/volatile")).unwrap();
            }
            let chunk = damage(dir.path(), bad, at, to);
            assert!(chunk < last_chunk(dir.path()), "control: an older chunk");

            let gone =
                stops_and_is_repaired(dir, &storage, &chain, 1, chunk, &undamaged, &what).await;
            some_are_gone(gone, &chain[1..], blocks_in_the_log, &what);
        }
    }
}

/// `dir` holds a database with a clean marker whose stored chain is good up to the
/// block before `chain[bad]`. The first start halts there and names `chunk`; the next
/// one cuts the chain there, and goes on with the blocks that are gone or without them.
/// Returns how many are gone.
async fn stops_and_is_repaired(
    dir: tempfile::TempDir,
    storage: &dugite_storage::StorageConfig,
    chain: &[Stored],
    bad: usize,
    chunk: u64,
    undamaged: &[String],
    what: &str,
) -> usize {
    let good = chain[bad - 1].point();
    assert!(clean_marker(dir.path()).exists(), "control: {what}");

    // The start with the clean marker does not see it; the replay does.
    let mut node = build_node(dir.path(), storage.clone());
    let err = start(&mut node).await.expect_err(what);
    assert!(err.contains("storage failure: "), "{what}: {err}");
    assert!(err.contains(&format!("chunk {chunk:05}")), "{what}: {err}");
    assert_eq!(
        node.ledger_state.read().await.tip.point,
        good,
        "{what}: the ledger is at the block before the damage"
    );
    assert!(
        !clean_marker(dir.path()).exists(),
        "{what}: a killed process leaves no marker either"
    );
    node.flush_chain_db_for_shutdown().await;
    drop(node);
    assert!(
        !clean_marker(dir.path()).exists(),
        "{what}: not closed as clean"
    );

    // The next start cuts the chain there.
    is_cut_and_goes_on(copy_of(dir.path()), storage, chain, bad, undamaged, what).await
}

/// The node on the database in `dir`, whose chain was cut, gets the blocks that are gone
/// from a peer, and no others: BlockFetch asks for none that is stored. Blocks it still
/// has behind the gap are selected and applied when the last missing one arrives. Its
/// ledger is then that of an undamaged run, and a restart does not change it. Returns how
/// many blocks were gone: none, if the VolatileDB's log still had them all.
async fn a_peer_sends_what_is_gone(
    dir: tempfile::TempDir,
    storage: &dugite_storage::StorageConfig,
    chain: &[Stored],
    undamaged: &[String],
    what: &str,
) -> usize {
    let node = build_node(dir.path(), storage.clone());
    let mut h = super::write_failure_tests::started(node, dir).await;
    let last = chain.last().unwrap().point();
    let gone: Vec<&Stored> = {
        let db = h.node.chain_db.read().await;
        chain.iter().filter(|b| !db.has_block(&b.hash)).collect()
    };
    let is_whole = h.chain_db_tip_point().await == last;
    assert_eq!(is_whole, gone.is_empty(), "{what}: {} gone", gone.len());
    for b in &gone {
        h.deliver(&b.cbor).await;
    }
    assert_eq!(h.chain_db_tip_point().await, last, "{what}");
    assert_eq!(h.ledger_tip_point().await, last, "{what}");
    has_the_ledger(&h.node, undamaged, what).await;

    h.node.flush_chain_db_for_shutdown().await;
    let Harness { node, dir, .. } = h;
    close_node(node).await;
    let mut node = build_node(dir.path(), storage.clone());
    start(&mut node)
        .await
        .unwrap_or_else(|e| panic!("{what}, after a restart: {e}"));
    has_the_ledger(&node, undamaged, &format!("{what}, after a restart")).await;
    gone.len()
}

/// Blocks came from the peer: all of `cut` when there was no log, and some with it.
fn some_are_gone(gone: usize, cut: &[Stored], blocks_in_the_log: bool, what: &str) {
    assert!(gone > 0, "{what}: control");
    if !blocks_in_the_log {
        assert_eq!(gone, cut.len(), "{what}: control");
    }
}

/// Opening the database in `dir` cuts its chain before `chain[bad]`. The start goes on
/// with the blocks that are gone, to the ledger of an undamaged run, or without them.
/// Returns how many are gone.
async fn is_cut_and_goes_on(
    dir: tempfile::TempDir,
    storage: &dugite_storage::StorageConfig,
    chain: &[Stored],
    bad: usize,
    undamaged: &[String],
    what: &str,
) -> usize {
    let good = chain[bad - 1].point();
    let node = build_node(dir.path(), storage.clone());
    assert_eq!(
        node.chain_db.read().await.get_immutable_tip_point(),
        Some(good.clone()),
        "{what}: the chain ends before the damage"
    );
    // Without the blocks it stands there and is well.
    {
        let dir = copy_of(dir.path());
        std::fs::remove_dir_all(dir.path().join("db/volatile")).unwrap();
        let mut node = build_node(dir.path(), storage.clone());
        start(&mut node).await.expect("a start on the cut chain");
        assert_eq!(node.ledger_state.read().await.tip.point, good, "{what}");
    }
    close_node(node).await;
    a_peer_sends_what_is_gone(dir, storage, chain, undamaged, what).await
}

#[tokio::test(flavor = "multi_thread")]
async fn damage_met_by_the_replay_is_repaired_by_the_next_start_lsm() {
    damage_is_repaired(lsm_storage()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn damage_met_by_the_replay_is_repaired_by_the_next_start_in_memory() {
    let mut storage = dugite_storage::StorageConfig::default();
    storage.utxo.backend = dugite_storage::UtxoBackend::InMemory;
    damage_is_repaired(storage).await;
}

/// Write the ImmutableDB in `dir` again without the blocks `lost`, as dugite v2.8.0 and
/// older left blocks out: every other block is intact and indexed, and the database
/// is closed as clean.
fn leave_out(dir: &Path, lost: &[Stored]) {
    let immutable = dir.join("db/immutable");
    let slots = chunk_size(dir);
    let mut blocks = Vec::new();
    crate::mithril::replay_from_chunk_files(&immutable, 0, 0, |cbor| {
        blocks.push(cbor.to_vec());
        Ok(())
    })
    .unwrap();
    let before = blocks.len();
    blocks.retain(|cbor| lost.iter().all(|b| *cbor != b.cbor));
    assert_eq!(blocks.len(), before - lost.len(), "control: stored once");
    std::fs::remove_dir_all(&immutable).unwrap();
    std::fs::create_dir(&immutable).unwrap();
    let mut db = dugite_storage::ImmutableDB::open_for_writing(&immutable, slots).unwrap();
    for cbor in &blocks {
        let b = dugite_serialization::decode_block_minimal(cbor).unwrap();
        db.append_block(b.slot().0, b.block_number().0, b.hash(), cbor, false)
            .unwrap();
    }
    db.flush().unwrap();
    drop(db);
    assert!(clean_marker(dir).exists(), "control: closed as clean");
}

/// Two stored blocks with one missing between them. Each of them is intact, so no
/// checksum shows it. Within an older chunk the replay meets the gap and halts. In the
/// last chunk, and between two chunks, every open looks for one, whatever the clean
/// marker says, so the first start cuts the chain and does not halt.
async fn a_gap_is_repaired(storage: dugite_storage::StorageConfig) {
    let (clean, chain) = image(&storage).await;
    let undamaged = undamaged_ledger(clean.path(), &storage, &chain).await;
    let second = chain.iter().position(|b| b.slot >= SECOND_CHUNK).unwrap();
    for (lost, halts_in) in [
        (2, Some(0)),
        (second + 1, None),
        (second - 1, None),
        (second, None),
    ] {
        for blocks_in_the_log in [true, false] {
            let what = format!("without block {lost}, in the log: {blocks_in_the_log}");
            let dir = copy_of(clean.path());
            if !blocks_in_the_log {
                std::fs::remove_dir_all(dir.path().join("db/volatile")).unwrap();
            }
            leave_out(dir.path(), &chain[lost..=lost]);
            let gone = match halts_in {
                Some(chunk) => {
                    stops_and_is_repaired(dir, &storage, &chain, lost, chunk, &undamaged, &what)
                        .await
                }
                None => is_cut_and_goes_on(dir, &storage, &chain, lost, &undamaged, &what).await,
            };
            // The log goes back into the last chunk, but not to the block in the older one.
            if halts_in.is_some() || !blocks_in_the_log {
                some_are_gone(gone, &chain[lost..], blocks_in_the_log, &what);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_gap_met_by_the_replay_is_repaired_by_the_next_start_lsm() {
    a_gap_is_repaired(lsm_storage()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_gap_met_by_the_replay_is_repaired_by_the_next_start_in_memory() {
    let mut storage = dugite_storage::StorageConfig::default();
    storage.utxo.backend = dugite_storage::UtxoBackend::InMemory;
    a_gap_is_repaired(storage).await;
}

/// A gap behind the ledger's tip: the ledger and the UTxO store come from a snapshot
/// above it, which has applied the missing block and a transaction after it. The start
/// that cuts the chain must use neither, but the older snapshot of both.
async fn a_gap_behind_the_ledger_is_repaired(storage: dugite_storage::StorageConfig) {
    let (clean, chain) = image_of(&storage, false, &SMALL_CHUNKS).await;
    let (later, same) = image_of(&storage, true, &SMALL_CHUNKS).await;
    assert!(
        chain.iter().map(|b| b.hash).eq(same.iter().map(|b| b.hash)),
        "control: one chain"
    );
    let from = chain
        .iter()
        .position(|b| b.slot >= SMALL_CHUNKS.end)
        .unwrap();
    // The snapshot is at `lost + 1`, and all but the last two blocks are in the chunks.
    let lost = from + 1;
    // The replay starts in the ledger's chunk. In the last one the open finds the gap.
    let slots = chunk_size(clean.path());
    let chunk = |i: usize| chain[i].slot / slots;
    assert_eq!(chunk(lost), chunk(lost + 1), "control: the ledger's chunk");
    assert!(
        chunk(lost) < last_chunk(clean.path()),
        "control: an older one"
    );
    let good = chain[lost - 1].point();
    let undamaged = undamaged_ledger(clean.path(), &storage, &chain).await;
    // An undamaged database that ends where the damaged one is cut.
    let at_the_cut = {
        let dir = copy_of(clean.path());
        std::fs::remove_dir_all(dir.path().join("db/volatile")).unwrap();
        leave_out(dir.path(), &chain[lost..chain.len() - 2]);
        let mut node = build_node(dir.path(), storage.clone());
        start(&mut node).await.expect("a shorter chain");
        assert_eq!(node.ledger_state.read().await.tip.point, good);
        ledger(&node).await
    };
    let unspent = format!("{:?}", input(2));
    let spent_in = |ledger: &[String]| !ledger.iter().any(|l| l.contains(&unspent));
    assert!(!spent_in(&at_the_cut), "control: the later transaction");
    assert!(spent_in(&undamaged), "control: the later transaction");

    let dir = copy_of(later.path());
    leave_out(dir.path(), &chain[lost..=lost]);
    let mut node = build_node(dir.path(), storage.clone());
    assert_eq!(
        node.ledger_state.read().await.tip.point,
        chain[lost + 1].point(),
        "control: the ledger starts above the gap"
    );
    let err = start(&mut node).await.expect_err("the gap");
    assert!(err.contains("storage failure: "), "{err}");
    assert!(err.contains("has a gap"), "{err}");
    assert!(!clean_marker(dir.path()).exists());
    node.flush_chain_db_for_shutdown().await;
    close_node(node).await;

    // Cut, without the blocks after it.
    let cut = copy_of(dir.path());
    std::fs::remove_dir_all(cut.path().join("db/volatile")).unwrap();
    let mut node = build_node(cut.path(), storage.clone());
    assert_eq!(
        node.chain_db.read().await.get_immutable_tip_point(),
        Some(good.clone())
    );
    start(&mut node).await.expect("a start on the cut chain");
    assert_eq!(node.ledger_state.read().await.tip.point, good);
    has_the_ledger(&node, &at_the_cut, "up to the cut").await;
    drop(node);

    // Cut, and the blocks come back. The last two are still stored, behind the gap.
    let node = build_node(dir.path(), storage.clone());
    let kept = |b: &Stored| node.chain_db.try_read().unwrap().has_block(&b.hash);
    let stored: Vec<bool> = chain[lost..].iter().map(kept).collect();
    let gone = stored.len() - 2;
    assert!(gone > 0 && stored[..gone].iter().all(|s| !s), "{stored:?}");
    assert_eq!(stored[gone..], [true; 2], "kept behind the gap");
    close_node(node).await;
    let what = "with the blocks";
    let sent = a_peer_sends_what_is_gone(dir, &storage, &chain, &undamaged, what).await;
    assert_eq!(sent, gone, "{what}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_gap_behind_the_ledger_is_repaired_from_an_older_snapshot_lsm() {
    a_gap_behind_the_ledger_is_repaired(lsm_storage()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_gap_behind_the_ledger_is_repaired_from_an_older_snapshot_in_memory() {
    let mut storage = dugite_storage::StorageConfig::default();
    storage.utxo.backend = dugite_storage::UtxoBackend::InMemory;
    a_gap_behind_the_ledger_is_repaired(storage).await;
}

/// A database as v2.8.0 left it: a block is missing, the index fits what is there, and
/// the clean marker is an empty file. The first start checks every block, cuts the chain
/// at the gap and replays up to it. It does not halt, and it goes on from there.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_of_an_older_version_with_a_gap_starts_without_a_halt() {
    let storage = lsm_storage();
    let (clean, chain) = image(&storage).await;
    let undamaged = undamaged_ledger(clean.path(), &storage, &chain).await;
    let second = chain.iter().position(|b| b.slot >= SECOND_CHUNK).unwrap();
    for lost in [2, second - 1, second] {
        let dir = copy_of(clean.path());
        std::fs::remove_dir_all(dir.path().join("db/volatile")).unwrap();
        leave_out(dir.path(), &chain[lost..=lost]);
        std::fs::write(clean_marker(dir.path()), b"").unwrap();
        assert!(dir.path().join("db/immutable/tip.meta").exists());
        let good = chain[lost - 1].point();

        let mut node = build_node(dir.path(), storage.clone());
        assert_eq!(
            node.chain_db.read().await.get_immutable_tip_point(),
            Some(good.clone()),
            "without block {lost}: the chain ends before the gap"
        );
        start(&mut node)
            .await
            .unwrap_or_else(|e| panic!("without block {lost}: {e}"));
        assert_eq!(node.ledger_halted(), None);
        assert_eq!(node.ledger_state.read().await.tip.point, good);
        node.flush_chain_db_for_shutdown().await;
        drop(node);
        assert!(clean_marker(dir.path()).exists(), "closed as clean");

        // The blocks after it come from a peer.
        let dir = copy_of(dir.path());
        let mut node = build_node(dir.path(), storage.clone());
        {
            let mut db = node.chain_db.write().await;
            assert_eq!(db.get_immutable_tip_point(), Some(good));
            for b in &chain[lost..] {
                let (slot, no) = (SlotNo(b.slot), BlockNo(b.block_no));
                db.add_block(b.hash, slot, no, b.prev, b.cbor.clone())
                    .expect("taken");
            }
        }
        start(&mut node)
            .await
            .unwrap_or_else(|e| panic!("without block {lost}, second start: {e}"));
        has_the_ledger(&node, &undamaged, &format!("without block {lost}")).await;
    }
}

/// What an upgrade finds after a Mithril import by v2.8.0: only chunk files, a gap in an
/// older chunk or between two older ones, a ledger snapshot above it, and an empty clean
/// marker. The first start cuts the chain, leaves the snapshot aside and replays up to
/// the cut; the second one finds nothing to do; then a peer sends the next blocks.
async fn an_upgrade_with_a_gap_far_below_the_tip(storage: dugite_storage::StorageConfig) {
    let (clean, chain) = image_of(&storage, false, &SMALL_CHUNKS).await;
    let (later, same) = image_of(&storage, true, &SMALL_CHUNKS).await;
    assert!(
        chain.iter().map(|b| b.hash).eq(same.iter().map(|b| b.hash)),
        "control: one chain"
    );
    let undamaged = undamaged_ledger(clean.path(), &storage, &chain).await;
    let slots = chunk_size(clean.path());
    let chunk = |i: usize| chain[i].slot / slots;
    let stored = chain.len() - 2;
    // The first block of the third chunk.
    let third = (0..chain.len()).find(|&i| chunk(i) == 2).unwrap();
    assert_eq!(chunk(third - 1), 1, "control: the second chunk has blocks");
    assert_eq!(chunk(third + 2), 2, "control: the third chunk has three");
    assert!(last_chunk(clean.path()) > 2, "control: not the last chunk");
    let snapshot = chain
        .iter()
        .position(|b| b.slot >= SMALL_CHUNKS.end)
        .unwrap()
        + 2;
    assert!(third + 2 < snapshot && snapshot < stored, "control");
    {
        let dir = copy_of(later.path());
        let node = build_node(dir.path(), storage.clone());
        assert_eq!(
            node.ledger_state.read().await.tip.point,
            chain[snapshot].point(),
            "control: without a gap the later snapshot is taken"
        );
    }

    for (what, gone) in [
        ("the last block of a chunk", third - 1..third),
        ("the first block of a chunk", third..third + 1),
        ("both sides of a border", third - 1..third + 1),
        ("a block inside a chunk", third + 1..third + 2),
    ] {
        let good = chain[gone.start - 1].point();
        // An undamaged database that ends where the damaged one is cut, at its first and
        // second start. The second has nothing to replay, and the snapshot it loads does
        // not hold the reward fold in flight (`InFlightFold`): that is rebuilt with the
        // next block.
        let at_the_cut = {
            let dir = copy_of(clean.path());
            std::fs::remove_dir_all(dir.path().join("db/volatile")).unwrap();
            leave_out(dir.path(), &chain[gone.start..stored]);
            let mut starts = Vec::new();
            for _ in 0..2 {
                let mut node = build_node(dir.path(), storage.clone());
                start(&mut node).await.expect("a shorter chain");
                assert_eq!(node.ledger_state.read().await.tip.point, good);
                starts.push(ledger(&node).await);
                node.flush_chain_db_for_shutdown().await;
                close_node(node).await;
            }
            starts
        };
        assert!(!at_the_cut.contains(&undamaged), "control: {what}");

        let dir = copy_of(later.path());
        std::fs::remove_dir_all(dir.path().join("db/volatile")).unwrap();
        leave_out(dir.path(), &chain[gone.clone()]);
        std::fs::write(clean_marker(dir.path()), b"").unwrap();

        // The first start after the upgrade, and the second.
        let mut after_the_first = None;
        for (n, expected) in ["first", "second"].into_iter().zip(&at_the_cut) {
            let what = format!("without {what}, {n} start");
            let mut node = build_node(dir.path(), storage.clone());
            assert_eq!(
                node.chain_db.read().await.get_immutable_tip_point(),
                Some(good.clone()),
                "{what}: the chain ends before the gap"
            );
            assert_eq!(
                node.ledger_state.read().await.tip.point == good,
                n == "second",
                "{what}: only the first one has blocks to replay"
            );
            start(&mut node)
                .await
                .unwrap_or_else(|e| panic!("{what}: {e}"));
            assert_eq!(node.ledger_halted(), None, "{what}");
            assert_eq!(node.ledger_state.read().await.tip.point, good, "{what}");
            has_the_ledger(&node, expected, &format!("{what}, up to the cut")).await;
            node.flush_chain_db_for_shutdown().await;
            close_node(node).await;
            let marker = std::fs::read(clean_marker(dir.path())).expect("closed as clean");
            assert!(!marker.is_empty(), "{what}: this version's marker");
            let files = chunk_files(dir.path());
            if let Some(before) = after_the_first.replace(files.clone()) {
                assert!(before == files, "{what}: nothing to do");
            }
        }

        // A running node, and a peer that sends what is missing.
        let image = copy_of(dir.path());
        let mut node = build_node(image.path(), storage.clone());
        start(&mut node).await.expect("a start");
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let (peer_tx, peer_rx) = tokio::sync::mpsc::channel(16);
        node.fetched_blocks_rx = Some(rx);
        node.peer_failure_tx = Some(peer_tx);
        node.volatile_retain_override = Some(2);
        let mut h = Harness {
            node,
            creds: pool_credentials().0,
            tx,
            peer_rx,
            dir: image,
        };
        for b in &chain[gone.start..] {
            h.deliver(&b.cbor).await;
            assert_eq!(h.ledger_tip_point().await, b.point(), "without {what}");
            h.node.run_background_maintenance().await;
        }
        has_the_ledger(&h.node, &undamaged, &format!("without {what}")).await;
        h.node.flush_chain_db_for_shutdown().await;
        let dir = copy_of(h.dir.path());
        drop(h);
        has_the_chunk_files(dir.path(), clean.path(), &format!("without {what}"));
        let mut node = build_node(dir.path(), storage.clone());
        start(&mut node).await.expect("a start on the whole chain");
        has_the_ledger(&node, &undamaged, &format!("without {what}: again")).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upgrade_with_a_gap_far_below_the_tip_starts_and_goes_on_lsm() {
    an_upgrade_with_a_gap_far_below_the_tip(lsm_storage()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upgrade_with_a_gap_far_below_the_tip_starts_and_goes_on_in_memory() {
    let mut storage = dugite_storage::StorageConfig::default();
    storage.utxo.backend = dugite_storage::UtxoBackend::InMemory;
    an_upgrade_with_a_gap_far_below_the_tip(storage).await;
}

/// A block that does not apply, on a stored chain without a gap, is a fault of the
/// ledger: the clean marker stays and nothing is cut.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_that_does_not_apply_is_no_damage_of_the_storage() {
    let storage = lsm_storage();
    let (dir, chain) = image(&storage).await;
    let files = chunk_files(dir.path());
    let mut node = build_node(dir.path(), storage.clone());
    // No Conway block applies to a ledger in a later era.
    node.ledger_state.write().await.era = Era::Dijkstra;
    let err = start(&mut node).await.expect_err("no block applies");
    assert!(err.contains("ledger halted: "), "{err}");
    assert!(err.contains("does not apply"), "{err}");
    let noted = node.chain_db.read().await.storage_failure();
    assert!(noted.borrow().is_none());
    assert!(clean_marker(dir.path()).exists(), "the marker stays");
    drop(node);
    assert!(clean_marker(dir.path()).exists(), "the marker stays");
    assert!(chunk_files(dir.path()) == files, "nothing was cut");
    let again = copy_of(dir.path());
    let mut node = build_node(again.path(), storage);
    start(&mut node).await.expect("a ledger that is right");
    let tip = node.ledger_state.read().await.tip.point.clone();
    assert_eq!(tip, chain.last().unwrap().point());
}

/// A chunk that cannot be read stops the replay too, but is no damage: no start
/// cuts anything, and when the file can be read again the chain is all there.
#[tokio::test(flavor = "multi_thread")]
async fn a_chunk_that_cannot_be_read_stops_the_replay_and_nothing_is_cut() {
    let storage = lsm_storage();
    let (dir, chain) = image(&storage).await;
    let files = chunk_files(dir.path());
    let (path, _) = find_in_chunk_files(&dir.path().join("db"), &chain[1].cbor).unwrap();
    let aside = dir.path().join("aside");

    let mut node = build_node(dir.path(), storage.clone());
    // (A directory in its place: root reads a file without permissions.)
    std::fs::rename(&path, &aside).unwrap();
    std::fs::create_dir(&path).unwrap();
    let err = start(&mut node).await.expect_err("the chunk is unreadable");
    assert!(err.contains("storage failure: "), "{err}");
    assert!(err.contains("(os error "), "{err}");
    assert!(!clean_marker(dir.path()).exists(), "gone at once");
    drop(node);

    let again = copy_of(dir.path());
    let err = try_build_node(again.path(), storage.clone());
    let err = err.err().expect("the check cannot read it").to_string();
    assert!(err.contains("cannot check chunk"), "{err}");

    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(&aside, &path).unwrap();
    assert!(chunk_files(dir.path()) == files, "nothing was cut");
    let readable = copy_of(dir.path());
    let mut node = build_node(readable.path(), storage);
    start(&mut node).await.expect("it can be read again");
    assert_eq!(
        node.ledger_state.read().await.tip.point,
        chain.last().unwrap().point()
    );
}

/// A chunk whose index goes after the open stops the replay: without it nothing says
/// that the blocks are the ones that were stored. The next start writes the index
/// again from the blocks, and nothing is lost.
#[tokio::test(flavor = "multi_thread")]
async fn a_chunk_whose_index_is_gone_stops_the_replay_and_the_next_start_restores_it() {
    let storage = lsm_storage();
    let (clean, chain) = image(&storage).await;
    let undamaged = undamaged_ledger(clean.path(), &storage, &chain).await;
    for empty in [false, true] {
        let what = format!("an empty index: {empty}");
        let dir = copy_of(clean.path());
        let (path, _) = find_in_chunk_files(&dir.path().join("db"), &chain[1].cbor).unwrap();
        let index = path.with_extension("secondary");
        let mut node = build_node(dir.path(), storage.clone());
        std::fs::remove_file(&index).unwrap();
        if empty {
            std::fs::write(&index, b"").unwrap();
        }
        let err = start(&mut node).await.expect_err(&what);
        assert!(err.contains("storage failure: "), "{what}: {err}");
        assert!(err.contains("no secondary index"), "{what}: {err}");
        assert!(!clean_marker(dir.path()).exists(), "{what}");
        drop(node);

        let dir = copy_of(dir.path());
        let mut node = build_node(dir.path(), storage.clone());
        has_the_chunk_files(dir.path(), clean.path(), &what);
        start(&mut node).await.expect(&what);
        has_the_ledger(&node, &undamaged, &what).await;
    }
}

/// An era tag that no era has: one of a later era, for all this version knows. The header can
/// still be read.
const NO_ERA: u8 = 20;
/// The tag of a supported era, Alonzo, whose blocks have another form.
const OTHER_ERA: u8 = 5;
/// An empty byte string where the era tag belongs: CBOR, but no header is found.
const NO_TAG: u8 = 0x40;

/// Make `block` undecodable in its chunk file: `tag` in the place of its era tag. Its
/// index entry then has the CRC of the changed bytes, or none. Returns the chunk.
fn make_undecodable(dir: &Path, block: &Stored, tag: u8, with_crc: bool) -> u64 {
    let (path, offset) = find_in_chunk_files(&dir.join("db"), &block.cbor).expect("stored");
    let chunk = damage(dir, block, 1, tag);
    let mut changed = block.cbor.clone();
    changed[1] = tag;
    assert!(dugite_serialization::decode_block_minimal(&changed).is_err());
    let crc = if with_crc {
        crc32fast::hash(&changed)
    } else {
        0
    };
    let index_path = path.with_extension("secondary");
    let mut index = std::fs::read(&index_path).unwrap();
    let entry = index
        .chunks_exact_mut(56)
        .find(|e| e[..8] == (offset as u64).to_be_bytes())
        .expect("indexed");
    entry[12..16].copy_from_slice(&crc.to_be_bytes());
    std::fs::write(&index_path, index).unwrap();
    chunk
}

/// A block that is intact by its CRC and that this node cannot decode is a fault
/// of the decoder. A deliberate difference from cardano-node, which cuts the chain
/// at it (`ParseError`): the peers would send the same bytes again. Every start
/// halts at it with the request to report it, and none cuts anything, also when
/// the start checks every stored block first.
#[tokio::test(flavor = "multi_thread")]
async fn an_intact_block_that_does_not_decode_halts_every_start_and_is_never_cut() {
    let storage = lsm_storage();
    let (clean, chain) = image(&storage).await;
    for tag in [OTHER_ERA, NO_TAG] {
        let mut dir = copy_of(clean.path());
        make_undecodable(dir.path(), &chain[1], tag, true);
        let files = chunk_files(dir.path());
        for checks_every_block in [false, true, true] {
            let what = format!("{tag:#x}, every block checked: {checks_every_block}");
            if checks_every_block {
                let _ = std::fs::remove_file(clean_marker(dir.path()));
            }
            let mut node = build_node(dir.path(), storage.clone());
            let err = start(&mut node).await.expect_err("it does not decode");
            assert!(err.contains("ledger halted: "), "{what}: {err}");
            assert!(err.contains("report it"), "{what}: {err}");
            assert_eq!(
                node.ledger_state.read().await.tip.point,
                chain[0].point(),
                "{what}"
            );
            assert!(node
                .chain_db
                .read()
                .await
                .storage_failure()
                .borrow()
                .is_none());
            drop(node);
            assert!(
                chunk_files(dir.path())
                    .iter()
                    .map(|f| &f.1)
                    .eq(files.iter().map(|f| &f.1)),
                "nothing is cut or written again ({what})"
            );
            dir = copy_of(dir.path());
        }
    }
}

/// An intact block of a later era is no fault of the decoder: this version does not support
/// it. A start that checks every stored block ends in the ImmutableDB, and cuts nothing. (One
/// after a clean stop looks at the end of the chain, where such blocks are.)
#[tokio::test(flavor = "multi_thread")]
async fn an_intact_block_of_an_unsupported_era_ends_the_start_and_is_never_cut() {
    let storage = lsm_storage();
    let (dir, chain) = image(&storage).await;
    make_undecodable(dir.path(), &chain[1], NO_ERA, true);
    std::fs::remove_file(clean_marker(dir.path())).unwrap();
    let files = chunk_files(dir.path());
    for _ in 0..2 {
        let config = node_config_with(dir.path(), TWO_CHUNKS.byron_k);
        let Err(refused) = try_build_node_with_config(dir.path(), storage.clone(), config) else {
            panic!("the node starts");
        };
        let text = format!("{refused:#}");
        for part in ["era tag 20", "does not support", "nothing was changed"] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(chunk_files(dir.path()) == files, "a file was changed");
    }
}

/// Without a recorded CRC nothing says that the block is intact: it is damage, and
/// the next start cuts the chain at it.
#[tokio::test(flavor = "multi_thread")]
async fn an_undecodable_block_without_a_crc_is_damage() {
    let storage = lsm_storage();
    let (clean, chain) = image(&storage).await;
    for tag in [NO_ERA, NO_TAG] {
        let dir = copy_of(clean.path());
        let chunk = make_undecodable(dir.path(), &chain[1], tag, false);
        let mut node = build_node(dir.path(), storage.clone());
        let err = start(&mut node).await.expect_err("it does not decode");
        assert!(err.contains("storage failure: "), "{tag:#x}: {err}");
        assert!(
            err.contains(&format!("chunk {chunk:05}")),
            "{tag:#x}: {err}"
        );
        drop(node);
        let dir = copy_of(dir.path());
        let node = build_node(dir.path(), storage.clone());
        assert_eq!(
            node.chain_db.read().await.get_immutable_tip_point(),
            Some(chain[0].point()),
            "{tag:#x}"
        );
    }
}

/// An error that names no chunk halts too; a shutdown request does not.
#[tokio::test(flavor = "multi_thread")]
async fn any_other_replay_error_halts_and_a_shutdown_does_not() {
    let storage = lsm_storage();
    let (dir, _) = image(&storage).await;
    let node = build_node(dir.path(), storage);
    let (tx, rx) = tokio::sync::watch::channel(true);
    let immutable = dir.path().join("db/immutable");
    node.replay_from_chunk_files(&immutable, rx.clone()).await;
    assert_eq!(node.ledger_halted(), None);
    tx.send(false).unwrap();
    node.replay_from_chunk_files(&dir.path().join("no-such-directory"), rx)
        .await;
    let halted = node.ledger_halted().expect("halted");
    assert!(halted.contains("chunk replay stopped"), "{halted}");
}
