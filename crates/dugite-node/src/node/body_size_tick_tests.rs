//! The body-size limit of a peer block is the limit of the ledger TICKED to the
//! block's slot (#1315).
//!
//! Haskell's `envelopeChecks` reads `plvMaxBodySize lv`, the `ppMaxBBSizeL` of
//! the ticked ledger view for the block's slot, so a `maxBlockBodySize` change a
//! Conway `ParameterChange` enacts at an epoch boundary is judged on the FIRST
//! block of the new epoch by the NEW limit. dugite judged it by the limit before
//! the tick, so a block valid under a raised limit was rejected (halt) and a
//! block over a shrunk limit was accepted.
//!
//! These tests drive the real node path: `apply_fetched_block` -> header
//! validation (the envelope check) -> ChainDB -> ledger apply with `ValidateAll`,
//! with the change enacted by the ledger's own EPOCH rule from a frozen pulser
//! result, not by writing the new parameters into the state.

use dugite_ledger::state::{FuturePParams, ProposalState};
use dugite_primitives::block::Point;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{EpochNo, SlotNo};
use dugite_primitives::transaction::{
    Anchor, GovAction, GovActionId, ProposalProcedure, ProtocolParamUpdate,
};
use dugite_primitives::value::Lovelace;

use super::era_tag_tests::{Harness, EPOCH_LENGTH};

const PV: u64 = 10;

/// A node with the pool in `set` AND `mark`, one block in epoch 0 and one in
/// epoch 1 (so the 0 -> 1 boundary has installed a real pulser). Returns the
/// harness and the tip `(slot, hash)`.
pub(super) async fn node_in_epoch_one() -> (Harness, (u64, Hash32)) {
    let mut h = Harness::new_with(PV, 40, dugite_storage::StorageConfig::default()).await;
    let boot = h.bootstrap(Era::Conway, PV).await;
    refill_mark(&h).await;
    let (slot, cbor) = h
        .honest_leader_block(
            Era::Conway,
            PV,
            EPOCH_LENGTH,
            2 * EPOCH_LENGTH - 1,
            2,
            boot.1,
        )
        .await;
    let b = h.deliver(&cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(slot), *b.hash())
    );
    assert_eq!(h.node.ledger_state.read().await.epoch, EpochNo(1));
    (h, (slot, *b.hash()))
}

/// Give the pool its stake in `mark` (what a slot of the NEXT epoch is elected
/// from) after a boundary rotated the snapshots.
pub(super) async fn refill_mark(h: &Harness) {
    let mut ls = h.node.ledger_state.write().await;
    let set = ls.epochs.snapshots.set.clone().expect("set snapshot");
    ls.epochs.snapshots.mark = Some(set);
}

/// Make the 1 -> 2 boundary enact a `ParameterChange` to `new_limit`: the
/// proposal sits in the frozen pulser's candidate set, its id is in `rsEnacted`,
/// and `futurePParams` is definite at the new value (what Haskell's
/// `predictFuturePParams` holds from the previous boundary on).
async fn schedule_body_size_change(h: &Harness, current_limit: u64, new_limit: u64) {
    schedule(h, current_limit, new_limit, |next| {
        FuturePParams::DefinitePParamsUpdate(next)
    })
    .await;
}

/// As [`schedule_body_size_change`], with `futurePParams` as `future` wraps the new parameters.
async fn schedule(
    h: &Harness,
    current_limit: u64,
    new_limit: u64,
    future: impl FnOnce(Box<ProtocolParameters>) -> FuturePParams,
) {
    let gid = GovActionId {
        transaction_id: Hash32::from_bytes([0xcc; 32]),
        action_index: 0,
    };
    let mut ls = h.node.ledger_state.write().await;
    ls.epochs.protocol_params.max_block_body_size = current_limit;
    let mut next = ls.epochs.protocol_params.clone();
    next.max_block_body_size = new_limit;
    let ppu = ProtocolParamUpdate {
        max_block_body_size: Some(new_limit),
        ..Default::default()
    };
    let gov = std::sync::Arc::make_mut(&mut ls.gov.governance);
    gov.future_pparams = future(Box::new(next.clone()));
    let pulser = gov
        .drep_pulsing_state
        .as_mut()
        .expect("the 0 -> 1 boundary froze a pulser");
    pulser.snapshot.proposals.insert(
        gid.clone(),
        ProposalState {
            procedure: ProposalProcedure {
                deposit: Lovelace(0),
                return_addr: vec![0xe0; 29],
                gov_action: GovAction::ParameterChange {
                    prev_action_id: None,
                    protocol_param_update: Box::new(ppu),
                    policy_hash: None,
                },
                anchor: Anchor {
                    url: "https://example.invalid/pc.json".to_string(),
                    data_hash: Hash32::from_bytes([0xdd; 32]),
                },
            },
            proposed_epoch: EpochNo(0),
            expires_epoch: EpochNo(10),
            yes_votes: 0,
            no_votes: 0,
            abstain_votes: 0,
            submission_index: 0,
        },
    );
    pulser.ratify_state.computed_at_epoch = EpochNo(1);
    pulser.ratify_state.enacted = vec![gid];
    pulser.ratify_state.has_pparams_changes = true;
    pulser.ratify_state.cur_pparams = next;
}

/// A leader block of the first epoch-2-or-later slot at or after `from`, built
/// BEFORE the limit is armed (so its own validation is not what is under test),
/// and its declared body size.
pub(super) async fn candidate_block(
    h: &mut Harness,
    prev: Hash32,
    from: u64,
) -> (u64, Vec<u8>, u64) {
    let (slot, cbor) = h
        .honest_leader_block(Era::Conway, PV, from, from + 100, 3, prev)
        .await;
    let size = h.decode(&cbor).unwrap().header.body_size;
    (slot, cbor, size)
}

