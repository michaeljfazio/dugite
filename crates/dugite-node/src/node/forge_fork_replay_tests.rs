//! The forge path's replay of the fork blocks before the node's own block.
//!
//! When the forge's chain selection switches to a fork that ends with the
//! node's own block, the blocks before it are replayed from the ChainDB onto
//! the ledger (`replay_forge_fork_prefix`). They are peer blocks, so they get
//! the peer fork replay's rules: the stored copy must bind to its header, a
//! failed apply is undone before the ledger lock is released, and a rejected
//! block goes through `reject_stored_block` so that only a body proven bound
//! to its header is cached as invalid. These tests drive that function on the
//! real node, as `body_binding_tests` does the peer path.

use dugite_ledger::state::BlockValidationMode;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::transaction::TransactionInput;

use super::body_binding_tests::{
    forge_with, honest_and_substituted, missing_input_spend, point, substitute_body,
};
use super::era_tag_tests::Harness;
use super::startup_replay_tests::{output_to, signed_spend_with_fee, spender};

const PV: u64 = 10;

/// Store `cbor` as a fork block: in the ChainDB, selected chain back on `parent`.
async fn store_fork_block(h: &mut Harness, cbor: &[u8], parent: (u64, Hash32)) -> Hash32 {
    let block = h.decode(cbor).unwrap();
    {
        let mut db = h.node.chain_db.write().await;
        db.add_block(
            *block.hash(),
            block.slot(),
            block.block_number(),
            *block.prev_hash(),
            cbor.to_vec(),
        )
        .expect("store the block");
        db.rollback_to_point(&point(parent)).unwrap();
    }
    *block.hash()
}

/// A spendable output in the ledger, and a spend of it paying `fee`.
async fn spendable_input(h: &Harness) -> TransactionInput {
    let input = TransactionInput {
        transaction_id: Hash32::from_bytes([0x46; 32]),
        index: 0,
    };
    h.node
        .ledger_state
        .write()
        .await
        .utxo
        .utxo_set
        .insert(input.clone(), output_to(&spender(), 10_000_000));
    input
}

fn spend(input: &TransactionInput, fee: u64) -> dugite_primitives::transaction::Transaction {
    signed_spend_with_fee(&spender(), input.clone(), 10_000_000, fee)
}

/// A copy whose body is another VALID body (the ledger alone would accept it)
/// is refused by the body-hash check: nothing is applied, nothing is cached,
/// the bytes are removed.
#[tokio::test(flavor = "multi_thread")]
async fn forge_replay_refuses_a_stored_copy_whose_body_does_not_bind() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    let input = spendable_input(&h).await;
    let (slot, _) = h
        .honest_leader_block(Era::Conway, PV, a.0 + 1, a.0 + 200, 2, a.1)
        .await;
    // Same body size, both valid spends of the same input.
    let honest = forge_with(&mut h, slot, 2, a.1, vec![spend(&input, 400_000)]).await;
    let other = forge_with(&mut h, slot, 2, a.1, vec![spend(&input, 500_000)]).await;
    let bad = substitute_body(&honest, &other);
    let bad_hash = store_fork_block(&mut h, &bad, a).await;
    assert_eq!(
        bad_hash,
        *h.decode(&honest).unwrap().hash(),
        "same header hash"
    );

    let replayed = h
        .node
        .replay_forge_fork_prefix(&[bad_hash], point(a), BlockValidationMode::ValidateAll)
        .await;

    assert!(!replayed, "the replay stops at a body that does not bind");
    assert_eq!(h.ledger_tip_point().await, point(a), "nothing was applied");
    assert!(!h.is_marked_invalid(&bad_hash).await, "hash not cached");
    assert!(
        !h.node.chain_db.read().await.has_block(&bad_hash),
        "the substituted bytes are removed"
    );
}

