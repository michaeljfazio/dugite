//! Where the startup chunk replay starts, and when it halts.
//!
//! cardano-node replays the ImmutableDB from the ledger snapshot's POINT,
//! exclusive (`replayStartingWith` over `streamAfterPoint`,
//! ouroboros-consensus `release-ouroboros-consensus-5.4.0.1`
//! `Storage/LedgerDB/API.hs` L678-693, `Storage/ImmutableDB/API.hs`
//! L542-576), finding the start block by slot AND hash
//! (`Impl/Iterator.hs` `getSlotInfo` L296-345). A block that does not
//! reapply, or a start block that is not there, is fatal.
//!
//! These tests drive the real `Node::replay_from_chunk_files` over chunk
//! files built with `write_test_chunk` from real chain bytes:
//! `tests/fixtures/preprod_byron_era` (the genesis EBB and the 45 main blocks
//! of preprod Byron) and `tests/fixtures/mainnet_byron_epoch_boundary` (the
//! last block of mainnet epoch 0, the epoch-1 EBB at slot 21600, and the
//! main block that shares its slot). Byron EBBs are indexed the way
//! cardano-node indexes them: the secondary entry holds the epoch number.

use dugite_primitives::block::{Point, Tip};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};
use tokio::sync::watch;

use super::byron_body_proof_tests::{genesis_ledger, PREPROD_MAGIC};
use super::era_tag_tests::Harness;
use super::sync::ChunkReplayCounts;
use crate::mithril::write_test_chunk;

const PV: u64 = 10;
const BYRON_EPOCH_LENGTH: u64 = 21_600;
const MAINNET_MAGIC: u64 = 764_824_073;

pub(super) fn preprod_byron_era() -> Vec<Vec<u8>> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/preprod_byron_era/preprod_byron_era.hex");
    std::fs::read_to_string(&p)
        .unwrap_or_else(|e| panic!("{}: {e}", p.display()))
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| hex::decode(l.trim()).expect("hex"))
        .collect()
}

fn mainnet_boundary() -> Vec<Vec<u8>> {
    let d = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/mainnet_byron_epoch_boundary");
    [
        "1_last_main_block_of_epoch0.cbor",
        "2_epoch1_ebb.cbor",
        "3_first_main_block_of_epoch1.cbor",
    ]
    .iter()
    .map(|n| std::fs::read(d.join(n)).unwrap_or_else(|e| panic!("{n}: {e}")))
    .collect()
}

fn decode(raw: &[u8]) -> dugite_primitives::block::Block {
    dugite_serialization::decode_block_minimal_with_byron_epoch_length(raw, BYRON_EPOCH_LENGTH)
        .expect("block decodes")
}

/// Lay `blocks` out as cardano-node does: one chunk per Byron epoch, an EBB
/// indexed by its epoch number, every other block by its slot.
fn write_chunks(dir: &std::path::Path, blocks: &[Vec<u8>]) {
    let mut by_chunk: std::collections::BTreeMap<u64, Vec<(u64, Vec<u8>)>> = Default::default();
    for raw in blocks {
        let b = decode(raw);
        let epoch = b.slot().0 / BYRON_EPOCH_LENGTH;
        let indexed = if b.is_byron_ebb() { epoch } else { b.slot().0 };
        by_chunk
            .entry(epoch)
            .or_default()
            .push((indexed, raw.clone()));
    }
    for (chunk, entries) in by_chunk {
        write_test_chunk(dir, chunk, &entries, true);
    }
}

/// An import that ends with an EBB: the tip's number is the EBB's own, which is
/// its predecessor's, and not the number of stored blocks.
#[test]
fn an_ebb_as_the_tip_of_an_import_has_its_predecessors_number() {
    let blocks = &mainnet_boundary()[..2];
    let dir = tempfile::tempdir().unwrap();
    let immutable = dir.path().join("immutable");
    std::fs::create_dir(&immutable).unwrap();
    write_chunks(&immutable, blocks);
    let db = dugite_storage::ChainDB::open_with_genesis_parents(
        dir.path(),
        &dugite_storage::ImmutableConfig::default(),
        10,
        BYRON_EPOCH_LENGTH,
        &[],
        super::stored_body_bound_to_header,
    )
    .unwrap();
    let [last, ebb] = [&blocks[0], &blocks[1]].map(|raw| decode(raw));
    assert!(ebb.is_byron_ebb() && !last.is_byron_ebb());
    let tip = Tip {
        point: Point::Specific(ebb.slot(), *ebb.hash()),
        block_number: last.block_number(),
    };
    assert_eq!(db.get_immutable_tip(), tip);
}

