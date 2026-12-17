//! In Genesis mode a block the node forged itself is selected only if the
//! Limit on Eagerness (LoE) lets it be, exactly as a fetched block.
//!
//! cardano-node's forge hands its block to the ChainDB with
//! `ChainDB.addBlockAsync chainDB noPunish newBlock` (`addBlockToChainDB`,
//! `Ouroboros.Consensus.NodeKernel.Forge`, ouroboros-consensus 5.5.0.0), the
//! queue every fetched block enters. `chainSelSync` writes it to the VolatileDB
//! and runs `chainSelectionForBlock`, whose `constructPreferableCandidates`
//! applies `trimToLoE` to every candidate (`Storage/ChainDB/Impl/ChainSel.hs`
//! L772-776). Nothing there looks at who made the block. When the trimmed
//! candidate is no better than the selection the block is stored, not
//! selected (`StoreButDontChange`), and the forge traces
//! `TraceDidntAdoptBlock`. The LoE comes from `setGetLoEFragment`
//! (`Node/Genesis.hs` L260-278): PreSyncing = the empty fragment at the
//! immutable tip, Syncing = the GDD's shared candidate prefix, CaughtUp =
//! disabled; in Praos mode it is always disabled.
//!
//! dugite used to give forged blocks a path that skipped the LoE, so a
//! producer in PreSyncing or Syncing adopted its own blocks past it.
//!
//! These tests drive the real forge, `Node::try_forge_block_at`, and publish
//! the LoE through `Node::loe_out`, the value the GSM actor writes.

use std::sync::Arc;

use dugite_consensus::loe::{LoePoint, LoeState};
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;

use super::era_tag_tests::Harness;

const PV: u64 = 10;
/// Security parameter of the test chain. `3k/f` = 18 slots at f = 1/2.
const K: u64 = 3;

/// What one leadership slot's forge did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Forged {
    /// The block became the tip of the ChainDB and the ledger.
    Adopted { slot: u64, hash: Hash32 },
    /// The block was stored in the ChainDB and not selected.
    StoredNotAdopted { slot: u64, hash: Hash32 },
}

/// A Conway node with one applied (fetched) block, set up to forge.
async fn producer() -> (Harness, u64) {
    let mut h = Harness::new_with(PV, K, dugite_storage::StorageConfig::default()).await;
    let (tip_slot, _) = h.bootstrap(Era::Conway, PV).await;
    h.enable_forging().await;
    (h, tip_slot)
}

/// Publish `state` as the LoE, as the GSM actor does.
fn publish_loe(h: &Harness, state: LoeState) {
    h.node.loe_out.store(Arc::new(state));
}

/// The PreSyncing LoE: the empty fragment anchored at the immutable tip.
async fn presyncing_loe(h: &Harness) -> LoeState {
    let anchor = match h.node.chain_db.read().await.get_immutable_tip_point() {
        None | Some(Point::Origin) => None,
        Some(Point::Specific(slot, hash)) => Some(LoePoint {
            slot: slot.0,
            hash: *hash.as_bytes(),
        }),
    };
    LoeState::Fragment {
        anchor,
        entries: Vec::new(),
        k: K,
    }
}

async fn fork_tips(h: &Harness) -> Vec<Hash32> {
    h.node
        .chain_db
        .read()
        .await
        .get_all_fork_tips()
        .into_iter()
        .map(|(hash, _, _)| hash)
        .collect()
}

/// Run the real forge at each slot of `[from, to)` until one slot forges a
/// block, and say what became of it. `None` if no slot forged.
async fn forge_next(h: &mut Harness, from: u64, to: u64) -> Option<Forged> {
    for slot in from..to {
        let tip_before = h.ledger_tip_point().await;
        let forks_before = fork_tips(h).await;
        h.node.try_forge_block_at(SlotNo(slot)).await;
        let tip_after = h.ledger_tip_point().await;
        if tip_after != tip_before {
            let Point::Specific(s, hash) = tip_after else {
                panic!("the tip moved to Origin");
            };
            assert_eq!(
                h.chain_db_tip_point().await,
                tip_after,
                "an adopted block is the tip of both the ChainDB and the ledger"
            );
            return Some(Forged::Adopted { slot: s.0, hash });
        }
        let new_forks: Vec<Hash32> = fork_tips(h)
            .await
            .into_iter()
            .filter(|t| !forks_before.contains(t))
            .collect();
        match new_forks.as_slice() {
            [] => {}
            [hash] => return Some(Forged::StoredNotAdopted { slot, hash: *hash }),
            more => panic!("one forge stored {} blocks", more.len()),
        }
    }
    None
}