/// A body that does not bind AND fails the ledger: still not cached. Before,
/// the forge replay sent every ledger failure to `abandon_failed_fork`, which
/// cached the header hash and so let a peer blacklist an honest block.
#[tokio::test(flavor = "multi_thread")]
async fn forge_replay_does_not_cache_a_substituted_copy_that_fails_the_ledger() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    let (_, _honest, bad) = honest_and_substituted(&mut h, a, 2).await;
    let bad_hash = store_fork_block(&mut h, &bad, a).await;

    let replayed = h
        .node
        .replay_forge_fork_prefix(&[bad_hash], point(a), BlockValidationMode::ValidateAll)
        .await;

    assert!(!replayed);
    assert!(!h.is_marked_invalid(&bad_hash).await, "hash not cached");
    assert_eq!(h.ledger_tip_point().await, point(a));
}

/// A bound body that fails the ledger IS the block: cached invalid. The
/// failed apply is undone: the first transaction's fee, collected before the
/// second transaction failed, is not left in the ledger.
#[tokio::test(flavor = "multi_thread")]
async fn forge_replay_undoes_a_failed_apply_and_caches_a_bound_block() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    let input = spendable_input(&h).await;
    let (slot, _) = h
        .honest_leader_block(Era::Conway, PV, a.0 + 1, a.0 + 200, 2, a.1)
        .await;
    // tx1 is valid (and pays a fee); tx2 spends an output that does not exist.
    let cbor = forge_with(
        &mut h,
        slot,
        2,
        a.1,
        vec![spend(&input, 400_000), missing_input_spend()],
    )
    .await;
    let hash = store_fork_block(&mut h, &cbor, a).await;
    let fees_before = h.node.ledger_state.read().await.utxo.epoch_fees;

    let replayed = h
        .node
        .replay_forge_fork_prefix(&[hash], point(a), BlockValidationMode::ValidateAll)
        .await;

    assert!(!replayed);
    assert!(
        h.is_marked_invalid(&hash).await,
        "a bound body that fails the ledger is cached as invalid"
    );
    assert_eq!(h.ledger_tip_point().await, point(a));
    let ls = h.node.ledger_state.read().await;
    assert_eq!(
        ls.utxo.epoch_fees, fees_before,
        "the fee collected before the failing transaction was undone"
    );
    assert!(
        ls.utxo.utxo_set.contains(&input),
        "and the input it spent is back"
    );
}

/// A stored fork block whose header does not pass full Praos validation (the
/// pool was not elected in its slot, so its VRF leader proof fails) is
/// refused BEFORE the ledger sees it, as the peer fork replay refuses it. The
/// body binds and the ledger alone would apply it, so only the header check
/// stops it; its hash is the header's, so it is cached as invalid.
#[tokio::test(flavor = "multi_thread")]
async fn forge_replay_refuses_a_fork_block_with_an_invalid_header() {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let a = h.bootstrap(Era::Conway, PV).await;
    // The first slot after A where the pool is NOT the leader.
    let mut found = None;
    for slot in a.0 + 1..a.0 + 400 {
        let cbor = h.forge_at(Era::Conway, PV, slot, 2, a.1).await;
        let block = h.decode(&cbor).unwrap();
        if h.node.validate_peer_header_full(&block).await.is_err() {
            found = Some(cbor);
            break;
        }
    }
    let cbor = found.expect("a slot where the pool is not elected");
    let hash = store_fork_block(&mut h, &cbor, a).await;

    let replayed = h
        .node
        .replay_forge_fork_prefix(&[hash], point(a), BlockValidationMode::ValidateAll)
        .await;

    assert!(!replayed, "the replay stops at an invalid header");
    assert_eq!(h.ledger_tip_point().await, point(a), "nothing was applied");
    assert!(
        h.is_marked_invalid(&hash).await,
        "a permanent header failure marks the block invalid, as in the peer replay"
    );
    assert_eq!(h.chain_db_tip_point().await, point(a));
}