async fn byron_harness(ledger: dugite_ledger::LedgerState) -> Harness {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    h.node.byron_epoch_length = BYRON_EPOCH_LENGTH;
    *h.node.ledger_state.write().await = ledger;
    h
}

/// A preprod ledger at the genesis EBB (slot 0): genesis, then the EBB.
fn preprod_ledger_at_genesis_ebb(ebb: &[u8]) -> dugite_ledger::LedgerState {
    let mut ledger = genesis_ledger("preprod", PREPROD_MAGIC);
    ledger
        .apply_block(&decode(ebb), dugite_ledger::BlockValidationMode::ApplyOnly)
        .expect("the genesis EBB applies");
    ledger
}

/// A mainnet ledger whose tip is the epoch-1 EBB (slot 21600, block number
/// 21586). Only the tip is moved: the main block after it carries no
/// transactions, so `ApplyOnly` needs nothing else of the 21586 blocks.
fn mainnet_ledger_at(point: Point, block_no: u64) -> dugite_ledger::LedgerState {
    let mut ledger = genesis_ledger("mainnet", MAINNET_MAGIC);
    ledger.era = Era::Byron;
    ledger.tip = Tip {
        point,
        block_number: BlockNo(block_no),
    };
    ledger
}

/// A Byron EBB for `epoch` naming `prev` as its parent, `[0, ebb]`. No real
/// mainnet EBB after epoch 1 is among the fixtures; the chunk search reads
/// only its envelope and its index entry, and the ledger only its header.
fn synthetic_ebb(epoch: u64, prev: &Hash32, difficulty: u64) -> Vec<u8> {
    let mut v = vec![0x82, 0x00, 0x83, 0x85];
    v.extend_from_slice(&[0x1a, 0x2d, 0x96, 0x4a, 0x09]); // protocol magic 764824073
    v.extend_from_slice(&[0x58, 0x20]);
    v.extend_from_slice(prev.as_bytes());
    v.extend_from_slice(&[0x58, 0x20]);
    v.extend_from_slice(&[0u8; 32]); // body proof
    assert!(epoch < 24 && difficulty <= u16::MAX as u64);
    v.extend_from_slice(&[0x82, epoch as u8, 0x81, 0x19]);
    v.extend_from_slice(&(difficulty as u16).to_be_bytes());
    v.extend_from_slice(&[0x81, 0xa0]); // extra data
    v.push(0x80); // body: no stakeholders
    v.extend_from_slice(&[0x81, 0xa0]); // extra
    v
}

async fn replay(h: &Harness, dir: &std::path::Path) -> ChunkReplayCounts {
    let (_tx, rx) = watch::channel(false);
    h.node.replay_from_chunk_files(dir, rx).await
}

fn ledger_snapshot_files(h: &Harness) -> usize {
    super::start_point::ledger_snapshot_files(&h.node.database_path).len()
}

/// (a) Ledger at the slot-0 genesis EBB: the EBB is passed over, the 45 main
/// blocks are applied, nothing fails and nothing halts.
#[tokio::test(flavor = "multi_thread")]
async fn ledger_at_the_genesis_ebb_skips_it_and_applies_the_rest() {
    let raw = preprod_byron_era();
    assert_eq!(raw.len(), 46);
    assert!(decode(&raw[0]).is_byron_ebb());
    let h = byron_harness(preprod_ledger_at_genesis_ebb(&raw[0])).await;
    let chunks = tempfile::tempdir().unwrap();
    write_chunks(chunks.path(), &raw);

    let counts = replay(&h, chunks.path()).await;

    assert_eq!(h.node.ledger_halted(), None);
    assert_eq!(
        counts,
        ChunkReplayCounts {
            applied: 45,
            skipped: 1
        }
    );
    let last = decode(&raw[45]);
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(last.slot(), *last.hash())
    );
}

