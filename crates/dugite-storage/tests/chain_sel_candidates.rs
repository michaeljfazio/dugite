//! The candidate set of a chain selection, through the `ChainSelHandle` queue
//! that the node submits every block to.
//!
//! ouroboros-consensus 5.5.0.0, `Storage/ChainDB/Impl/ChainSel.hs`:
//! `constructPreferableCandidates` (L707-871) for an added block,
//! `ChainSelReprocessLoEBlocks` (L377-418) for everything else stored.

use std::sync::Arc;

use arc_swap::ArcSwap;
use dugite_consensus::loe::{LoePoint, LoeState};
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_storage::{AddBlockResult, ChainDB, ChainSelHandle, ImmutableConfig, SharedChainDb};

fn h(b: u8) -> Hash32 {
    Hash32::from_bytes([b; 32])
}

struct Chain {
    db: Arc<SharedChainDb>,
    handle: ChainSelHandle,
    _dir: tempfile::TempDir,
}

impl Chain {
    fn open(k: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = ChainDB::open_with_config(dir.path(), &ImmutableConfig::default(), k).unwrap();
        Self::with(db, dir)
    }

    fn with(db: ChainDB, dir: tempfile::TempDir) -> Self {
        let db = Arc::new(SharedChainDb::new(db));
        let (handle, runner) = ChainSelHandle::new(db.clone());
        tokio::spawn(runner);
        Self {
            db,
            handle,
            _dir: dir,
        }
    }

    /// Add block `hash` with number `no` on `prev`, in slot `10 * no`.
    async fn add(&self, hash: u8, no: u64, prev: u8) -> AddBlockResult {
        let prev = if prev == 0 { Hash32::ZERO } else { h(prev) };
        self.handle
            .submit_block(h(hash), SlotNo(no * 10), BlockNo(no), prev, vec![hash])
            .await
            .expect("the runner is alive")
    }

    /// Add blocks 1 to `n`, each on the last, the first on genesis.
    async fn add_line(&self, n: u8) {
        for i in 1..=n {
            self.add(i, u64::from(i), i - 1).await;
        }
        assert_eq!(self.tip().await, Some(h(n)));
    }

    async fn tip(&self) -> Option<Hash32> {
        self.db.read().await.get_tip_info().map(|(_, hash, _)| hash)
    }

    async fn publish(&self, loe: LoeState) -> Arc<ArcSwap<LoeState>> {
        let handle = Arc::new(ArcSwap::from_pointee(loe));
        self.db.write().await.set_loe_handle(handle.clone());
        handle
    }
}

fn applied(r: &AddBlockResult) -> &[Hash32] {
    match r {
        AddBlockResult::TriggeredFork { apply, .. } => apply,
        other => panic!("expected a switch, got {other:?}"),
    }
}

/// Blocks 3 to 5 stored, block 2 missing. Adding 2 selects 5 and hands the
/// caller all four blocks to apply.
#[tokio::test]
async fn adding_the_missing_block_selects_through_its_stored_successors() {
    let c = Chain::open(10);
    c.add_line(1).await;
    for i in 3..=5 {
        assert_eq!(
            c.add(i, u64::from(i), i - 1).await,
            AddBlockResult::StoredAsFork
        );
    }
    let r = c.add(2, 2, 1).await;
    assert_eq!(applied(&r), [h(2), h(3), h(4), h(5)]);
    assert_eq!(c.tip().await, Some(h(5)));
}

/// Two branches go on from the added block: the longer is selected.
#[tokio::test]
async fn the_longest_stored_branch_after_the_added_block_is_selected() {
    let c = Chain::open(10);
    c.add_line(1).await;
    c.add(0xA3, 3, 2).await;
    c.add(0xB3, 3, 2).await;
    c.add(0xB4, 4, 0xB3).await;
    let r = c.add(2, 2, 1).await;
    assert_eq!(applied(&r), [h(2), h(0xB3), h(0xB4)]);
}

/// A chain that starts nowhere is not selected, also when nothing else is:
/// with an empty ImmutableDB a candidate starts at genesis.
#[tokio::test]
async fn a_first_block_that_does_not_follow_genesis_is_stored_and_not_selected() {
    let c = Chain::open(10);
    assert_eq!(c.add(7, 7, 6).await, AddBlockResult::StoredAsFork);
    assert_eq!(c.tip().await, None);
    assert!(matches!(
        c.add(1, 1, 0).await,
        AddBlockResult::AddedAsTip { .. }
    ));
}

/// The first block of a chain has number 0, which is no more than "no block" counts
/// for. It is selected all the same, and the chain goes on from it.
#[tokio::test]
async fn a_first_block_with_number_zero_is_selected() {
    let c = Chain::open(10);
    for (hash, number, prev) in [(1, 0, 0), (2, 1, 1)] {
        let r = c.add(hash, number, prev).await;
        assert!(matches!(r, AddBlockResult::AddedAsTip { .. }), "{r:?}");
        assert_eq!(c.tip().await, Some(h(hash)));
    }
}

