//! Byron's PBFT chain-dependent state: the signer window and slot
//! monotonicity, on the REAL preprod Byron era, through `apply_block`.
//!
//! ouroboros-consensus `Ouroboros.Consensus.Protocol.PBFT`
//! `updateChainDepState` (L353-L390), `pbftWindowParams` (L427-L437),
//! `pbftWindowSize` (L443), `pbftWindowExceedsThreshold` (L449-L460) and
//! `Protocol.PBFT.State` `append` (L212-L235), `lastSignedSlot` (L189-L193).
//! The window is extended by EVERY regular block, validated or replayed
//! (`reupdateChainDepState`, L392-L413); EBBs never enter it.

use dugite_ledger::eras::byron::{byron_key_hash, pbft_signature_threshold, ByronPbftState};
use dugite_ledger::ledger_seq::LedgerSeq;
use dugite_ledger::state::LedgerError;
use dugite_ledger::{BlockValidationMode, LedgerState};
use dugite_primitives::block::Block;
use dugite_primitives::hash::Hash28;

use super::byron_body_proof_tests::{decode, genesis_ledger, preprod_byron_era, PREPROD_MAGIC};

fn blocks() -> Vec<Block> {
    preprod_byron_era().iter().map(|b| decode(b)).collect()
}

fn ledger() -> LedgerState {
    genesis_ledger("preprod", PREPROD_MAGIC)
}

fn applied(blocks: &[Block], n: usize, mode: BlockValidationMode) -> LedgerState {
    let mut l = ledger();
    for (i, b) in blocks[..n].iter().enumerate() {
        l.apply_block(b, mode)
            .unwrap_or_else(|e| panic!("block {i} rejected: {e}"));
    }
    l
}

/// The genesis key whose delegate signed `block`, as the ledger resolves it.
fn signer_of(l: &LedgerState, block: &Block) -> Hash28 {
    let aux = block.byron.as_ref().expect("main block");
    *l.byron
        .delegation
        .delegation_map_rev
        .get(&byron_key_hash(&aux.delegate_pubkey))
        .expect("delegate registered")
}

/// `floor(0.22 * k)`, a `Double` product like upstream.
#[test]
fn threshold_is_floor_of_022_times_k() {
    assert_eq!(pbft_signature_threshold(2160), 475);
    assert_eq!(pbft_signature_threshold(432), 95);
    assert_eq!(pbft_signature_threshold(4), 0);
}

/// GREEN: the whole real preprod Byron era keeps the window in step. The EBB
/// does not enter it; the 45 main blocks do; replay (`ApplyOnly`) builds the
/// identical window.
#[test]
fn window_tracks_every_regular_block_and_never_an_ebb() {
    let blocks = blocks();
    let after_ebb = applied(&blocks, 1, BlockValidationMode::ValidateAll);
    assert!(
        after_ebb.byron.pbft.signers.is_empty(),
        "an EBB is not a signer"
    );

    let validated = applied(&blocks, blocks.len(), BlockValidationMode::ValidateAll);
    let replayed = applied(&blocks, blocks.len(), BlockValidationMode::ApplyOnly);
    assert_eq!(validated.byron.pbft, replayed.byron.pbft);
    let pbft = &validated.byron.pbft;
    assert_eq!(pbft.signers.len(), 45);
    assert_eq!(pbft.counts.values().sum::<u64>(), 45);
    assert_eq!(pbft.last_signed_slot(), Some(84_242));
    // slots strictly ascend, as the upstream window's precondition says
    let slots: Vec<u64> = pbft.signers.iter().map(|(s, _)| *s).collect();
    assert!(slots.windows(2).all(|w| w[0] <= w[1]));
}

/// RED: a block older than the last signed slot is `PBftInvalidSlot`; the
/// SAME slot is accepted (`>=`: "EBBs have the same slot as the first block of
/// their epoch"). Real blocks always connect by hash, so the window is given a
/// later last-signed slot directly and the next honest block is applied.
#[test]
fn slot_monotonicity_is_enforced_with_non_strict_inequality() {
    let blocks = blocks();
    let base = applied(&blocks, 6, BlockValidationMode::ValidateAll);
    let next = &blocks[6];
    let slot = next.slot().0;
    let other = Hash28::from_bytes([0xEE; 28]);
    let with_last = |last: u64| {
        let mut l = base.clone();
        l.byron.pbft.append(2160, last, other);
        l
    };

    let mut l = with_last(slot + 1);
    let before = l.byron.pbft.clone();
    match l.apply_block(next, BlockValidationMode::ValidateAll) {
        Err(LedgerError::ByronPbftInvalidSlot {
            slot: s,
            last_signed_slot,
        }) => assert_eq!((s, last_signed_slot), (slot, slot + 1)),
        other => panic!("expected PBftInvalidSlot, got {other:?}"),
    }
    assert_eq!(
        l.byron.pbft, before,
        "a rejected block leaves the window alone"
    );

    // replay does not run the check
    with_last(slot + 1)
        .apply_block(next, BlockValidationMode::ApplyOnly)
        .expect("reupdateChainDepState runs no checks");

    // the same slot is allowed
    let mut l = with_last(slot);
    l.apply_block(next, BlockValidationMode::ValidateAll)
        .expect("slot >= last signed slot");
    assert_eq!(l.byron.pbft.last_signed_slot(), Some(slot));
}