/// (b) Ledger at the mainnet epoch-1 EBB at slot 21600: the main block that
/// shares slot 21600 is applied.
#[tokio::test(flavor = "multi_thread")]
async fn ledger_at_a_mid_chain_ebb_applies_the_main_block_at_its_slot() {
    let raw = mainnet_boundary();
    let blocks: Vec<_> = raw.iter().map(|b| decode(b)).collect();
    assert!(blocks[1].is_byron_ebb());
    assert_eq!(blocks[1].slot(), blocks[2].slot());
    let ebb = Point::Specific(blocks[1].slot(), *blocks[1].hash());
    let h = byron_harness(mainnet_ledger_at(ebb, 21_586)).await;
    let chunks = tempfile::tempdir().unwrap();
    write_chunks(chunks.path(), &raw);

    let counts = replay(&h, chunks.path()).await;

    assert_eq!(h.node.ledger_halted(), None);
    assert_eq!(
        counts,
        ChunkReplayCounts {
            applied: 1,
            skipped: 1
        }
    );
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(21_600), *blocks[2].hash()),
        "the main block at the EBB's slot is applied"
    );
}

/// A start with the ledger at the epoch-1 EBB, over an ImmutableDB with the first
/// `immutable` blocks of the boundary and the rest in the VolatileDB, as far as the
/// settle step. Returns the tips of the ledger and of the ChainDB, and the node.
async fn start_at_the_ebb(immutable: usize) -> (Point, Point, tempfile::TempDir, super::Node) {
    let raw = mainnet_boundary();
    let blocks: Vec<_> = raw.iter().map(|b| decode(b)).collect();
    let at = |i: usize| Point::Specific(blocks[i].slot(), *blocks[i].hash());
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("shelley-genesis.json"),
        super::era_tag_tests::shelley_genesis_json(PV, BYRON_EPOCH_LENGTH / 10),
    )
    .unwrap();
    let chunks = dir.path().join("db").join("immutable");
    std::fs::create_dir_all(&chunks).unwrap();
    write_chunks(&chunks, &raw[..immutable]);
    let storage = dugite_storage::StorageConfig::default();
    // Mainnet's magic: a node of the test network starts in Conway, and refuses these blocks.
    let mut node =
        super::era_tag_tests::try_build_node_for_magic(dir.path(), storage, MAINNET_MAGIC)
            .expect("Node::new on a temp database");
    node.byron_epoch_length = BYRON_EPOCH_LENGTH;
    {
        let mut db = node.chain_db.write().await;
        assert_eq!(db.get_immutable_tip_point(), Some(at(immutable - 1)));
        for (block, cbor) in blocks.iter().zip(&raw).skip(immutable) {
            db.add_block(
                *block.hash(),
                block.slot(),
                block.block_number(),
                *block.prev_hash(),
                cbor.clone(),
            )
            .expect("store");
        }
        assert_eq!(db.get_tip().point, at(2), "control: one block further");
    }
    *node.ledger_state.write().await = mainnet_ledger_at(at(1), blocks[1].block_number().0);
    // As `Node::new` leaves it: the replay reads the ledger's slot from the published view.
    node.publish_view_now().await;
    node.reanchor_ledger_seq("test").await;

    let (_running, shutdown) = watch::channel(false);
    node.replay_ledger_from_storage(shutdown.clone()).await;
    node.settle_chain_db_with_ledger(&shutdown).await;
    assert_eq!(node.ledger_halted(), None);
    let ledger = node.ledger_state.read().await.tip.point.clone();
    let chain = node.chain_db.read().await.get_tip().point;
    (ledger, chain, dir, node)
}

/// A start with the ledger at an EBB, and the ImmutableDB one block further in the same
/// slot: that block is final, and the ledger is caught up over it.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_at_an_ebb_applies_the_final_block_in_its_slot() {
    let main = decode(&mainnet_boundary()[2]);
    let (ledger, chain, _dir, _node) = start_at_the_ebb(3).await;
    assert_eq!(ledger, Point::Specific(main.slot(), *main.hash()));
    assert_eq!(chain, ledger);
}