/// Forge `n` blocks in a row, each in the first leader slot after the last,
/// and return what became of each.
async fn forge_n(h: &mut Harness, after: u64, n: usize) -> Vec<Forged> {
    let mut out = Vec::new();
    let mut from = after + 1;
    for _ in 0..n {
        let f = forge_next(h, from, from + 3 * K * 2)
            .await
            .expect("the pool leads a slot inside the stability window");
        from = match f {
            Forged::Adopted { slot, .. } | Forged::StoredNotAdopted { slot, .. } => slot + 1,
        };
        out.push(f);
    }
    out
}

/// PreSyncing: the selection may reach k blocks past the immutable tip and no
/// further. The k-th block (the bootstrap block is the first) is forged and
/// adopted; the next one is forged, stored, and not adopted, and both tips stay
/// where they were.
#[tokio::test(flavor = "multi_thread")]
async fn presyncing_a_forged_block_past_k_is_stored_and_not_adopted() {
    let (mut h, tip) = producer().await;
    let loe = presyncing_loe(&h).await;
    assert!(
        matches!(&loe, LoeState::Fragment { anchor: None, entries, .. } if entries.is_empty()),
        "nothing is immutable yet: the LoE is the empty fragment at Origin"
    );
    publish_loe(&h, loe);

    // Blocks 2 and 3: depth 2 and 3 past the anchor, within k.
    let within = forge_n(&mut h, tip, (K - 1) as usize).await;
    for f in &within {
        assert!(
            matches!(f, Forged::Adopted { .. }),
            "a forged block within k of the LoE tip is adopted: {within:?}"
        );
    }
    let Some(Forged::Adopted {
        slot: k_slot,
        hash: k_hash,
    }) = within.last().copied()
    else {
        unreachable!()
    };
    let tip_at_k = Point::Specific(SlotNo(k_slot), k_hash);
    let adopted_count = h
        .node
        .metrics
        .blocks_forged
        .load(std::sync::atomic::Ordering::Relaxed);

    // Block 4: depth k + 1.
    let past = forge_next(&mut h, k_slot + 1, k_slot + 1 + 6 * K)
        .await
        .expect("the producer forges a block past k");
    let Forged::StoredNotAdopted { hash, slot } = past else {
        panic!("a forged block the LoE does not reach must not be adopted: {past:?}");
    };
    assert!(slot > k_slot);
    assert_eq!(
        h.chain_db_tip_point().await,
        tip_at_k,
        "selection unchanged"
    );
    assert_eq!(h.ledger_tip_point().await, tip_at_k, "ledger unchanged");
    let db = h.node.chain_db.read().await;
    assert!(db.has_block(&hash), "the forged block is stored");
    let (_, block_no) = db
        .get_volatile_block_meta(&hash)
        .expect("in the VolatileDB");
    let (_, tip_block_no) = db
        .get_volatile_block_meta(&k_hash)
        .expect("the selection tip is in the VolatileDB");
    assert_eq!(
        block_no.0,
        tip_block_no.0 + 1,
        "it extends the selection by one"
    );
    assert_eq!(
        db.volatile_selected_points().len() as u64,
        K,
        "the selection is k blocks past the immutable tip (Origin)"
    );
    drop(db);
    assert_eq!(
        h.node
            .metrics
            .blocks_forged
            .load(std::sync::atomic::Ordering::Relaxed),
        adopted_count,
        "no TraceAdoptedBlock for it"
    );
}

/// The block stays in the VolatileDB, and once the LoE moves far enough it is
/// selected by the reprocess pass (`ChainSelReprocessLoEBlocks`) and applied,
/// like a deferred fetched block.
#[tokio::test(flavor = "multi_thread")]
async fn a_deferred_forged_block_is_adopted_when_the_loe_moves_past_it() {
    let (mut h, tip) = producer().await;
    let first = *h
        .node
        .chain_db
        .read()
        .await
        .volatile_selected_points()
        .first()
        .expect("the bootstrap block");
    publish_loe(&h, presyncing_loe(&h).await);
    let forged = forge_n(&mut h, tip, K as usize).await;
    let Forged::StoredNotAdopted { hash: deferred, .. } = forged[(K - 1) as usize] else {
        panic!("block k + 1 is deferred: {forged:?}");
    };

    // The LoE tip moves to the bootstrap block: the deferred block is now k
    // past it.
    publish_loe(
        &h,
        LoeState::Fragment {
            anchor: None,
            entries: vec![LoePoint {
                slot: first.0,
                hash: first.1,
            }],
            k: K,
        },
    );
    let handle = h.node.chain_sel_handle.clone().expect("chain sel");
    let Some(dugite_storage::AddBlockResult::TriggeredFork {
        intersection_hash,
        intersection_slot,
        rollback,
        apply,
    }) = handle.reprocess_loe().await
    else {
        panic!("the reprocess pass selects the deferred block");
    };
    assert_eq!(apply, vec![deferred]);
    h.node
        .apply_fork_switch_plan(intersection_hash, intersection_slot, rollback, apply)
        .await;
    match h.ledger_tip_point().await {
        Point::Specific(_, hash) => assert_eq!(hash, deferred, "applied"),
        Point::Origin => panic!("ledger at Origin"),
    }
}