/// RAISE. The current limit is one byte too small for the block; the boundary
/// enacts a `ParameterChange` that makes room. The first block of epoch 2 is
/// valid, applies, and the ledger ends on the new limit.
#[tokio::test(flavor = "multi_thread")]
async fn a_raised_body_size_limit_admits_the_first_block_of_the_epoch() {
    let (mut h, tip) = node_in_epoch_one().await;
    refill_mark(&h).await;
    let (slot, cbor, size) = candidate_block(&mut h, tip.1, 2 * EPOCH_LENGTH).await;
    schedule_body_size_change(&h, size - 1, size + 1000).await;

    let failures_before = h
        .node
        .metrics
        .header_validation_failures_total
        .load(std::sync::atomic::Ordering::Relaxed);
    let b = h.deliver(&cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(slot), *b.hash()),
        "the first block of the epoch is valid under the raised limit"
    );
    assert_eq!(
        h.node
            .metrics
            .header_validation_failures_total
            .load(std::sync::atomic::Ordering::Relaxed),
        failures_before,
        "no header failure"
    );
    assert_eq!(
        h.node
            .ledger_state
            .read()
            .await
            .epochs
            .protocol_params
            .max_block_body_size,
        size + 1000,
        "the boundary enacted the ParameterChange through the EPOCH rule"
    );
}

/// SHRINK. The current limit has room; the boundary enacts a change that takes
/// it away. The first block of epoch 2 is over the NEW limit and is refused; it
/// is neither applied nor stored.
#[tokio::test(flavor = "multi_thread")]
async fn a_shrunk_body_size_limit_refuses_the_first_block_of_the_epoch() {
    let (mut h, tip) = node_in_epoch_one().await;
    refill_mark(&h).await;
    let (_slot, cbor, size) = candidate_block(&mut h, tip.1, 2 * EPOCH_LENGTH).await;
    schedule_body_size_change(&h, size + 1000, size - 1).await;

    let failures_before = h
        .node
        .metrics
        .header_validation_failures_total
        .load(std::sync::atomic::Ordering::Relaxed);
    let b = h.deliver(&cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(tip.0), tip.1),
        "a block over the new limit does not apply"
    );
    assert_eq!(
        h.node
            .metrics
            .header_validation_failures_total
            .load(std::sync::atomic::Ordering::Relaxed),
        failures_before + 1,
        "the envelope check refused it"
    );
    assert_eq!(
        h.chain_db_tip_point().await,
        Point::Specific(SlotNo(tip.0), tip.1),
        "the ChainDB tip does not move either"
    );
    let _ = b;
}

/// RAISE across an EMPTY epoch: the block is two epochs past the ledger tip.
/// dugite's apply steps every skipped boundary, so the block is applied under
/// the limit the first boundary enacted and is judged by it (self-consistency;
/// Haskell's TICKF is the identity over a gap of two or more epochs and would
/// judge it by the current limit; devnet-only).
#[tokio::test(flavor = "multi_thread")]
async fn a_raised_limit_holds_for_a_block_after_an_empty_epoch() {
    let (mut h, tip) = node_in_epoch_one().await;
    refill_mark(&h).await;
    let (slot, cbor, size) = candidate_block(&mut h, tip.1, 3 * EPOCH_LENGTH).await;
    assert!(
        slot >= 3 * EPOCH_LENGTH,
        "two epochs past the tip's epoch 1"
    );
    schedule_body_size_change(&h, size - 1, size + 1000).await;

    let b = h.deliver(&cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(slot), *b.hash()),
        "judged by the first boundary's limit, not the pre-tick one"
    );
}

/// An epoch with one block only, its first, in a chain whose epochs (100 slots) are shorter than
/// `6k/f` (480): the change that its own boundary predicted is still `PotentialPParamsUpdate` at
/// the tip. The tick into the next epoch settles it before it adopts the parameters
/// (`solidifyNextEpochPParams`, `Shelley/Rules/Tick.hs` L176), and the forecast has to do the
/// same (`Conway/Rules/Tickf.hs`): the node forges the next epoch's first block, and accepts it,
/// under the new limit. No block fits the limit in force at the tip.
#[tokio::test(flavor = "multi_thread")]
async fn the_first_block_after_a_one_block_epoch_is_forged_under_the_pending_parameters() {
    const NEW_LIMIT: u64 = 70_000;
    let (mut h, tip) = node_in_epoch_one().await;
    h.enable_forging().await;
    let left_by_the_boundary = {
        let ls = h.node.ledger_state.read().await;
        ls.gov.governance.future_pparams.clone()
    };
    assert_eq!(
        left_by_the_boundary,
        FuturePParams::PotentialPParamsUpdate(None),
        "control: the epoch's first block leaves the prediction unsettled"
    );
    schedule(&h, 1, NEW_LIMIT, |next| {
        FuturePParams::PotentialPParamsUpdate(Some(next))
    })
    .await;

    let first = 2 * EPOCH_LENGTH;
    let params = {
        let ls = h.node.ledger_state.read().await;
        assert_eq!(ls.block_capacity_after_tick(first).0, NEW_LIMIT);
        ls.protocol_params_after_tick(first)
    };

    let (slot, hash) = h
        .forge_first_block_in(first, first + 100)
        .await
        .expect("the first block of epoch 2 is forged and accepted");
    assert!(slot >= first && slot > tip.0);
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(slot), hash)
    );
    let ls = h.node.ledger_state.read().await;
    assert_eq!(ls.epoch, EpochNo(2));
    assert_eq!(ls.epochs.protocol_params.max_block_body_size, NEW_LIMIT);
    assert_eq!(
        ls.epochs.protocol_params, params,
        "the forecast is what the block's own tick adopted"
    );
}