/// The same with that block in the VolatileDB: nothing has judged it, so it must not
/// stay selected above the ledger. It stays stored, and the reselection validates and
/// applies it.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_at_an_ebb_takes_back_the_volatile_block_in_its_slot() {
    let blocks = mainnet_boundary();
    let (ebb, main) = (decode(&blocks[1]), decode(&blocks[2]));
    let (ledger, chain, _dir, mut node) = start_at_the_ebb(2).await;
    assert_eq!(ledger, Point::Specific(ebb.slot(), *ebb.hash()));
    assert_eq!(chain, ledger, "the selection ends at the ledger's tip");
    assert!(node.chain_db.read().await.has_block(main.hash()));

    node.reprocess_stored_blocks().await;

    let best = Point::Specific(main.slot(), *main.hash());
    assert_eq!(node.ledger_state.read().await.tip.point, best);
    assert_eq!(node.chain_db.read().await.get_tip().point, best);
}

/// The ledger at that volatile block already, one ahead of an ImmutableDB that ends at the
/// EBB in the same slot: it is on the chain, and nothing is to be caught up.
#[tokio::test(flavor = "multi_thread")]
async fn a_ledger_one_block_after_a_final_ebb_is_not_halted() {
    let main = decode(&mainnet_boundary()[2]);
    let best = Point::Specific(main.slot(), *main.hash());
    let (_, _, _dir, mut node) = start_at_the_ebb(2).await;
    node.reprocess_stored_blocks().await;
    assert_eq!(node.ledger_state.read().await.tip.point, best, "control");

    let (_running, shutdown) = watch::channel(false);
    node.settle_chain_db_with_ledger(&shutdown).await;

    assert_eq!(node.ledger_halted(), None);
    assert_eq!(node.ledger_state.read().await.tip.point, best);
    assert_eq!(node.chain_db.read().await.get_tip().point, best);
}

/// A ledger at the origin under a selected chain that is one block in slot 0, number 0:
/// slot and number are the origin's too. The block is taken back like any other that
/// nothing has judged, and the reselection applies it.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_at_the_origin_takes_back_a_block_in_slot_0() {
    let raw = &preprod_byron_era()[0];
    let ebb = decode(raw);
    assert_eq!((ebb.slot(), ebb.block_number()), (SlotNo(0), BlockNo(0)));
    let mut h = super::block_no_tests::preprod_harness().await;
    h.node.reanchor_ledger_seq("test").await;
    h.node
        .chain_db
        .write()
        .await
        .add_block(
            *ebb.hash(),
            ebb.slot(),
            ebb.block_number(),
            *ebb.prev_hash(),
            raw.clone(),
        )
        .expect("store");
    let best = Point::Specific(ebb.slot(), *ebb.hash());
    assert_eq!(h.chain_db_tip_point().await, best, "control: selected");
    assert_eq!(h.ledger_tip_point().await, Point::Origin, "control");

    let (_running, shutdown) = watch::channel(false);
    h.node.settle_chain_db_with_ledger(&shutdown).await;

    assert_eq!(h.node.ledger_halted(), None);
    assert_eq!(h.chain_db_tip_point().await, Point::Origin);
    assert!(h.node.chain_db.read().await.has_block(ebb.hash()));

    h.node.reprocess_stored_blocks().await;

    assert_eq!(h.ledger_tip_point().await, best);
    assert_eq!(h.chain_db_tip_point().await, best);
}

/// (c) A block that does not apply halts the replay instead of a warning and going
/// on. The blocks before it stay applied and counted, no ledger snapshot is written,
/// and it is no fault of the storage.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_that_does_not_apply_halts_the_replay() {
    let raw = preprod_byron_era();
    let h = byron_harness(preprod_ledger_at_genesis_ebb(&raw[0])).await;
    let chunks = tempfile::tempdir().unwrap();
    write_chunks(chunks.path(), &raw);
    let snapshots_before = ledger_snapshot_files(&h);
    // Before block 10 the ledger gets into a later era: no Byron block applies to it.
    let ledger = h.node.ledger_state.clone();
    let handed_over = std::sync::atomic::AtomicUsize::new(0);
    let step = move |_: &'static str| {
        if handed_over.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 10 {
            ledger.blocking_write().era = Era::Shelley;
        }
    };

    let counts = super::sync::REPLAY_STEP_FOR_TEST
        .scope(std::sync::Arc::new(step), replay(&h, chunks.path()))
        .await;

    let halted = h.node.ledger_halted().expect("the replay must halt");
    assert!(halted.contains("ledger halted: "), "{halted}");
    assert!(halted.contains("does not apply"), "{halted}");
    assert_eq!(
        counts,
        ChunkReplayCounts {
            applied: 9,
            skipped: 1
        },
        "blocks 1-9 applied; the failed block is not counted"
    );
    let ninth = decode(&raw[9]);
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(ninth.slot(), *ninth.hash())
    );
    assert_eq!(
        ledger_snapshot_files(&h),
        snapshots_before,
        "no ledger snapshot after a failed block"
    );
    let noted = h.node.chain_db.read().await.storage_failure();
    assert!(noted.borrow().is_none());
}

