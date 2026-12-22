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
use super::era_tag_tests::{build_node, try_build_node, Harness, EPOCH_LENGTH};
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
    // All of it in epoch 0, or the pool's stake would be gone at the second chunk.
    let long_epoch = |genesis: String| {
        let from = format!("\"epochLength\": {EPOCH_LENGTH},");
        assert!(genesis.contains(&from));
        genesis.replace(&from, "\"epochLength\": 100000,")
    };
    let mut h = Harness::new_with_genesis(PV, 2, storage.clone(), long_epoch).await;
    h.node.volatile_retain_override = Some(2);
    let mut tip = extend(&mut h, SECOND_CHUNK - 60, 1, Hash32::ZERO).await;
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
    fund(&h, &[1]).await;
    h.node.save_ledger_snapshot().await;

    let mut chain: Vec<Stored> = Vec::new();
    for n in 0..12 {
        block_no += 1;
        let second_chunk = if n < 6 { 0 } else { SECOND_CHUNK };
        let (from, prev) = (second_chunk.max(tip.0 + 5), tip.1);
        let (slot, mut cbor) = h
            .honest_leader_block(Era::Conway, PV, from, from + 200, block_no, prev)
            .await;
        if n == 1 {
            let tx = signed_spend(&spender(), input(1), COIN + FEE);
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
        h.node.run_background_maintenance().await;
    }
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
    assert_eq!(chunk(&chain[1]), Some(0), "control: in the first chunk");
    assert_eq!(chunk(&chain[8]), Some(1), "control: in the second chunk");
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

/// Every chunk and index file with its bytes.
fn chunk_files(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files: Vec<_> = std::fs::read_dir(dir.join("db/immutable"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .is_some_and(|e| e == "chunk" || e == "secondary")
        })
        .map(|p| (p.clone(), std::fs::read(&p).unwrap()))
        .collect();
    files.sort();
    files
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

    let undamaged = {
        let dir = copy_of(clean.path());
        let mut node = build_node(dir.path(), storage.clone());
        assert!(
            node.ledger_state.read().await.tip.point.slot() < Some(SlotNo(chain[0].slot)),
            "control: the blocks are replayed"
        );
        start(&mut node).await.expect("an undamaged start");
        let tip = node.ledger_state.read().await.tip.point.clone();
        assert_eq!(tip, chain.last().unwrap().point());
        ledger(&node).await
    };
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

            // The start with the clean marker does not see it; the replay does.
            let mut node = build_node(dir.path(), storage.clone());
            let err = start(&mut node).await.expect_err(&what);
            assert!(err.contains("storage failure: "), "{what}: {err}");
            assert!(err.contains(&format!("chunk {chunk:05}")), "{what}: {err}");
            assert_eq!(
                node.ledger_state.read().await.tip.point,
                chain[0].point(),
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
            let dir = copy_of(dir.path());
            let mut node = build_node(dir.path(), storage.clone());
            assert_eq!(
                node.chain_db.read().await.get_immutable_tip_point(),
                Some(chain[0].point()),
                "{what}: the chain ends before the damage"
            );
            // Without the blocks it stands there and is well.
            {
                let dir = copy_of(dir.path());
                std::fs::remove_dir_all(dir.path().join("db/volatile")).unwrap();
                let mut node = build_node(dir.path(), storage.clone());
                start(&mut node).await.expect("a start on the cut chain");
                assert_eq!(
                    node.ledger_state.read().await.tip.point,
                    chain[0].point(),
                    "{what}"
                );
            }
            // A peer's copies of the blocks that are gone.
            {
                let mut db = node.chain_db.write().await;
                for b in chain.iter().skip(1) {
                    if db.has_block(&b.hash) {
                        continue;
                    }
                    let (slot, no) = (SlotNo(b.slot), BlockNo(b.block_no));
                    db.add_block(b.hash, slot, no, b.prev, b.cbor.clone())
                        .expect("taken");
                }
            }
            start(&mut node)
                .await
                .unwrap_or_else(|e| panic!("{what}: {e}"));
            let repaired = ledger(&node).await;
            let differs: Vec<_> = undamaged
                .iter()
                .zip(&repaired)
                .filter(|(a, b)| a != b)
                .take(5)
                .collect();
            assert!(repaired == undamaged, "{what}: {differs:#?}");
        }
    }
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

/// An era tag that no era has. The header can still be read.
const NO_ERA: u8 = 20;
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
    let (mut dir, chain) = image(&storage).await;
    make_undecodable(dir.path(), &chain[1], NO_ERA, true);
    let files = chunk_files(dir.path());
    for checks_every_block in [false, true, true] {
        if checks_every_block {
            let _ = std::fs::remove_file(clean_marker(dir.path()));
        }
        let mut node = build_node(dir.path(), storage.clone());
        let err = start(&mut node).await.expect_err("it does not decode");
        assert!(err.contains("ledger halted: "), "{err}");
        assert!(err.contains("report it"), "{err}");
        assert_eq!(
            node.ledger_state.read().await.tip.point,
            chain[0].point(),
            "{checks_every_block}"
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
            "nothing is cut or written again (every block checked: {checks_every_block})"
        );
        dir = copy_of(dir.path());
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