/// A window of `k` signers in which `gk` appears `n` times, newest slots last,
/// with `front` as the oldest signer (the one the next append drops).
fn window(k: u64, gk: Hash28, n: u64, front: Hash28, base_slot: u64) -> ByronPbftState {
    let other = Hash28::from_bytes([0xEE; 28]);
    let mut w = ByronPbftState::default();
    w.append(k, base_slot, front);
    for i in 1..k {
        let who = if i <= n - u64::from(front == gk) {
            gk
        } else {
            other
        };
        w.append(k, base_slot + i, who);
    }
    assert_eq!(w.signers.len() as u64, k);
    assert_eq!(w.count_signed_by(&gk), n);
    w
}

/// RED/GREEN at the real apply path: with `k = 2160` the threshold is 475. A
/// genesis key that already holds 475 of the window and is not about to drop
/// out of it is refused; one at 474 passes; one at 475 whose OWN signature is
/// the oldest one (so the append drops it) passes too.
#[test]
fn signature_threshold_is_enforced_at_the_boundary() {
    let blocks = blocks();
    let k = 2160u64;
    let base = applied(&blocks, 3, BlockValidationMode::ValidateAll);
    assert_eq!(base.security_param, k);
    let gk = signer_of(&base, &blocks[3]);
    let other = Hash28::from_bytes([0xEE; 28]);
    let slot0 = 100; // older than every real block

    let try_with = |w: ByronPbftState, mode| {
        let mut l = base.clone();
        l.byron.pbft = w;
        l.apply_block(&blocks[3], mode)
    };

    // 475 already, oldest is someone else: 476 > 475
    match try_with(
        window(k, gk, 475, other, slot0),
        BlockValidationMode::ValidateAll,
    ) {
        Err(LedgerError::ByronPbftExceededSignThreshold {
            signed, threshold, ..
        }) => assert_eq!((signed, threshold), (476, 475)),
        other => panic!("expected PBftExceededSignThreshold, got {other:?}"),
    }
    // 474 already: 475 is not over the threshold
    try_with(
        window(k, gk, 474, other, slot0),
        BlockValidationMode::ValidateAll,
    )
    .expect("475 <= 475 passes");
    // 475 already but the oldest signature is gk's own: append drops it
    try_with(
        window(k, gk, 475, gk, slot0),
        BlockValidationMode::ValidateAll,
    )
    .expect("the dropped signature is not counted");
    // replay never enforces it, but extends the window all the same
    let mut l = base.clone();
    l.byron.pbft = window(k, gk, 475, other, slot0);
    l.apply_block(&blocks[3], BlockValidationMode::ApplyOnly)
        .expect("reupdateChainDepState runs no checks");
    assert_eq!(
        l.byron.pbft.count_signed_by(&gk),
        476,
        "appended, and the dropped one was not gk"
    );
}

/// The window is part of what a rollback restores: states reconstructed from
/// a `LedgerSeq` carry the window as it stood after each block.
#[test]
fn rollback_restores_the_window() {
    let blocks = blocks();
    let mut live = ledger();
    let mut seq = LedgerSeq::new(live.clone(), 2160, 100);
    let mut expected = Vec::new();
    for (i, b) in blocks.iter().enumerate().take(12) {
        let delta = live
            .apply_block_with_delta(b, BlockValidationMode::ValidateAll)
            .unwrap_or_else(|e| panic!("block {i}: {e}"));
        seq.push(delta);
        expected.push(live.byron.pbft.clone());
    }
    assert_eq!(expected.last().unwrap().signers.len(), 11);
    for (i, want) in expected.iter().enumerate() {
        assert_eq!(&seq.state_at_index(i).byron.pbft, want, "after block {i}");
    }
}

/// Upstream's `updateBody` wraps `UPI.registerUpdate` and `DI.updateDelegation`
/// in `wrapError`, unconditionally: a rule violation fails the block. Preprod
/// block 2 carries a proposal and 7 votes; with its proposer no longer a
/// registered delegate the registration rule fails. `ValidateAll` rejects the
/// block; replay (blocks a Haskell node already validated) skips the item.
#[test]
fn update_rule_violation_is_block_fatal_when_validating_only() {
    let blocks = blocks();
    let base = applied(&blocks, 2, BlockValidationMode::ValidateAll);
    let aux = blocks[2].byron.as_ref().unwrap();
    let proposer = byron_key_hash(&aux.upd_proposal.as_ref().unwrap().proposer_vk);
    let signer = byron_key_hash(&aux.delegate_pubkey);
    assert_ne!(
        proposer, signer,
        "the block signature check must still pass"
    );
    let mut l = base.clone();
    assert!(l
        .byron
        .delegation
        .delegation_map_rev
        .remove(&proposer)
        .is_some());

    match l
        .clone()
        .apply_block(&blocks[2], BlockValidationMode::ValidateAll)
    {
        Err(LedgerError::ByronRuleViolation { slot, rule }) => {
            assert_eq!(slot, blocks[2].slot().0);
            assert!(rule.starts_with("update proposal"), "{rule}");
        }
        other => panic!("expected ByronRuleViolation, got {other:?}"),
    }
    l.apply_block(&blocks[2], BlockValidationMode::ApplyOnly)
        .expect("replay logs and skips");
}

/// The window size is the BYRON genesis `k`, whatever the Shelley side says.
#[test]
fn window_size_is_the_byron_genesis_k() {
    let mut l = ledger();
    assert_eq!(
        l.byron.pbft.k, 2160,
        "preprod byron-genesis protocolConsts.k"
    );
    l.security_param = 7; // a different Shelley-side value must not matter
    let blocks = blocks();
    for b in &blocks[..8] {
        l.apply_block(b, BlockValidationMode::ValidateAll).unwrap();
    }
    assert_eq!(
        l.byron.pbft.signers.len(),
        7,
        "not trimmed to the Shelley k"
    );
}