/// Two blocks of a ledger tip's chunk that do not follow each other are a gap also
/// when the ledger is past them, and when it is at the block that is missing.
#[tokio::test(flavor = "multi_thread")]
async fn a_gap_before_the_ledger_tip_is_one_of_the_storage() {
    let all = preprod_byron_era();
    // Blocks 0-10 are in the first chunk.
    for ledger_at in [5, 8] {
        let mut ledger = genesis_ledger("preprod", PREPROD_MAGIC);
        for b in &all[..=ledger_at] {
            ledger
                .apply_block(&decode(b), dugite_ledger::BlockValidationMode::ApplyOnly)
                .expect("applies");
        }
        let tip = ledger.tip.point.clone();
        let h = byron_harness(ledger).await;
        let mut raw = all.clone();
        raw.remove(5);
        let chunks = tempfile::tempdir().unwrap();
        write_chunks(chunks.path(), &raw);

        let counts = replay(&h, chunks.path()).await;

        let halted = h.node.ledger_halted().expect("the replay must halt");
        assert!(halted.contains("storage failure: "), "{halted}");
        assert!(halted.contains("has a gap"), "{halted}");
        assert_eq!(counts.applied, 0);
        assert_eq!(h.ledger_tip_point().await, tip);
    }
}

/// A lost Byron boundary block is a gap, and so is a lost main block with a boundary
/// block after it. By the block numbers the two look the same: in both the next block
/// has the next number, for which the ledger alone would apply it.
#[tokio::test(flavor = "multi_thread")]
async fn a_gap_at_a_byron_boundary_halts_the_replay() {
    let raw = mainnet_boundary();
    let last = decode(&raw[0]);
    let number = last.block_number().0;
    let lost_main = Hash32::from_bytes([0x5a; 32]);
    let ebb_after_lost_main = synthetic_ebb(1, &lost_main, number + 1);
    for (what, next) in [
        ("a lost boundary block", raw[2].clone()),
        ("a lost main block", ebb_after_lost_main),
    ] {
        let block = decode(&next);
        assert_eq!(block.block_number().0, number + 1, "control: {what}");
        assert_eq!(block.is_byron_ebb(), what == "a lost main block");
        let before = Point::Specific(last.slot(), *last.hash());
        let h = byron_harness(mainnet_ledger_at(before.clone(), number)).await;
        let chunks = tempfile::tempdir().unwrap();
        write_chunks(chunks.path(), &[raw[0].clone(), next]);

        let counts = replay(&h, chunks.path()).await;

        let halted = h.node.ledger_halted().expect(what);
        assert!(halted.contains("storage failure: "), "{what}: {halted}");
        assert!(halted.contains("has a gap"), "{what}: {halted}");
        assert_eq!(
            counts,
            ChunkReplayCounts {
                applied: 0,
                skipped: 1
            },
            "{what}"
        );
        assert_eq!(h.ledger_tip_point().await, before, "{what}");
    }
}

/// A block missing from the chunk files: the replay stops at the block before it, the
/// next one is not counted, and the ImmutableDB is told.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_after_a_gap_halts_the_replay() {
    let mut raw = preprod_byron_era();
    let removed = raw.remove(10);
    let h = byron_harness(preprod_ledger_at_genesis_ebb(&raw[0])).await;
    let chunks = tempfile::tempdir().unwrap();
    write_chunks(chunks.path(), &raw);

    let counts = replay(&h, chunks.path()).await;

    let halted = h.node.ledger_halted().expect("the replay must halt");
    assert!(halted.contains("storage failure: "), "{halted}");
    assert!(halted.contains("has a gap"), "{halted}");
    let noted = h.node.chain_db.read().await.storage_failure();
    // Block 10 was the last one of the first chunk: the gap shows at block 11.
    assert_eq!(decode(&raw[10]).slot(), SlotNo(BYRON_EPOCH_LENGTH));
    assert_eq!(
        noted
            .borrow()
            .as_ref()
            .and_then(|cause| cause.unreadable())
            .map(|f| f.chunk),
        Some(1)
    );
    assert_eq!(
        counts,
        ChunkReplayCounts {
            applied: 9,
            skipped: 1
        },
        "blocks 1-9 applied; the block after the gap is not counted"
    );
    let ninth = decode(&raw[9]);
    assert_eq!(
        *decode(&removed).prev_hash(),
        *ninth.hash(),
        "the removed block is the successor of block 9"
    );
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(ninth.slot(), *ninth.hash())
    );
}

