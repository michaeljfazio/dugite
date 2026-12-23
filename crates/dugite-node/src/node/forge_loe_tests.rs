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
///
/// Block numbering: the comments below count blocks by their position from
/// the anchor (the bootstrap block is block 1). The wire block number is one
/// less (Haskell numbers the first block of a chain 0, see
/// `era_tag_tests::wire_block_no`), so the node logs the refused block, the
/// fourth past Origin, as `block_no = 3`. k = 3 blocks are adopted, as
/// `trimToLoE` keeps `AF.takeOldest k` of the candidate past the LoE tip.
#[tokio::test(flavor = "multi_thread")]
async fn presyncing_a_forged_block_past_k_is_stored_and_not_adopted() {
    let (mut h, tip) = producer().await;
    let loe = presyncing_loe(&h).await;
    assert!(
        matches!(&loe, LoeState::Fragment { anchor: None, entries, .. } if entries.is_empty()),
        "nothing is immutable yet: the LoE is the empty fragment at Origin"
    );
    publish_loe(&h, loe);

    // Blocks 2 and 3 (positions; wire 1 and 2): depth 2 and 3 past the
    // anchor, within k.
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

    let lost_before = counter(&h.node.metrics.forge_race_lost);
    let deferred_before = counter(&h.node.metrics.forge_deferred);

    // Block 4 (position; wire 3): depth k + 1.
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
    assert_eq!(
        counter(&h.node.metrics.forge_deferred),
        deferred_before + 1,
        "the LoE holds it back"
    );
    assert_eq!(
        counter(&h.node.metrics.forge_race_lost),
        lost_before,
        "it lost to no block"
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
        .apply_fork_switch_plan(None, intersection_hash, intersection_slot, rollback, apply)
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
    h.node.forging.replace(None).await;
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

// ── The forge's fork switches go through the fetched-block handler ──────────
//
// Haskell's `chainSelectionForBlock` builds only candidates that contain the new
// block, so adding a forged block selects a chain through it or changes nothing.
// A chain through it may be more than the block itself: when the ChainDB
// selection is not at the block's parent, or stored blocks follow it. That
// switch is committed in the ChainDB, and the ledger must follow it: the forge
// replays it with `apply_fork_switch_plan`, the handler a fetched block's switch
// uses.

fn loe_point(slot: u64, hash: Hash32) -> LoePoint {
    LoePoint {
        slot,
        hash: *hash.as_bytes(),
    }
}

/// The hash of the block at the tip of `p`.
fn tip_hash(p: &Point) -> Hash32 {
    match p {
        Point::Specific(_, h) => *h,
        Point::Origin => panic!("at Origin"),
    }
}

fn counter(c: &std::sync::atomic::AtomicU64) -> u64 {
    c.load(std::sync::atomic::Ordering::Relaxed)
}

/// Deliver the fetched blocks `block_nos` (harness positions), each on the
/// last, from `prev`, at the first leader slots from `from`. Returns
/// `(slot, hash)` per block.
async fn deliver_chain(
    h: &mut Harness,
    from: u64,
    mut prev: Hash32,
    block_nos: std::ops::RangeInclusive<u64>,
) -> Vec<(u64, Hash32)> {
    let mut out = Vec::new();
    let mut from = from;
    for block_no in block_nos {
        let (slot, cbor) = h
            .honest_leader_block(Era::Conway, PV, from, from + 6 * K, block_no, prev)
            .await;
        let block = h.deliver(&cbor).await;
        out.push((slot, *block.hash()));
        prev = *block.hash();
        from = slot + 1;
    }
    out
}

/// The harness seeds the pool's stake into the live ledger after `Node::new`
/// (`Harness::new_with`), so the ledger the LedgerSeq restores on a rollback
/// (its anchor, from before the seed) has none, and the forge finds no stake.
/// A node's real anchor carries its snapshots. Put the seed back after a
/// switch that rolled the ledger back, before forging on.
async fn reseed_stake(h: &Harness, snapshots: &dugite_ledger::state::EpochSnapshots) {
    h.node.ledger_state.write().await.epochs.snapshots = snapshots.clone();
}

async fn seeded_stake(h: &Harness) -> dugite_ledger::state::EpochSnapshots {
    h.node.ledger_state.read().await.epochs.snapshots.clone()
}

/// Run the real forge at each slot of `[from, to)` until the ChainDB tip moves
/// off `tip`; returns the slot.
async fn forge_until_chain_db_moves(h: &mut Harness, tip: &Point, from: u64, to: u64) -> u64 {
    for slot in from..to {
        h.node.try_forge_block_at(SlotNo(slot)).await;
        if h.chain_db_tip_point().await != *tip {
            return slot;
        }
    }
    panic!("no forge in {from}..{to} moved the ChainDB tip");
}

/// Our selection is A1 A2; a fetched fork F2 F3 F4 off A1 is stored and not
/// selected, because the peers agree on A2. The peers then move to the fork,
/// and before anything reprocesses, the producer forges B3 on A2. The only
/// candidate is the chain that ends in B3, which the LoE cuts back to A1
/// (`constructPreferableCandidates`, `ChainSel.hs` L707-871), so B3 is stored,
/// not adopted, and nothing else changes. The fork, which does not contain B3,
/// is selected by the reprocess (`ChainSelReprocessLoEBlocks`, L377-418).
///
/// Before: B3's selection pass looked at every stored fork and switched to F4.
#[tokio::test(flavor = "multi_thread")]
async fn a_forged_block_does_not_select_a_stored_chain_without_it() {
    let (mut h, tip) = producer().await;
    let stake = seeded_stake(&h).await;
    let a1 = tip_hash(&h.ledger_tip_point().await);
    publish_loe(
        &h,
        LoeState::Fragment {
            anchor: None,
            entries: vec![loe_point(tip, a1)],
            k: K,
        },
    );
    let Some(Forged::Adopted {
        slot: a2_slot,
        hash: a2,
    }) = forge_next(&mut h, tip + 1, tip + 1 + 6 * K).await
    else {
        panic!("A2 is forged and adopted");
    };
    publish_loe(
        &h,
        LoeState::Fragment {
            anchor: None,
            entries: vec![loe_point(tip, a1), loe_point(a2_slot, a2)],
            k: K,
        },
    );
    let fork = deliver_chain(&mut h, a2_slot + 1, a1, 2..=4).await;
    let a2_point = Point::Specific(SlotNo(a2_slot), a2);
    assert_eq!(
        h.chain_db_tip_point().await,
        a2_point,
        "the fork is not selected"
    );
    assert_eq!(h.ledger_tip_point().await, a2_point);

    // The peers move to the fork. Nothing reprocesses: the next selection
    // pass is the one the forged block starts.
    publish_loe(
        &h,
        LoeState::Fragment {
            anchor: None,
            entries: vec![loe_point(tip, a1), loe_point(fork[0].0, fork[0].1)],
            k: K,
        },
    );
    let forged_before = counter(&h.node.metrics.blocks_forged);
    let lost_before = counter(&h.node.metrics.forge_race_lost);
    let deferred_before = counter(&h.node.metrics.forge_deferred);
    let after_fork = fork[2].0 + 1;
    let Some(Forged::StoredNotAdopted { slot: b3_slot, .. }) =
        forge_next(&mut h, after_fork, after_fork + 6 * K).await
    else {
        panic!("B3 is forged, stored and not adopted");
    };
    assert_eq!(
        h.chain_db_tip_point().await,
        a2_point,
        "B3 selects no chain that B3 is not on"
    );
    assert_eq!(h.ledger_tip_point().await, a2_point);
    assert_eq!(
        counter(&h.node.metrics.blocks_forged),
        forged_before,
        "B3 is not adopted"
    );
    assert_eq!(
        counter(&h.node.metrics.forge_deferred),
        deferred_before + 1,
        "TraceDidntAdoptBlock for B3, which extends the selection: the LoE holds it back"
    );
    assert_eq!(counter(&h.node.metrics.forge_race_lost), lost_before);

    h.node.reprocess_stored_blocks().await;
    let f4 = Point::Specific(SlotNo(fork[2].0), fork[2].1);
    assert_eq!(
        h.chain_db_tip_point().await,
        f4,
        "the reprocess selects the fork"
    );
    assert_eq!(h.ledger_tip_point().await, f4, "and the ledger follows");

    // Forging goes on, on the fork: F4 is two past the LoE tip F2, so the next
    // block is within k and is adopted.
    reseed_stake(&h, &stake).await;
    let next = forge_next(&mut h, b3_slot + 1, b3_slot + 1 + 6 * K)
        .await
        .expect("the producer forges again");
    assert!(
        matches!(next, Forged::Adopted { .. }),
        "forging continues on the selected chain: {next:?}"
    );
}

/// The ChainDB selection is A1 while the ledger is on A2 (the store fell back
/// under the ledger). The producer forges B3 on the ledger tip A2; its pass
/// switches the ChainDB to A1 A2 B3, a fork that ends in B3. The shared
/// handler replays A2 and B3, and B3 is the tip of both: adopted.
#[tokio::test(flavor = "multi_thread")]
async fn a_forge_whose_pass_switches_to_a_chain_ending_in_its_block_adopts_it() {
    let (mut h, tip) = producer().await;
    let a1 = Point::Specific(SlotNo(tip), tip_hash(&h.ledger_tip_point().await));
    let Some(Forged::Adopted { slot: a2_slot, .. }) =
        forge_next(&mut h, tip + 1, tip + 1 + 6 * K).await
    else {
        panic!("A2 is forged and adopted");
    };
    h.node
        .chain_db
        .write()
        .await
        .rollback_to_point(&a1)
        .expect("selection back to A1");
    assert_eq!(h.chain_db_tip_point().await, a1);
    let forged_before = counter(&h.node.metrics.blocks_forged);

    forge_until_chain_db_moves(&mut h, &a1, a2_slot + 1, a2_slot + 1 + 6 * K).await;

    let tip_now = h.ledger_tip_point().await;
    assert_eq!(h.chain_db_tip_point().await, tip_now, "both tips agree");
    assert_eq!(
        counter(&h.node.metrics.blocks_forged),
        forged_before + 1,
        "TraceAdoptedBlock for B3"
    );
    let db = h.node.chain_db.read().await;
    let (_, bn) = db
        .get_volatile_block_meta(&tip_hash(&tip_now))
        .expect("the tip is stored");
    let (_, a1_no) = db.get_volatile_block_meta(&tip_hash(&a1)).expect("A1");
    assert_eq!(bn.0, a1_no.0 + 2, "the tip is B3, on A2");
}

/// As above, but the ledger cannot apply B3 after the switch: the output its
/// first transaction spends was created on A2 only in the ledger the forge
/// read, so replaying A2 from the ChainDB does not recreate it. The replay
/// refuses B3, and the forge reports it as Haskell does
/// (`TraceForgedInvalidBlock`, not `TraceDidntAdoptBlock`) and takes ALL of
/// B3's transactions out of the mempool, the second one too, though it is
/// still valid on the ledger the node ends on (`removeTxsEvenIfValid`,
/// `Forge.hs` L298-309). Ledger and ChainDB end on A2.
#[tokio::test(flavor = "multi_thread")]
async fn a_forged_block_the_switch_replay_refuses_has_its_transactions_evicted() {
    use super::startup_replay_tests::{output_to, signed_spend, spender};
    use dugite_primitives::transaction::TransactionInput;

    let (mut h, tip) = producer().await;
    let a1 = Point::Specific(SlotNo(tip), tip_hash(&h.ledger_tip_point().await));
    let stake = seeded_stake(&h).await;
    let Some(Forged::Adopted {
        slot: a2_slot,
        hash: a2,
    }) = forge_next(&mut h, tip + 1, tip + 1 + 6 * K).await
    else {
        panic!("A2 is forged and adopted");
    };
    let input = TransactionInput {
        transaction_id: Hash32::from_bytes([0x5c; 32]),
        index: 0,
    };
    // Not recorded in any block's diff: a rollback leaves it in place, so the
    // second transaction is valid on every ledger of this test.
    let lasting = TransactionInput {
        transaction_id: Hash32::from_bytes([0x5d; 32]),
        index: 0,
    };
    {
        let mut ls = h.node.ledger_state.write().await;
        let out = output_to(&spender(), 10_000_000);
        ls.utxo.utxo_set.insert(input.clone(), out.clone());
        ls.utxo
            .utxo_set
            .insert(lasting.clone(), output_to(&spender(), 10_000_000));
        let (_, last, diff) = ls.utxo.diff_seq.diffs.back_mut().expect("A2's diff");
        assert_eq!(*last, a2);
        diff.record_insert(input.clone(), out);
    }
    let tx = signed_spend(&spender(), input, 10_000_000);
    let tx_hash = tx.hash;
    h.node.mempool.add_tx(tx_hash, tx, 200).expect("pooled");
    let valid = signed_spend(&spender(), lasting, 10_000_000);
    let valid_hash = valid.hash;
    h.node
        .mempool
        .add_tx(valid_hash, valid, 200)
        .expect("pooled");
    h.node
        .chain_db
        .write()
        .await
        .rollback_to_point(&a1)
        .expect("selection back to A1");
    let forged_before = counter(&h.node.metrics.blocks_forged);
    let lost_before = counter(&h.node.metrics.forge_race_lost);

    let mut slot = a2_slot + 1;
    while h.node.mempool.contains(&tx_hash) && slot < a2_slot + 1 + 6 * K {
        h.node.try_forge_block_at(SlotNo(slot)).await;
        slot += 1;
    }

    assert!(
        !h.node.mempool.contains(&tx_hash),
        "the refused block's transaction left the mempool"
    );
    assert!(
        !h.node.mempool.contains(&valid_hash),
        "its other transaction left too, though still valid"
    );
    assert_eq!(
        counter(&h.node.metrics.forge_race_lost),
        lost_before,
        "TraceForgedInvalidBlock, not TraceDidntAdoptBlock"
    );
    let a2_point = Point::Specific(SlotNo(a2_slot), a2);
    assert_eq!(h.ledger_tip_point().await, a2_point);
    assert_eq!(h.chain_db_tip_point().await, a2_point);
    assert_eq!(
        counter(&h.node.metrics.blocks_forged),
        forged_before,
        "no TraceAdoptedBlock"
    );
    // Forging goes on.
    reseed_stake(&h, &stake).await;
    let next = forge_next(&mut h, slot, slot + 6 * K)
        .await
        .expect("the producer forges again");
    assert!(matches!(next, Forged::Adopted { .. }), "{next:?}");
}

/// A chain-selection outcome the forge has no handling for (here: no answer,
/// the selection runner is gone) leaves the ledger's position against the
/// ChainDB unknown. The forge reports it and forges nothing more, even once
/// selection works again.
#[tokio::test(flavor = "multi_thread")]
async fn a_forge_outcome_with_no_handling_stops_forging() {
    let (mut h, tip) = producer().await;
    let live = h.node.chain_sel_handle.take();
    let (dead, runner) = dugite_storage::ChainSelHandle::new(Arc::clone(&h.node.chain_db));
    drop(runner);
    h.node.chain_sel_handle = Some(dead);
    let before = h.ledger_tip_point().await;
    assert_eq!(counter(&h.node.metrics.forging_stopped), 0);
    let elected = |h: &Harness| {
        counter(&h.node.metrics.leader_checks_total)
            - counter(&h.node.metrics.leader_checks_not_elected)
    };
    // Up to the first slot the pool leads: the forge forges, gets no answer.
    let elected_before = elected(&h);
    let mut slot = tip + 1;
    while elected(&h) == elected_before {
        assert!(
            slot < tip + 6 * K - 1,
            "the pool leads a slot early in the window"
        );
        h.node.try_forge_block_at(SlotNo(slot)).await;
        slot += 1;
    }
    assert_eq!(h.ledger_tip_point().await, before);
    assert_eq!(
        counter(&h.node.metrics.forging_stopped),
        1,
        "dugite_forging_stopped reports the stop"
    );

    // The rest of the forecast window (3k/f = 6k slots past the tip), with
    // selection working again: no slot is even checked for leadership.
    h.node.chain_sel_handle = live;
    let checks = counter(&h.node.metrics.leader_checks_total);
    for s in slot..tip + 6 * K {
        h.node.try_forge_block_at(SlotNo(s)).await;
    }
    assert_eq!(
        counter(&h.node.metrics.leader_checks_total),
        checks,
        "no leadership check after an unhandled outcome"
    );
    assert_eq!(
        h.ledger_tip_point().await,
        before,
        "nothing is forged after an unhandled outcome"
    );
    assert_eq!(h.chain_db_tip_point().await, before);
    assert_eq!(counter(&h.node.metrics.is_block_producer), 0);
}

/// The fork-switch verdict when the replay left the ledger off the ChainDB
/// tip: forging stops. (The ChainDB is put back under the ledger here, as an
/// aborted replay can leave it.)
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_switch_that_leaves_the_ledger_off_the_chain_db_tip_stops_forging() {
    let (mut h, tip) = producer().await;
    let a1 = Point::Specific(SlotNo(tip), tip_hash(&h.ledger_tip_point().await));
    let Some(Forged::Adopted {
        slot: a2_slot,
        hash: a2,
    }) = forge_next(&mut h, tip + 1, tip + 1 + 6 * K).await
    else {
        panic!("A2 is forged and adopted");
    };
    let cbor = h
        .node
        .chain_db
        .read()
        .await
        .get_block(&a2)
        .unwrap()
        .expect("A2 stored");
    let a2_block = h.decode(&cbor).unwrap();
    h.node
        .chain_db
        .write()
        .await
        .rollback_to_point(&a1)
        .expect("selection back to A1");

    h.node
        .settle_forge_fork_switch(&a2_block, SlotNo(a2_slot))
        .await;
    assert_eq!(
        counter(&h.node.metrics.forging_stopped),
        1,
        "dugite_forging_stopped reports the stop"
    );

    let ledger = h.ledger_tip_point().await;
    for slot in a2_slot + 1..a2_slot + 1 + 6 * K {
        h.node.try_forge_block_at(SlotNo(slot)).await;
    }
    assert_eq!(h.ledger_tip_point().await, ledger, "nothing is forged");
    assert_eq!(h.chain_db_tip_point().await, a1, "nothing is stored");
}

// ── The LoE the real GSM actor publishes ────────────────────────────────────

/// The real GSM actor (`gsm::run_gsm_actor`) on a harness node's ChainDB,
/// era history and LoE slot, as `Node::run` spawns it, with its peer registry.
/// The SyncStatus events the emitter sends every second are sent by
/// [`GsmActor::status`], one at a time.
pub(super) struct GsmActor {
    pub(super) registry: Arc<crate::genesis_peer_state::PeerStateRegistry>,
    event_tx: tokio::sync::mpsc::Sender<crate::gsm::GsmEvent>,
    snapshot_rx: tokio::sync::watch::Receiver<crate::gsm::GsmSnapshot>,
    _action_rx: tokio::sync::mpsc::Receiver<crate::gsm::GddAction>,
    loe_out: Arc<arc_swap::ArcSwap<LoeState>>,
    task: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

impl Drop for GsmActor {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl GsmActor {
    /// Spawn the actor (Genesis mode, no marker, an old tip: it starts in
    /// PreSyncing) and wait for its first LoE publication.
    pub(super) async fn spawn(h: &Harness, k: u64, min_active_blp: usize) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = crate::gsm::GsmConfig {
            min_active_blp,
            min_caught_up_dwell_secs: 0,
            anti_thundering_herd_max_secs: 0,
            gdd_rate_limit_ms: 2,
            security_param_k: k,
            marker_path: dir.path().join("caught_up.marker"),
            ..Default::default()
        };
        let registry = crate::genesis_peer_state::PeerStateRegistry::new();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let (snapshot_tx, snapshot_rx) = tokio::sync::watch::channel(crate::gsm::GsmSnapshot {
            state: crate::gsm::GenesisSyncState::PreSyncing,
            loe_slot: None,
            genesis_mode: true,
        });
        let (action_tx, action_rx) = tokio::sync::mpsc::channel(64);
        let loe_out = Arc::clone(&h.node.loe_out);
        let before = loe_out.load_full();
        let task = tokio::spawn(crate::gsm::run_gsm_actor(
            config,
            true,
            registry.clone(),
            Arc::clone(&h.node.chain_db),
            crate::node::plausible_candidate::OurChain {
                chain_db: Arc::clone(&h.node.chain_db),
                candidates: Arc::default(),
                k,
            },
            Arc::clone(&h.node.era_history),
            Arc::clone(&loe_out),
            Arc::clone(&h.node.reselect),
            Some(200_000),
            event_rx,
            snapshot_tx,
            action_tx,
        ));
        let actor = GsmActor {
            registry,
            event_tx,
            snapshot_rx,
            _action_rx: action_rx,
            loe_out,
            task,
            _dir: dir,
        };
        actor.wait_for_publication(&before).await;
        actor
    }

    async fn wait_for_publication(&self, before: &Arc<LoeState>) {
        let waited = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while Arc::ptr_eq(&self.loe_out.load_full(), before) {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await;
        assert!(waited.is_ok(), "the GSM actor published no LoE in 30 s");
    }

    /// Wait until the actor has taken every event sent and published what
    /// follows from them. It publishes the LoE, then the state: the state of
    /// one run is out once a later run has published its LoE.
    pub(super) async fn settle(&self) {
        while self.event_tx.capacity() < self.event_tx.max_capacity() {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        for _ in 0..2 {
            let before = self.loe_out.load_full();
            self.event_tx
                .send(crate::gsm::GsmEvent::PeerActive {
                    addr: "198.51.100.1:3001".parse().unwrap(),
                })
                .await
                .expect("actor running");
            self.wait_for_publication(&before).await;
        }
    }

    /// Send the SyncStatus the emitter sends for `active_blp_count` and the
    /// node's current selection, and wait until the actor has published the
    /// LoE of the state it is then in. Returns that state.
    pub(super) async fn status(
        &self,
        h: &Harness,
        active_blp_count: usize,
    ) -> crate::gsm::GenesisSyncState {
        let selection_block_no = h
            .node
            .chain_db
            .read()
            .await
            .get_tip_info()
            .map(|(_, _, bn)| bn.0)
            .unwrap_or(0);
        self.event_tx
            .send(crate::gsm::GsmEvent::SyncStatus {
                active_blp_count,
                selection_block_no,
                selection_hash: None,
                // A producer forging now has a fresh tip.
                tip_age_secs: 0,
            })
            .await
            .expect("actor running");
        self.settle().await;
        self.snapshot_rx.borrow().state
    }
}

/// Syncing, through the real GSM actor: the one peer's chain leaves ours at
/// A1, so the LoE the actor publishes is the peer's chain from the immutable
/// tip, A1 then the peer's block, and does not contain our A2. A block forged
/// on A2 leaves the LoE fragment before its tip and is trimmed to A1
/// (`trimToLoE`'s `candPrefix`): stored and not adopted, as in Haskell, where
/// `sharedCandidatePrefix` takes only the peers' candidates.
///
/// Before: the actor put our whole selection (A1 A2) under the peers' shared
/// extension, so our own blocks were always on the LoE and B3 was adopted.
#[tokio::test(flavor = "multi_thread")]
async fn syncing_the_gsm_loe_is_the_peers_chain_and_trims_our_blocks_off_it() {
    let (mut h, tip) = producer().await;
    let a1 = tip_hash(&h.ledger_tip_point().await);
    let Some(Forged::Adopted {
        slot: a2_slot,
        hash: a2,
    }) = forge_next(&mut h, tip + 1, tip + 1 + 6 * K).await
    else {
        panic!("A2 is forged and adopted (the LoE is off)");
    };
    let a2_point = Point::Specific(SlotNo(a2_slot), a2);

    let actor = GsmActor::spawn(&h, K, 1).await;
    let peer: std::net::SocketAddr = "198.51.100.7:3001".parse().unwrap();
    let st = actor.registry.register(
        peer,
        crate::genesis_peer_state::FragAnchor::Point(tip, *a1.as_bytes()),
    );
    let theirs = crate::genesis_peer_state::FragEntry {
        slot: a2_slot + 1,
        hash: [0xF2; 32],
        block_no: 1,
    };
    st.on_roll_forward(theirs);
    assert_eq!(
        actor.status(&h, 1).await,
        crate::gsm::GenesisSyncState::Syncing,
        "the HAA holds; the peer is not idle, so not CaughtUp"
    );
    match &**h.node.loe_out.load() {
        LoeState::Fragment {
            anchor, entries, ..
        } => {
            assert_eq!(*anchor, None, "anchored at the immutable tip (Origin)");
            assert_eq!(
                entries.iter().map(|p| p.hash).collect::<Vec<_>>(),
                vec![*a1.as_bytes(), theirs.hash],
                "the LoE is the peer's chain: A1, then its block"
            );
        }
        other => panic!("Syncing publishes a fragment: {other:?}"),
    }

    let f = forge_next(&mut h, a2_slot + 1, a2_slot + 1 + 6 * K)
        .await
        .expect("the producer forges");
    assert!(
        matches!(f, Forged::StoredNotAdopted { .. }),
        "a forged block off the peers' common prefix is not adopted: {f:?}"
    );
    assert_eq!(h.ledger_tip_point().await, a2_point);
    assert_eq!(h.chain_db_tip_point().await, a2_point);
}

/// Syncing, through the real GSM actor, with the peer on our chain (its
/// fragment starts at our tip): the LoE reaches our tip and a block forged on
/// it is adopted.
#[tokio::test(flavor = "multi_thread")]
async fn syncing_a_peer_on_our_chain_puts_our_selection_on_the_gsm_loe() {
    let (mut h, tip) = producer().await;
    let a1 = tip_hash(&h.ledger_tip_point().await);
    let actor = GsmActor::spawn(&h, K, 1).await;
    let peer: std::net::SocketAddr = "198.51.100.8:3001".parse().unwrap();
    actor.registry.register(
        peer,
        crate::genesis_peer_state::FragAnchor::Point(tip, *a1.as_bytes()),
    );
    assert_eq!(
        actor.status(&h, 1).await,
        crate::gsm::GenesisSyncState::Syncing
    );
    match &**h.node.loe_out.load() {
        LoeState::Fragment { entries, .. } => assert_eq!(
            entries.iter().map(|p| p.hash).collect::<Vec<_>>(),
            vec![*a1.as_bytes()],
            "the LoE is our selection up to where the peer's fragment starts"
        ),
        other => panic!("Syncing publishes a fragment: {other:?}"),
    }
    let f = forge_next(&mut h, tip + 1, tip + 1 + 6 * K)
        .await
        .expect("the producer forges");
    assert!(matches!(f, Forged::Adopted { .. }), "{f:?}");
}

/// Syncing, through the real GSM actor: the peers' chain changes from one block
/// to another of the SAME slot, ours. The LoE fragment's head hash changed, so
/// chain selection is re-triggered (`Genesis/Governor.hs` L180-184) and the
/// block it deferred is selected and applied, without another block.
///
/// Before: the reprocess was keyed on the LoE tip's slot, and the block waited.
#[tokio::test(flavor = "multi_thread")]
async fn syncing_a_new_loe_head_at_the_same_slot_reprocesses_the_deferred_block() {
    use crate::genesis_peer_state::{FragAnchor, FragEntry};
    let (mut h, tip) = producer().await;
    h.node.forging.replace(None).await;
    let a1_point = h.ledger_tip_point().await;
    let a1 = tip_hash(&a1_point);
    let (slot, cbor) = h
        .honest_leader_block(Era::Conway, PV, tip + 1, tip + 1 + 6 * K, 2, a1)
        .await;

    let actor = GsmActor::spawn(&h, K, 1).await;
    let register = |n: u8, hash: [u8; 32]| {
        let addr: std::net::SocketAddr = format!("198.51.100.{n}:3001").parse().unwrap();
        let st = actor
            .registry
            .register(addr, FragAnchor::Point(tip, *a1.as_bytes()));
        st.on_roll_forward(FragEntry {
            slot,
            hash,
            block_no: 1,
        });
        addr
    };
    let other = register(7, [0xF2; 32]);
    assert_eq!(
        actor.status(&h, 1).await,
        crate::gsm::GenesisSyncState::Syncing
    );
    let block = h.deliver(&cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        a1_point,
        "off the LoE: deferred"
    );
    assert!(h.node.reselect.take(), "for the first LoE head");
    h.node.reprocess_stored_blocks().await;
    assert_eq!(h.ledger_tip_point().await, a1_point, "still off the LoE");

    actor.registry.deregister(&other);
    register(8, *block.hash().as_bytes());
    actor.settle().await;
    assert!(
        h.node.reselect.take(),
        "the LoE head is another block of slot {slot}"
    );
    h.node.reprocess_stored_blocks().await;
    let want = Point::Specific(SlotNo(slot), *block.hash());
    assert_eq!(h.ledger_tip_point().await, want);
    assert_eq!(h.chain_db_tip_point().await, want);
}

/// Entering CaughtUp, through the real GSM actor: the LoE is disabled before
/// the reprocess it triggers (`Genesis/Governor.hs` L172-174), which selects
/// the blocks deferred so far, however many.
///
/// Before: the reprocess could run under Syncing's LoE, and nothing ran it
/// again.
#[tokio::test(flavor = "multi_thread")]
async fn entering_caught_up_reprocesses_the_deferred_blocks_with_the_loe_off() {
    let (mut h, tip) = producer().await;
    h.node.forging.replace(None).await;
    let a1 = tip_hash(&h.ledger_tip_point().await);
    let actor = GsmActor::spawn(&h, K, 1).await;
    // k = 3 past Origin: blocks 2 and 3 are adopted, 4 to 6 deferred.
    let blocks = deliver_chain(&mut h, tip + 1, a1, 2..=6).await;
    let point = |i: usize| Point::Specific(SlotNo(blocks[i].0), blocks[i].1);
    assert_eq!(h.ledger_tip_point().await, point(1), "PreSyncing");

    // One idle peer that has sent no header past our block 1.
    actor
        .registry
        .register(
            "198.51.100.9:3001".parse().unwrap(),
            crate::genesis_peer_state::FragAnchor::Point(tip, *a1.as_bytes()),
        )
        .on_await_reply();
    assert_eq!(
        actor.status(&h, 1).await,
        crate::gsm::GenesisSyncState::Syncing
    );
    assert!(h.node.reselect.take(), "the LoE head is block 1 now");
    h.node.reprocess_stored_blocks().await;
    assert_eq!(h.ledger_tip_point().await, point(2), "k past block 1");

    assert_eq!(
        actor.status(&h, 1).await,
        crate::gsm::GenesisSyncState::CaughtUp
    );
    assert!(h.node.reselect.take(), "on entering CaughtUp");
    h.node.reprocess_stored_blocks().await;
    assert_eq!(h.ledger_tip_point().await, point(4));
    assert_eq!(h.chain_db_tip_point().await, point(4));
}

// ── The switch replay validates the forged block fully ──────────────────────

/// Set in the child process [`run_in_trusted_catchup_child`] starts.
const TRUSTED_CATCHUP_CHILD: &str = "DUGITE_FORGE_LOE_TESTS_TRUSTED_CATCHUP_CHILD";

/// `DUGITE_TRUSTED_CATCHUP` is read once per process (`trusted_catchup_enabled`
/// caches it), so a test that needs it on runs its body in a child process of
/// this test binary, the only process with the variable set (as
/// `stored_header_tests` does). Returns `true` in the child, which then runs
/// the body; in the parent it requires that exactly this one test ran and
/// passed in the child, and returns `false`.
fn run_in_trusted_catchup_child(test: &str) -> bool {
    if std::env::var_os(TRUSTED_CATCHUP_CHILD).is_some() {
        assert_eq!(
            std::env::var("DUGITE_TRUSTED_CATCHUP").as_deref(),
            Ok("1"),
            "the child runs with trusted catchup on"
        );
        return true;
    }
    let name = format!("node::forge_loe_tests::{test}");
    let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([name.as_str(), "--exact", "--test-threads=1"])
        .env(TRUSTED_CATCHUP_CHILD, "1")
        .env("DUGITE_TRUSTED_CATCHUP", "1")
        .output()
        .expect("start the child test process");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains("test result: ok. 1 passed;"),
        "`{name}` must run and pass in the child ({}):\n{stdout}\n{stderr}",
        out.status
    );
    false
}

/// A forged block that full validation refuses must be refused by the switch
/// replay, whatever `DUGITE_TRUSTED_CATCHUP` says. B3 carries a transaction
/// whose witness is by the wrong key: `ApplyOnly` (and the witness-dropping
/// decoder it uses) accepts it, full validation refuses it (missing key
/// witness). The ChainDB was rolled back under the ledger, so B3's selection
/// pass is a switch, A2 then B3, and it goes the way the forge's
/// `TriggeredFork` arm takes it: the shared `apply_fork_switch_plan`, then the
/// forge's verdict. Haskell's `validateFork` APPLIES (fully validates) every
/// block it has not applied before (LedgerDB/Forker.hs L344-357, L431-449,
/// ouroboros-consensus 5.5.0.0). B3 is refused and put in the invalid set, its
/// transaction leaves the mempool (`TraceForgedInvalidBlock`), and ledger and
/// ChainDB both end on A2.
///
/// The forge's mempool snapshot checks witnesses, so the real forge never puts
/// this transaction in a block; the block is built with the forge's block
/// builder instead, and handed to chain selection as the forge hands it.
///
/// Before: the replay took `DUGITE_TRUSTED_CATCHUP` for the whole switch and
/// applied B3 with `ApplyOnly`: adopted, never validated.
#[tokio::test(flavor = "multi_thread")]
async fn a_forged_block_that_fails_full_validation_is_refused_by_the_switch_replay() {
    if !run_in_trusted_catchup_child(
        "a_forged_block_that_fails_full_validation_is_refused_by_the_switch_replay",
    ) {
        return;
    }
    use super::startup_replay_tests::{output_to, signed_spend, spender};
    use dugite_primitives::transaction::TransactionInput;

    let (mut h, tip) = producer().await;
    let a1 = Point::Specific(SlotNo(tip), tip_hash(&h.ledger_tip_point().await));
    let Some(Forged::Adopted {
        slot: a2_slot,
        hash: a2,
    }) = forge_next(&mut h, tip + 1, tip + 1 + 6 * K).await
    else {
        panic!("A2 is forged and adopted");
    };
    // Not recorded in any block's diff: present on every ledger of the test.
    let input = TransactionInput {
        transaction_id: Hash32::from_bytes([0x5e; 32]),
        index: 0,
    };
    h.node
        .ledger_state
        .write()
        .await
        .utxo
        .utxo_set
        .insert(input.clone(), output_to(&spender(), 10_000_000));
    let intruder = dugite_crypto::keys::PaymentSigningKey::from_bytes(&[0x45; 32]).expect("key");
    let tx = signed_spend(&intruder, input, 10_000_000);
    let tx_hash = tx.hash;
    h.node
        .mempool
        .add_tx(tx_hash, tx.clone(), 200)
        .expect("pooled");

    // B3 on A2, at a slot the pool leads, with the bad transaction.
    let (b3_slot, _) = h
        .honest_leader_block(Era::Conway, PV, a2_slot + 1, a2_slot + 1 + 6 * K, 3, a2)
        .await;
    let cbor = h
        .forge_at_with_txs(Era::Conway, PV, b3_slot, 3, a2, vec![tx])
        .await;
    let b3 = h.decode(&cbor).expect("B3 decodes");
    assert_eq!(b3.transactions.len(), 1);

    h.node
        .chain_db
        .write()
        .await
        .rollback_to_point(&a1)
        .expect("selection back to A1");
    let forged_before = counter(&h.node.metrics.blocks_forged);
    let lost_before = counter(&h.node.metrics.forge_race_lost);

    let handle = h.node.chain_sel_handle.clone().expect("chain selection");
    let verdict = handle
        .submit_block(*b3.hash(), SlotNo(b3_slot), b3.block_number(), a2, cbor)
        .await;
    let Some(dugite_storage::AddBlockResult::TriggeredFork {
        intersection_hash,
        intersection_slot,
        rollback,
        apply,
    }) = verdict
    else {
        panic!("B3's selection pass switches to A2 B3: {verdict:?}");
    };
    assert_eq!(apply, vec![a2, *b3.hash()]);
    h.node
        .apply_fork_switch_plan(None, intersection_hash, intersection_slot, rollback, apply)
        .await;
    h.node.settle_forge_fork_switch(&b3, SlotNo(b3_slot)).await;

    let a2_point = Point::Specific(SlotNo(a2_slot), a2);
    assert_eq!(h.ledger_tip_point().await, a2_point, "B3 is not adopted");
    assert_eq!(
        h.chain_db_tip_point().await,
        a2_point,
        "the ledger tip is the ChainDB tip"
    );
    assert!(
        h.is_marked_invalid(b3.hash()).await,
        "B3 is in the invalid set"
    );
    assert_eq!(
        counter(&h.node.metrics.blocks_forged),
        forged_before,
        "no TraceAdoptedBlock"
    );
    assert_eq!(
        counter(&h.node.metrics.forge_race_lost),
        lost_before,
        "TraceForgedInvalidBlock, not TraceDidntAdoptBlock"
    );
    assert!(
        !h.node.mempool.contains(&tx_hash),
        "the refused block's transaction left the mempool"
    );
}

// ── A peer behind our k window is not a Syncing LoE candidate ───────────────

/// Syncing, through the real GSM actor and the real ChainSync client, with one
/// up-to-date peer and one peer whose chain ends at our immutable tip, with
/// more than k blocks of ours above it: the immutable tip is not in our k
/// window. Haskell's ChainSync client offers only that window (Client.hs
/// L1056-1064, ouroboros-consensus 5.5.0.0), as dugite's does, so this peer
/// answers `MsgIntersectNotFound` and the client terminates (L1077-1079): it is
/// never a candidate, and the LoE is the up-to-date peer's chain. It advances as that peer's chain does: our forged block and a
/// fetched block are adopted.
///
/// Before: the client followed the lagging peer; its candidate was empty at
/// the immutable tip (`sharedCandidatePrefix`, Genesis/Governor.hs L294-311),
/// and so was the LoE, for as long as the peer stayed connected.
#[tokio::test(flavor = "multi_thread")]
async fn syncing_a_peer_behind_our_k_window_is_not_a_gsm_loe_candidate() {
    let (mut h, tip) = producer().await;
    h.node.volatile_retain_override = Some(K);
    let tip_info = |db: &dugite_storage::ChainDB| {
        let (slot, hash, bn) = db.get_tip_info().expect("a tip");
        (slot.0, hash, bn.0)
    };
    // Our blocks, oldest first: (slot, hash, block number).
    let mut ours = vec![tip_info(&*h.node.chain_db.read().await)];
    // Forge on, LoE off, until the ImmutableDB holds a block.
    let mut slot = tip + 1;
    while h
        .node
        .chain_db
        .read()
        .await
        .get_immutable_tip_point()
        .is_none()
    {
        let Some(Forged::Adopted { slot: s, .. }) = forge_next(&mut h, slot, slot + 6 * K).await
        else {
            panic!("the producer forges and adopts while the LoE is off");
        };
        ours.push(tip_info(&*h.node.chain_db.read().await));
        h.node.run_background_maintenance().await;
        slot = s + 1;
        assert!(
            slot < tip + 40 * K,
            "the ImmutableDB never received a block"
        );
    }
    // One more, not flushed: k + 1 volatile blocks, so the window ends above
    // the immutable tip.
    let Some(Forged::Adopted { slot: s, .. }) = forge_next(&mut h, slot, slot + 6 * K).await else {
        panic!("the producer forges and adopts while the LoE is off");
    };
    ours.push(tip_info(&*h.node.chain_db.read().await));
    slot = s + 1;
    let Some(Point::Specific(imm_slot, imm_hash)) =
        h.node.chain_db.read().await.get_immutable_tip_point()
    else {
        panic!("an immutable tip");
    };
    let imm_point = Point::Specific(imm_slot, imm_hash);
    assert!(
        !h.node
            .chain_db
            .read()
            .await
            .intersection_window(K)
            .contains(&imm_point),
        "test setup: the immutable tip is below our k window"
    );
    let imm_block_no = ours
        .iter()
        .find(|(_, hash, _)| *hash == imm_hash)
        .map(|(_, _, bn)| *bn)
        .expect("the immutable tip is one of our blocks");
    let (our_tip_slot, our_tip_hash, _) = *ours.last().unwrap();

    let actor = GsmActor::spawn(&h, K, 1).await;
    // The up-to-date peer: its fragment starts at our tip.
    let ahead: std::net::SocketAddr = "198.51.100.21:3001".parse().unwrap();
    let ahead_state = actor.registry.register(
        ahead,
        crate::genesis_peer_state::FragAnchor::Point(our_tip_slot, *our_tip_hash.as_bytes()),
    );
    // The lagging peer, through the real ChainSync client: its chain
    // is ours up to the immutable tip.
    let (mut lc, mut failures) = super::connection_lifecycle::tests::lifecycle_on(
        Arc::clone(&h.node.chain_db),
        Arc::clone(&h.node.ledger_state),
        actor.registry.clone(),
        K,
    );
    let behind: std::net::SocketAddr = "198.51.100.22:3001".parse().unwrap();
    let lagging: Vec<(u64, [u8; 32])> = ours
        .iter()
        .filter(|(s, _, _)| *s <= imm_slot.0)
        .map(|(s, hash, _)| (*s, *hash.as_bytes()))
        .collect();
    let peer_has = move |p: &dugite_network::codec::Point| match p {
        dugite_network::codec::Point::Origin => true,
        dugite_network::codec::Point::Specific(s, hash) => lagging.contains(&(*s, *hash)),
    };
    let (offered, outcome, session) = super::connection_lifecycle::tests::drive_intersection(
        &mut lc,
        &mut failures,
        behind,
        peer_has,
        (imm_slot.0, imm_hash, imm_block_no),
    )
    .await;
    assert!(
        !offered.contains(&dugite_network::codec::Point::Specific(
            imm_slot.0,
            *imm_hash.as_bytes()
        )),
        "the immutable tip is not one of our last k blocks: {offered:?}"
    );

    assert_eq!(
        actor.status(&h, 1).await,
        crate::gsm::GenesisSyncState::Syncing
    );
    let selection: Vec<[u8; 32]> = h
        .node
        .chain_db
        .read()
        .await
        .volatile_selected_points()
        .into_iter()
        .map(|(_, hash)| hash)
        .collect();
    let loe_hashes = |h: &Harness| match &**h.node.loe_out.load() {
        LoeState::Fragment { entries, .. } => entries.iter().map(|p| p.hash).collect::<Vec<_>>(),
        other => panic!("Syncing publishes a fragment: {other:?}"),
    };
    assert!(!selection.is_empty());
    assert_eq!(
        loe_hashes(&h),
        selection,
        "the LoE is the up-to-date peer's chain: our selection up to its tip"
    );

    // Our block is adopted, and the LoE advances as the peer's chain does.
    let Some(Forged::Adopted {
        slot: b_slot,
        hash: b,
    }) = forge_next(&mut h, slot, slot + 6 * K).await
    else {
        panic!("a forged block on the LoE is adopted");
    };
    let b_block_no = h
        .node
        .chain_db
        .read()
        .await
        .get_tip_info()
        .map(|(_, _, bn)| bn.0)
        .expect("a tip");
    ahead_state.on_roll_forward(crate::genesis_peer_state::FragEntry {
        slot: b_slot,
        hash: *b.as_bytes(),
        block_no: b_block_no,
    });
    actor.status(&h, 1).await;
    assert_eq!(
        loe_hashes(&h).last(),
        Some(b.as_bytes()),
        "the LoE advances to our block, which the peer now has"
    );

    // A fetched block on it is adopted.
    let (c_slot, cbor) = h
        .honest_leader_block(
            Era::Conway,
            PV,
            b_slot + 1,
            b_slot + 1 + 6 * K,
            b_block_no + 2,
            b,
        )
        .await;
    let c = h.deliver(&cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(c_slot), *c.hash()),
        "the fetched block is adopted"
    );
    assert_eq!(
        h.chain_db_tip_point().await,
        Point::Specific(SlotNo(c_slot), *c.hash())
    );
    assert_eq!(
        outcome,
        super::connection_lifecycle::tests::IntersectionOutcome::Ended(
            super::sync::ChainSyncClientResult::ForkTooDeep
        ),
        "the lagging peer's ChainSync ended (Haskell ForkTooDeep)"
    );
    session.end().await;
}