/// A block on the tip with the tip's block number (a Byron epoch boundary
/// block) extends the selection.
#[tokio::test]
async fn a_block_on_the_tip_with_the_same_number_extends_the_selection() {
    let c = Chain::open(10);
    c.add_line(2).await;
    let r = c
        .handle
        .submit_block(h(0xEB), SlotNo(21), BlockNo(2), h(2), vec![0xEB])
        .await
        .unwrap();
    assert!(matches!(r, AddBlockResult::AddedAsTip { .. }), "{r:?}");
    assert_eq!(c.tip().await, Some(h(0xEB)));
}

/// A restart in Genesis mode caps the selection at k blocks past the immutable
/// tip (`initialChainSelection` L200-210). The rest is stored. A block on the end
/// of it is reachable, and brings it all back.
#[tokio::test]
async fn after_the_startup_cap_a_block_on_the_stored_rest_selects_all_of_it() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut db =
            ChainDB::open_with_config(dir.path(), &ImmutableConfig::default(), 10).unwrap();
        for i in 1..=6u8 {
            let prev = if i == 1 { Hash32::ZERO } else { h(i - 1) };
            let n = u64::from(i);
            db.add_block(h(i), SlotNo(n * 10), BlockNo(n), prev, vec![i])
                .unwrap();
        }
        db.persist().unwrap();
    }
    let mut db = ChainDB::open_with_config(dir.path(), &ImmutableConfig::default(), 10).unwrap();
    assert_eq!(db.truncate_selection_to_depth(3), 3);
    let c = Chain::with(db, dir);
    assert_eq!(c.tip().await, Some(h(3)));

    let r = c.add(7, 7, 6).await;
    assert_eq!(applied(&r), [h(4), h(5), h(6), h(7)]);
}

/// A fork from genesis is reachable only while the ledger can go back there.
/// The block that completes it changes nothing then, and the next reprocess
/// after the ledger can selects it.
#[tokio::test]
async fn a_fork_from_genesis_is_selected_once_the_ledger_can_go_back_there() {
    let c = Chain::open(10);
    c.add_line(1).await;
    c.handle.set_ledger_can_reach_origin(false);
    c.add(0xF1, 1, 0).await;
    assert_eq!(c.add(0xF2, 2, 0xF1).await, AddBlockResult::StoredAsFork);
    assert_eq!(c.tip().await, Some(h(1)));

    c.handle.set_ledger_can_reach_origin(true);
    let r = c.handle.reprocess_loe().await.unwrap();
    assert_eq!(applied(&r), [h(0xF1), h(0xF2)]);
}

/// The published LoE fragment ends below the immutable tip (its publisher has
/// not caught up with a flush). `sanitizeLoEFrag` (L795-806) reads it as the
/// empty fragment at the immutable tip, so a chain may go k blocks past that.
#[tokio::test]
async fn a_loe_fragment_behind_the_immutable_tip_is_read_as_empty_there() {
    let c = Chain::open(2);
    c.add_line(6).await;
    c.db.write().await.shown().flush_to_immutable().unwrap();
    assert_eq!(
        c.db.read().await.get_immutable_tip().block_number,
        BlockNo(4),
        "control: blocks 1 to 4 are immutable"
    );
    let at = |b: u8| LoePoint {
        slot: u64::from(b) * 10,
        hash: [b; 32],
    };
    c.publish(LoeState::Fragment {
        anchor: Some(at(2)),
        entries: vec![at(3)],
        k: 3,
    })
    .await;

    // 6' and 7' on block 5: 7' is the third block past the immutable tip.
    c.add(0xF6, 6, 5).await;
    let r = c.add(0xF7, 7, 0xF6).await;
    assert_eq!(applied(&r), [h(0xF6), h(0xF7)]);
    // The fourth is past k.
    assert_eq!(c.add(0xF8, 8, 0xF7).await, AddBlockResult::StoredAsFork);
}

/// The same when nothing new is published: a flush alone moves the immutable tip,
/// and the fragment is read again relative to it.
#[tokio::test]
async fn a_flush_changes_how_the_same_loe_fragment_is_read() {
    let c = Chain::open(2);
    let at = |b: u8| LoePoint {
        slot: u64::from(b) * 10,
        hash: [b; 32],
    };
    c.publish(LoeState::Fragment {
        anchor: None,
        entries: vec![at(1), at(2), at(3)],
        k: 3,
    })
    .await;
    c.add_line(6).await;
    c.db.write().await.shown().flush_to_immutable().unwrap();
    assert_eq!(
        c.db.read().await.get_immutable_tip().block_number,
        BlockNo(4),
        "control: the fragment is below the immutable tip"
    );

    c.add(0xF6, 6, 5).await;
    let r = c.add(0xF7, 7, 0xF6).await;
    assert_eq!(applied(&r), [h(0xF6), h(0xF7)]);
}