/// The mainnet boundary plus an EBB-first chunk 2 after it.
fn boundary_with_epoch2_ebb(raw: &[Vec<u8>]) -> (Vec<Vec<u8>>, Hash32) {
    let main = decode(&raw[2]);
    let ebb2 = synthetic_ebb(2, main.hash(), main.block_number().0);
    let b = decode(&ebb2);
    assert!(b.is_byron_ebb());
    assert_eq!(b.slot(), SlotNo(2 * BYRON_EPOCH_LENGTH));
    let hash = *b.hash();
    let mut all = raw.to_vec();
    all.push(ebb2);
    (all, hash)
}

/// (d) As (b), with an EBB-first chunk after the tip's chunk. Its index
/// entry holds the epoch number (2); read as a slot it sent the chunk search
/// past chunk 1, so the main block at slot 21600 was never offered.
#[tokio::test(flavor = "multi_thread")]
async fn the_chunk_search_reads_an_ebb_first_chunk_by_its_epoch_slot() {
    let raw = mainnet_boundary();
    let blocks: Vec<_> = raw.iter().map(|b| decode(b)).collect();
    let (all, ebb2) = boundary_with_epoch2_ebb(&raw);
    let ebb = Point::Specific(blocks[1].slot(), *blocks[1].hash());
    let h = byron_harness(mainnet_ledger_at(ebb, 21_586)).await;
    let chunks = tempfile::tempdir().unwrap();
    write_chunks(chunks.path(), &all);
    assert!(chunks.path().join("00002.chunk").exists());

    let counts = replay(&h, chunks.path()).await;

    assert_eq!(h.node.ledger_halted(), None);
    assert_eq!(
        counts,
        ChunkReplayCounts {
            applied: 2,
            skipped: 1
        }
    );
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(2 * BYRON_EPOCH_LENGTH), ebb2)
    );
}

/// A ledger tip the chunk files do not hold, below their last block: the
/// replay halts rather than apply blocks that do not extend the ledger.
#[tokio::test(flavor = "multi_thread")]
async fn a_ledger_tip_not_in_the_chunk_files_halts_the_replay() {
    let raw = mainnet_boundary();
    let (all, _) = boundary_with_epoch2_ebb(&raw);
    let elsewhere = Point::Specific(SlotNo(21_600), Hash32::from_bytes([0x5a; 32]));
    let h = byron_harness(mainnet_ledger_at(elsewhere.clone(), 21_587)).await;
    let chunks = tempfile::tempdir().unwrap();
    write_chunks(chunks.path(), &all);
    let snapshots_before = ledger_snapshot_files(&h);

    let counts = replay(&h, chunks.path()).await;

    let halted = h.node.ledger_halted().expect("the replay must halt");
    assert!(halted.contains("do not hold the ledger tip"), "{halted}");
    assert_eq!(counts.applied, 0);
    assert_eq!(h.ledger_tip_point().await, elsewhere);
    assert_eq!(ledger_snapshot_files(&h), snapshots_before);
}

/// The chunk files lack the EBB the ledger tip is at. The replay starts there all the
/// same: the ledger already has that block, and the main block after it is the first one
/// handed over, so it has nothing to be compared with. With the block before the EBB
/// handed over as well, it would be a gap.
#[tokio::test(flavor = "multi_thread")]
async fn ledger_at_an_ebb_the_chunk_files_lack_starts_at_its_successor() {
    let raw = mainnet_boundary();
    let blocks: Vec<_> = raw.iter().map(|b| decode(b)).collect();
    let ebb = Point::Specific(blocks[1].slot(), *blocks[1].hash());
    let h = byron_harness(mainnet_ledger_at(ebb, 21_586)).await;
    let chunks = tempfile::tempdir().unwrap();
    write_chunks(chunks.path(), &[raw[0].clone(), raw[2].clone()]);

    let counts = replay(&h, chunks.path()).await;

    assert_eq!(h.node.ledger_halted(), None);
    assert_eq!(
        counts,
        ChunkReplayCounts {
            applied: 1,
            skipped: 0
        }
    );
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(21_600), *blocks[2].hash())
    );
}

