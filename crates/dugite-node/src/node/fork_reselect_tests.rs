//! After a fork replay is abandoned, chain selection runs again.
//!
//! The VolatileDB switch is committed before the fork is replayed, so a block
//! that fails mid-replay leaves the selected chain at the fork's intersection.
//! Haskell validates a candidate BEFORE it replaces the current chain: a bad
//! candidate leaves the current chain in place, or hands over its valid prefix
//! when that is preferred (`ChainSel.hs`, `chainSelection`'s `go`,
//! ouroboros-consensus 5.4.0.1). These tests drive the real node
//! (`apply_fetched_block`, `ChainSelHandle`, `apply_fork_switch_plan`) as
//! `body_binding_tests` does.

use dugite_primitives::block::Block;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;

use super::body_binding_tests::{forge_with, honest_and_substituted, missing_input_spend, point};
use super::era_tag_tests::Harness;
use super::startup_replay_tests::extend;

const PV: u64 = 10;

/// Store `cbor` in the ChainDB without chain selection (a side-fork block
/// already held, as after an earlier fetch).
async fn store_only(h: &mut Harness, cbor: &[u8]) -> Block {
    let block = h.decode(cbor).unwrap();
    h.node
        .chain_db
        .write()
        .await
        .add_block(
            *block.hash(),
            block.slot(),
            block.block_number(),
            *block.prev_hash(),
            cbor.to_vec(),
        )
        .expect("store the block");
    block
}

/// Selected chain A -> X. The fork A -> P -> B -> E is longer and is switched
/// to when E arrives; B's stored copy carries a substituted body, so replay
/// removes it. P is as long as X and not better, so the current chain X stays
/// selected: the tip must not fall back to A.
#[tokio::test(flavor = "multi_thread")]
async fn failed_fork_replay_keeps_the_current_chain_when_the_prefix_is_not_better() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    let x = extend(&mut h, a.0 + 1, 2, a.1).await;

    // P is more than the 5-slot Conway window after X: it cannot win a tiebreak.
    let (p_slot, p_cbor) = h
        .honest_leader_block(Era::Conway, PV, x.0 + 20, x.0 + 300, 2, a.1)
        .await;
    let p = h.deliver(&p_cbor).await;
    assert_eq!(h.ledger_tip_point().await, point(x), "P is a side fork");
    let (b_slot, b_honest, b_bad) = honest_and_substituted(&mut h, (p_slot, *p.hash()), 3).await;
    let b = h.decode(&b_honest).unwrap();
    let (_, e_cbor) = h
        .honest_leader_block(Era::Conway, PV, b_slot + 1, b_slot + 200, 4, *b.hash())
        .await;
    store_only(&mut h, &b_bad).await;

    h.deliver(&e_cbor).await;

    assert!(
        !h.node.chain_db.read().await.has_block(b.hash()),
        "the substituted copy is removed"
    );
    assert_eq!(
        h.ledger_tip_point().await,
        point(x),
        "the current chain stays selected; the tip does not fall back to the intersection"
    );
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
}

/// Selected chain A -> X (height 2). The fork A -> P1 -> P2 -> B -> E is
/// switched to when E arrives; B is a block that fails the ledger. The valid
/// prefix A -> P1 -> P2 (height 3) is longer than X, so it becomes the chain.
#[tokio::test(flavor = "multi_thread")]
async fn failed_fork_replay_adopts_the_valid_prefix_when_it_is_preferred() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    let x = extend(&mut h, a.0 + 1, 2, a.1).await;

    let (p1_slot, p1_cbor) = h
        .honest_leader_block(Era::Conway, PV, x.0 + 20, x.0 + 300, 2, a.1)
        .await;
    let p1 = store_only(&mut h, &p1_cbor).await;
    let (p2_slot, p2_cbor) = h
        .honest_leader_block(Era::Conway, PV, p1_slot + 1, p1_slot + 200, 3, *p1.hash())
        .await;
    let p2 = store_only(&mut h, &p2_cbor).await;

    // B: a bound block that fails the ledger.
    let (b_slot, _) = h
        .honest_leader_block(Era::Conway, PV, p2_slot + 1, p2_slot + 200, 4, *p2.hash())
        .await;
    let b_cbor = forge_with(&mut h, b_slot, 4, *p2.hash(), vec![missing_input_spend()]).await;
    let b = store_only(&mut h, &b_cbor).await;
    let (_, e_cbor) = h
        .honest_leader_block(Era::Conway, PV, b_slot + 1, b_slot + 200, 5, *b.hash())
        .await;

    h.deliver(&e_cbor).await;

    assert!(h.is_marked_invalid(b.hash()).await, "B is rejected");
    assert_eq!(
        h.ledger_tip_point().await,
        point((p2_slot, *p2.hash())),
        "the valid prefix is longer than the old chain, so it is adopted"
    );
    assert_eq!(h.chain_db_tip_point().await, h.ledger_tip_point().await);
    assert_ne!(h.ledger_tip_point().await, point(x));
    let _: Hash32 = x.1;
}