/// Syncing: the peers agree on a chain that leaves ours below its tip. The LoE
/// fragment does not contain our selection, so even a block one past our tip
/// is cut back to the common prefix (`trimToLoE`'s `candPrefix`) and not
/// adopted.
#[tokio::test(flavor = "multi_thread")]
async fn syncing_a_forged_block_off_the_loe_fragment_is_not_adopted() {
    let (mut h, tip) = producer().await;
    let tip_point = h.ledger_tip_point().await;
    publish_loe(
        &h,
        LoeState::Fragment {
            anchor: None,
            entries: vec![LoePoint {
                slot: tip,
                hash: [0xEE; 32],
            }],
            k: K,
        },
    );

    let f = forge_next(&mut h, tip + 1, tip + 1 + 6 * K)
        .await
        .expect("the producer forges");
    assert!(
        matches!(f, Forged::StoredNotAdopted { .. }),
        "a forged block off the LoE fragment must not be adopted: {f:?}"
    );
    assert_eq!(h.ledger_tip_point().await, tip_point);
    assert_eq!(h.chain_db_tip_point().await, tip_point);
}

/// Syncing, with the peers' agreed fragment ending at our tip: a forged block
/// on it is within k of the LoE tip and is adopted.
#[tokio::test(flavor = "multi_thread")]
async fn syncing_a_forged_block_the_loe_reaches_is_adopted() {
    let (mut h, tip) = producer().await;
    let Point::Specific(_, tip_hash) = h.ledger_tip_point().await else {
        panic!("bootstrapped");
    };
    publish_loe(
        &h,
        LoeState::Fragment {
            anchor: None,
            entries: vec![LoePoint {
                slot: tip,
                hash: *tip_hash.as_bytes(),
            }],
            k: K,
        },
    );
    let forged = forge_n(&mut h, tip, K as usize).await;
    for f in &forged {
        assert!(
            matches!(f, Forged::Adopted { .. }),
            "k blocks past the LoE tip are adopted: {forged:?}"
        );
    }
}

/// CaughtUp: the LoE is disabled, and the producer adopts its own blocks well
/// past k.
#[tokio::test(flavor = "multi_thread")]
async fn caught_up_the_loe_is_off_and_forged_blocks_past_k_are_adopted() {
    let (mut h, tip) = producer().await;
    publish_loe(&h, LoeState::Disabled);
    let forged = forge_n(&mut h, tip, (K + 2) as usize).await;
    for f in &forged {
        assert!(
            matches!(f, Forged::Adopted { .. }),
            "with the LoE off every forged block is adopted: {forged:?}"
        );
    }
}

/// Praos mode: the node never publishes an LoE, and its forged blocks past k
/// are adopted.
#[tokio::test(flavor = "multi_thread")]
async fn praos_mode_forged_blocks_past_k_are_adopted() {
    let (mut h, tip) = producer().await;
    assert_eq!(h.node.consensus_mode, "praos");
    assert!(
        h.node.loe_out.load().is_disabled(),
        "praos publishes no LoE"
    );
    let forged = forge_n(&mut h, tip, (K + 2) as usize).await;
    for f in &forged {
        assert!(
            matches!(f, Forged::Adopted { .. }),
            "praos adopts every forged block: {forged:?}"
        );
    }
}

/// A FETCHED block keeps the behaviour it had: within k of the PreSyncing LoE
/// tip it is applied, past it it is stored and not applied.
#[tokio::test(flavor = "multi_thread")]
async fn presyncing_a_fetched_block_past_k_is_stored_and_not_adopted() {
    let (mut h, tip) = producer().await;
    h.node.block_producer = None;
    publish_loe(&h, presyncing_loe(&h).await);

    let Point::Specific(_, mut prev) = h.ledger_tip_point().await else {
        panic!("bootstrapped");
    };
    let mut from = tip + 1;
    for block_no in 2..=K + 1 {
        let (slot, cbor) = h
            .honest_leader_block(Era::Conway, PV, from, from + 6 * K, block_no, prev)
            .await;
        let before = h.ledger_tip_point().await;
        let block = h.deliver(&cbor).await;
        let after = h.ledger_tip_point().await;
        if block_no <= K {
            assert_eq!(
                after,
                Point::Specific(SlotNo(slot), *block.hash()),
                "fetched block {block_no} is within k: applied"
            );
        } else {
            assert_eq!(
                after, before,
                "fetched block {block_no} is past k: not applied"
            );
            assert_eq!(h.chain_db_tip_point().await, before);
            assert!(
                h.node.chain_db.read().await.has_block(block.hash()),
                "fetched block {block_no} is stored"
            );
        }
        prev = *block.hash();
        from = slot + 1;
    }
}