/// Benign: the ledger tip is past every block in the chunk files (it is in
/// the VolatileDB). Everything is passed over; nothing halts.
#[tokio::test(flavor = "multi_thread")]
async fn ledger_tip_past_the_chunk_files_applies_nothing() {
    let raw = preprod_byron_era();
    let volatile_tip = Point::Specific(SlotNo(90_000), Hash32::from_bytes([0x77; 32]));
    let mut ledger = preprod_ledger_at_genesis_ebb(&raw[0]);
    ledger.tip = Tip {
        point: volatile_tip.clone(),
        block_number: BlockNo(46),
    };
    let h = byron_harness(ledger).await;
    let chunks = tempfile::tempdir().unwrap();
    write_chunks(chunks.path(), &raw);

    let counts = replay(&h, chunks.path()).await;

    assert_eq!(h.node.ledger_halted(), None);
    assert_eq!(counts.applied, 0);
    assert_eq!(h.ledger_tip_point().await, volatile_tip);
}

/// Benign: a ledger tip that is the last block of the chunk files (a clean
/// restart at the immutable tip). Everything is passed over.
#[tokio::test(flavor = "multi_thread")]
async fn ledger_at_the_last_chunk_block_applies_nothing() {
    let raw = preprod_byron_era();
    let mut ledger = genesis_ledger("preprod", PREPROD_MAGIC);
    for b in &raw {
        ledger
            .apply_block(&decode(b), dugite_ledger::BlockValidationMode::ApplyOnly)
            .expect("applies");
    }
    let tip = ledger.tip.point.clone();
    let h = byron_harness(ledger).await;
    let chunks = tempfile::tempdir().unwrap();
    write_chunks(chunks.path(), &raw);

    let counts = replay(&h, chunks.path()).await;

    assert_eq!(h.node.ledger_halted(), None);
    assert_eq!(counts.applied, 0);
    assert!(counts.skipped >= 1);
    assert_eq!(h.ledger_tip_point().await, tip);
}

/// For [`super::sync::REPLAY_STEP_FOR_TEST`]: the replay of the chunk files reads `input`
/// from the UTxO store before each block, as a block that spends it does.
pub(super) fn reads(
    node: &super::Node,
    input: dugite_primitives::transaction::TransactionInput,
) -> std::sync::Arc<dyn Fn(&'static str) + Send + Sync> {
    let ledger = node.ledger_state.clone();
    std::sync::Arc::new(move |from| {
        if from == "chunks" {
            let _ = ledger.blocking_read().utxo.utxo_set.lookup(&input);
        }
    })
}

/// The replay task panics, here because its UTxO store cannot be read. Its
/// ledger can hold part of a block, so the node halts instead of going on with
/// it, and writes no snapshot.
#[tokio::test(flavor = "multi_thread")]
async fn a_replay_that_panics_halts() {
    let raw = preprod_byron_era();
    let store_dir = tempfile::tempdir().unwrap();
    let mut ledger = preprod_ledger_at_genesis_ebb(&raw[0]);
    let (input, _) = ledger.utxo.utxo_set.iter().remove(0);
    let store = dugite_ledger::UtxoStore::open(store_dir.path()).unwrap();
    ledger.attach_utxo_store(store).unwrap();
    ledger.save_utxo_snapshot().unwrap();
    for e in std::fs::read_dir(store_dir.path().join("active")).unwrap() {
        std::fs::File::create(e.unwrap().path()).unwrap();
    }
    let h = byron_harness(ledger).await;
    let chunks = tempfile::tempdir().unwrap();
    write_chunks(chunks.path(), &raw);
    let snapshots_before = ledger_snapshot_files(&h);

    super::sync::REPLAY_STEP_FOR_TEST
        .scope(reads(&h.node, input), replay(&h, chunks.path()))
        .await;

    let halted = h.node.ledger_halted().expect("the replay must halt");
    assert!(halted.contains("in the middle of its work"), "{halted}");
    assert_eq!(ledger_snapshot_files(&h), snapshots_before);
}
