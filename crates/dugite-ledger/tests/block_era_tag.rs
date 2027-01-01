//! `LedgerState::apply_block` must not follow a block's own era tag (#1233).
//!
//! Haskell fixes a block's era from the LEDGER (`extendToSlot`) and rejects a
//! disagreeing block (`HardForkLedgerErrorWrongEra`). dugite used to set
//! `self.era = block.era`, so a Babbage-tagged block on a Conway ledger moved
//! the ledger back to Babbage, and a Conway-tagged block on a Babbage ledger
//! ran the Conway era transition early.
//!
//! The rule under test (`LedgerState::check_block_era`):
//! * a downgrade is always an error;
//! * an upgrade is an error unless the block is the first of a new epoch;
//! * a ledger whose tip is still `Origin` is exempt (genesis fixes the era).

use dugite_ledger::state::{BlockValidationMode, LedgerError, LedgerState};
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};

/// One default (Byron-length) epoch: `LedgerState::new` leaves
/// `byron_epoch_length = 21_600` and `shelley_transition_epoch = 208`, so every
/// slot below `208 * 21_600` falls in a 21_600-slot epoch.
const EPOCH: u64 = 21_600;

/// An empty block of `era` at `slot` extending `prev_hash`. The hash is a
/// function of `(block_no, era)` so two blocks never collide.
fn block(era: Era, slot: u64, block_no: u64, prev_hash: Hash32) -> Block {
    let mut hash = [0u8; 32];
    hash[..8].copy_from_slice(&block_no.to_be_bytes());
    hash[8] = era.to_era_index() as u8;
    Block {
        header: BlockHeader {
            header_hash: Hash32::from_bytes(hash),
            prev_hash,
            issuer_vkey: vec![],
            vrf_vkey: vec![],
            vrf_result: VrfOutput {
                output: vec![],
                proof: vec![],
            },
            nonce_vrf_output: vec![],
            nonce_vrf_proof: vec![],
            header_protocol: dugite_primitives::block::HeaderProtocol::Praos,
            leios: None,
            block_number: BlockNo(block_no),
            slot: SlotNo(slot),
            epoch_nonce: Hash32::ZERO,
            body_size: 0,
            body_hash: Hash32::ZERO,
            operational_cert: OperationalCert {
                hot_vkey: vec![],
                sequence_number: 0,
                kes_period: 0,
                sigma: vec![],
            },
            protocol_version: ProtocolVersion {
                major: 10,
                minor: 0,
            },
            kes_signature: vec![],
        },
        transactions: vec![],
        era,
        raw_cbor: None,
        byron: None,
        dijkstra: None,
    }
}

/// A ledger in `era` with a real (non-Origin) tip in epoch 0, built the way a
/// node builds one: the genesis ledger applies its first block, which fixes
/// the era.
fn ledger_in(era: Era) -> LedgerState {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 10;
    let mut ls = LedgerState::new(params);
    ls.dijkstra_genesis =
        Some(dugite_primitives::genesis::DijkstraGenesis::shipped_for_tests().into());
    let first = block(era, 100, 1, Hash32::ZERO);
    ls.apply_block(&first, BlockValidationMode::ApplyOnly)
        .expect("the first block of a genesis ledger fixes its era");
    assert_eq!(ls.era, era);
    assert_ne!(ls.tip.point, dugite_primitives::block::Point::Origin);
    ls
}

fn tip_hash(ls: &LedgerState) -> Hash32 {
    *ls.tip.point.hash().expect("non-Origin tip")
}

fn assert_wrong_era(r: Result<(), LedgerError>, block_era: Era, ledger_era: Era, why: &str) {
    match r {
        Err(LedgerError::WrongBlockEra {
            block_era: b,
            ledger_era: l,
            reason,
        }) => {
            assert_eq!((b, l), (block_era, ledger_era));
            assert!(
                reason.contains(why),
                "reason {reason:?} must mention {why:?}"
            );
        }
        other => panic!("expected WrongBlockEra({why}), got {other:?}"),
    }
}

/// A Babbage tag on a Conway ledger: rejected in EVERY validation mode, and the
/// ledger is untouched (era, tip, pending transition).
#[test]
fn downgrade_is_rejected_in_every_mode_and_leaves_the_ledger_untouched() {
    for mode in [
        BlockValidationMode::ApplyOnly,
        BlockValidationMode::ValidateAll,
    ] {
        let mut ls = ledger_in(Era::Conway);
        let tip_before = ls.tip.clone();
        let bad = block(Era::Babbage, 200, 2, tip_hash(&ls));

        assert_wrong_era(
            ls.apply_block(&bad, mode),
            Era::Babbage,
            Era::Conway,
            "downgrade",
        );
        assert_eq!(ls.era, Era::Conway, "the ledger era must not move");
        assert_eq!(ls.tip, tip_before, "the tip must not move");
        assert!(ls.pending_era_transition.is_none());

        // The honest block that follows still applies.
        let honest = block(Era::Conway, 200, 2, tip_hash(&ls));
        ls.apply_block(&honest, BlockValidationMode::ApplyOnly)
            .expect("an honest block applies after a rejected one");
        assert_eq!(ls.era, Era::Conway);
        assert_eq!(ls.tip.block_number, BlockNo(2));
    }
}

/// A Byron tag on a post-Byron ledger is a downgrade like any other.
#[test]
fn byron_tag_on_a_conway_ledger_is_rejected() {
    let mut ls = ledger_in(Era::Conway);
    let bad = block(Era::Byron, 200, 2, tip_hash(&ls));
    assert_wrong_era(
        ls.apply_block(&bad, BlockValidationMode::ApplyOnly),
        Era::Byron,
        Era::Conway,
        "downgrade",
    );
    assert_eq!(ls.era, Era::Conway);
}

/// A higher tag in the middle of an epoch would run the era transition early.
#[test]
fn upgrade_inside_an_epoch_is_rejected() {
    for (ledger, tag) in [
        (Era::Babbage, Era::Conway),
        (Era::Conway, Era::Dijkstra),
        (Era::Byron, Era::Shelley),
    ] {
        let mut ls = ledger_in(ledger);
        let tip_before = ls.tip.clone();
        // Slot 200 is still epoch 0, the epoch of the ledger tip.
        let bad = block(tag, 200, 2, tip_hash(&ls));
        assert_wrong_era(
            ls.apply_block(&bad, BlockValidationMode::ApplyOnly),
            tag,
            ledger,
            "first block of a new epoch",
        );
        assert_eq!(ls.era, ledger);
        assert_eq!(ls.tip, tip_before);
        assert!(ls.pending_era_transition.is_none());
    }
}

/// A legitimate hard fork: the first block of the next epoch carries the new
/// era, and the ledger follows it (and records the transition).
#[test]
fn upgrade_on_the_first_block_of_a_new_epoch_is_accepted() {
    let mut ls = ledger_in(Era::Babbage);
    let fork = block(Era::Conway, EPOCH + 100, 2, tip_hash(&ls));
    ls.apply_block(&fork, BlockValidationMode::ApplyOnly)
        .expect("the first Conway block of a new epoch is a legitimate era boundary");
    assert_eq!(ls.era, Era::Conway);
    assert_eq!(ls.epoch.0, 1);
    assert_eq!(
        ls.pending_era_transition,
        Some((
            Era::Babbage,
            Era::Conway,
            // The era starts in the epoch of its first block (1), not in the
            // epoch the ledger was in before the boundary (0).
            dugite_primitives::time::EpochNo(1)
        ))
    );
}

/// Every consecutive pair of eras can fork at an epoch boundary, and an epoch
/// with no blocks in between does not matter (the next block is still in a
/// later epoch than the ledger tip).
#[test]
fn upgrade_across_an_empty_epoch_is_accepted() {
    let mut ls = ledger_in(Era::Alonzo);
    let fork = block(Era::Conway, 3 * EPOCH + 100, 2, tip_hash(&ls));
    ls.apply_block(&fork, BlockValidationMode::ApplyOnly)
        .expect("an upgrade after empty epochs is still on an epoch boundary");
    assert_eq!(ls.era, Era::Conway);
}

/// Blocks of the ledger's own era apply anywhere.
#[test]
fn same_era_blocks_apply_inside_and_across_epochs() {
    let mut ls = ledger_in(Era::Conway);
    let b2 = block(Era::Conway, 200, 2, tip_hash(&ls));
    ls.apply_block(&b2, BlockValidationMode::ApplyOnly).unwrap();
    let b3 = block(Era::Conway, EPOCH + 5, 3, tip_hash(&ls));
    ls.apply_block(&b3, BlockValidationMode::ApplyOnly).unwrap();
    assert_eq!(ls.era, Era::Conway);
}

/// GENESIS EXEMPTION. A genesis ledger has tip `Origin` and only a placeholder
/// era (`LedgerState::new` stamps Conway). Its first block fixes the era:
/// mainnet starts at Byron (a "downgrade" from the placeholder), and the local
/// devnet's first block is Conway inside epoch 0 (an "upgrade" outside an epoch
/// boundary relative to a Byron-era genesis ledger).
#[test]
fn a_genesis_ledger_takes_the_era_of_its_first_block() {
    for first_era in [
        Era::Byron,
        Era::Shelley,
        Era::Babbage,
        Era::Conway,
        Era::Dijkstra,
    ] {
        let mut ls = LedgerState::new(ProtocolParameters::mainnet_defaults());
        ls.dijkstra_genesis =
            Some(dugite_primitives::genesis::DijkstraGenesis::shipped_for_tests().into());
        assert_eq!(ls.tip.point, dugite_primitives::block::Point::Origin);
        let first = block(first_era, 100, 1, Hash32::ZERO);
        assert!(ls.check_block_era(&first).is_ok(), "{first_era:?}");
        ls.apply_block(&first, BlockValidationMode::ApplyOnly)
            .unwrap_or_else(|e| panic!("first block {first_era:?} must apply: {e}"));
        assert_eq!(ls.era, first_era);
        assert_eq!(ls.epoch.0, 0, "the devnet case: still epoch 0");
    }
}

/// The exemption ends with the first block. A devnet whose genesis era is
/// Byron-by-placeholder and whose first block is Conway is then a Conway ledger
/// like any other: the same slot cannot be re-tagged afterwards.
#[test]
fn the_exemption_ends_after_the_first_block() {
    let ls = ledger_in(Era::Conway);
    for tag in [Era::Byron, Era::Shelley, Era::Babbage] {
        let bad = block(tag, 150, 2, tip_hash(&ls));
        assert!(
            ls.check_block_era(&bad).is_err(),
            "{tag:?} on a Conway ledger past its first block"
        );
    }
}

// ── The boundary rule: the era the epoch tick adopts ─────────────────────────

use dugite_ledger::state::FuturePParams;
use dugite_primitives::time::EpochNo;
use dugite_primitives::transaction::ProtocolParamUpdate;

/// Schedule protocol version `major` for the next boundary the way the ledger
/// learns of it: pre-Conway a quorum of genesis delegates voted (PPUP), Conway
/// onwards the governance `futurePParams`. Enough blocks follow the voting deadline.
fn schedule_pv(ls: &mut LedgerState, major: u64) {
    ls.blocks_after_voting = Some(ls.security_param as u32);
    if ls.era >= Era::Conway {
        let mut pp = ls.epochs.protocol_params.clone();
        pp.protocol_version_major = major;
        std::sync::Arc::make_mut(&mut ls.gov.governance).future_pparams =
            FuturePParams::DefinitePParamsUpdate(Box::new(pp));
    } else {
        ls.set_update_quorum(2);
        let ppu = ProtocolParamUpdate {
            protocol_version_major: Some(major),
            protocol_version_minor: Some(0),
            ..Default::default()
        };
        let epoch = ls.epoch;
        ls.epochs.pending_pp_updates.insert(
            epoch,
            vec![
                (Hash32::from_bytes([1; 32]), ppu.clone()),
                (Hash32::from_bytes([2; 32]), ppu),
            ],
        );
    }
}

fn ledger_at(era: Era, pv: u64) -> LedgerState {
    let mut ls = ledger_in(era);
    ls.epochs.protocol_params.protocol_version_major = pv;
    ls
}

/// Every hard fork mainnet took, from the real protocol-version values: the
/// ledger in the old era at the old PV, a quorum vote (or, in Conway, the
/// governance future pparams) for the new PV, and the first block of the next
/// epoch tagged with the new era must pass the STRICT check; the old tag and
/// every other tag must not.
#[test]
fn every_mainnet_hard_fork_passes_under_the_boundary_rule() {
    // (old era, old PV, new PV, new era)
    let forks = [
        (Era::Shelley, 2, 3, Era::Allegra),
        (Era::Allegra, 3, 4, Era::Mary),
        (Era::Mary, 4, 5, Era::Alonzo),
        (Era::Alonzo, 6, 7, Era::Babbage),
        (Era::Babbage, 8, 9, Era::Conway),
        (Era::Conway, 11, 12, Era::Dijkstra),
    ];
    for (old, old_pv, new_pv, new) in forks {
        let mut ls = ledger_at(old, old_pv);
        schedule_pv(&mut ls, new_pv);
        let k = ls.security_param as u32;

        // One block too few after the voting deadline: the old era goes on.
        ls.blocks_after_voting = Some(k - 1);
        assert_eq!(ls.known_hard_fork(), None);
        for (tag, ok) in [(old, true), (new, false)] {
            let b = block(tag, EPOCH + 100, 2, tip_hash(&ls));
            assert_eq!(ls.check_block_era(&b).is_ok(), ok, "{tag:?}, k - 1 blocks");
        }
        // A count that is not known never refuses the new era.
        ls.blocks_after_voting = None;
        let b = block(new, EPOCH + 100, 2, tip_hash(&ls));
        assert!(ls.check_block_era(&b).is_ok(), "{new:?}, unknown count");

        ls.blocks_after_voting = Some(k);
        assert_eq!(ls.known_hard_fork(), Some(1));
        assert_eq!(
            ls.era_due_at_next_boundary(),
            new,
            "{old:?} PV{old_pv} -> PV{new_pv}"
        );
        let first = block(new, EPOCH + 100, 2, tip_hash(&ls));
        assert!(ls.check_block_era(&first).is_ok(), "{new:?} must pass");
        for wrong in [Era::Byron, old, Era::Dijkstra, Era::Shelley] {
            if wrong == new {
                continue;
            }
            let bad = block(wrong, EPOCH + 100, 2, tip_hash(&ls));
            assert!(
                ls.check_block_era(&bad).is_err(),
                "{wrong:?} on the first block after {old:?}->{new:?} must fail"
            );
        }
    }
}

/// The intra-era protocol-version bumps mainnet took (no new era) must NOT make
/// an upgrade due: Alonzo 5->6, Babbage 7->8, Conway 9->10 and 10->11.
#[test]
fn intra_era_pv_bumps_do_not_make_an_upgrade_due() {
    for (era, old_pv, new_pv) in [
        (Era::Alonzo, 5, 6),
        (Era::Babbage, 7, 8),
        (Era::Conway, 9, 10),
        (Era::Conway, 10, 11),
    ] {
        let mut ls = ledger_at(era, old_pv);
        schedule_pv(&mut ls, new_pv);
        assert_eq!(
            ls.era_due_at_next_boundary(),
            era,
            "{era:?} PV{old_pv}->{new_pv}"
        );
        assert!(ls
            .check_block_era(&block(era, EPOCH + 100, 2, tip_hash(&ls)))
            .is_ok());
        let up = match era {
            Era::Conway => Era::Dijkstra,
            Era::Babbage => Era::Conway,
            _ => Era::Babbage,
        };
        assert!(
            ls.check_block_era(&block(up, EPOCH + 100, 2, tip_hash(&ls)))
                .is_err(),
            "{up:?} on the first block of an epoch with no fork due"
        );
    }
}

/// Byron to Shelley is due at the network's `shelley_transition_epoch`
/// (mainnet 208), not before and not for any other era.
#[test]
fn byron_to_shelley_is_due_at_the_transition_epoch() {
    // A Byron ledger carries the Shelley genesis protocol version (2): the node
    // applies the Shelley genesis to the parameters at start.
    let mut ls = ledger_at(Era::Byron, 2);
    ls.shelley_transition_epoch = 1;
    let slot = EPOCH + 100;
    assert_eq!(ls.era_due_at_next_boundary(), Era::Shelley);
    assert!(ls
        .check_block_era(&block(Era::Shelley, slot, 2, tip_hash(&ls)))
        .is_ok());
    assert!(
        ls.check_block_era(&block(Era::Byron, slot, 2, tip_hash(&ls)))
            .is_err(),
        "a Byron block once Shelley is due"
    );
    assert!(
        ls.check_block_era(&block(Era::Babbage, slot, 2, tip_hash(&ls)))
            .is_err(),
        "the fork goes to Shelley, not past it"
    );

    // Transition epoch 208: the first block of epoch 1 is not a fork.
    let mut ls = ledger_at(Era::Byron, 2);
    ls.shelley_transition_epoch = 208;
    assert_eq!(ls.era_due_at_next_boundary(), Era::Byron);
    assert!(ls
        .check_block_era(&block(Era::Shelley, slot, 2, tip_hash(&ls)))
        .is_err());
    assert!(ls
        .check_block_era(&block(Era::Byron, slot, 2, tip_hash(&ls)))
        .is_ok());
}

/// `TestXHardForkAtEpoch` (cardano-node `TriggerHardForkAtEpoch`): due at the
/// configured epoch whatever the protocol version says; several forks at one
/// boundary resolve to the last.
#[test]
fn trigger_hard_forks_are_due_at_their_epoch() {
    let mut ls = ledger_at(Era::Alonzo, 5);
    ls.set_hard_fork_triggers([(Era::Babbage, 1), (Era::Conway, 1)].into_iter().collect());
    assert_eq!(ls.era_due_at_next_boundary(), Era::Conway);
    assert!(ls
        .check_block_era(&block(Era::Conway, EPOCH + 100, 2, tip_hash(&ls)))
        .is_ok());

    let mut ls = ledger_at(Era::Alonzo, 5);
    ls.set_hard_fork_triggers([(Era::Babbage, 2)].into_iter().collect());
    assert_eq!(ls.era_due_at_next_boundary(), Era::Alonzo, "epoch 2, not 1");
}

/// The wedge that motivated the rule: any upgrade on the first block of an
/// epoch used to pass. With no fork due it must not, and a due fork must be
/// taken.
#[test]
fn an_upgrade_with_no_fork_due_is_rejected_and_a_due_fork_must_be_taken() {
    let ls = ledger_at(Era::Conway, 10);
    let retagged = block(Era::Dijkstra, EPOCH + 100, 2, tip_hash(&ls));
    assert_wrong_era(
        ls.check_block_era(&retagged),
        Era::Dijkstra,
        Era::Conway,
        "epoch tick adopts",
    );

    let mut ls = ledger_at(Era::Babbage, 8);
    schedule_pv(&mut ls, 9);
    let stale = block(Era::Babbage, EPOCH + 100, 2, tip_hash(&ls));
    assert_wrong_era(
        ls.check_block_era(&stale),
        Era::Babbage,
        Era::Babbage,
        "epoch tick adopts",
    );
}

/// `ApplyOnly` replays our own validated blocks: a forecast error must never
/// halt a replay, so it accepts any upgrade on the first block of a new epoch
/// (downgrades are still rejected).
#[test]
fn apply_only_replay_does_not_enforce_the_due_era() {
    let mut ls = ledger_at(Era::Babbage, 8); // no fork scheduled
    let fork = block(Era::Conway, EPOCH + 100, 2, tip_hash(&ls));
    assert!(ls.check_block_era(&fork).is_err());
    let before = dugite_ledger::era_rule_disagreements();
    ls.apply_block(&fork, BlockValidationMode::ApplyOnly)
        .expect("trusted replay accepts the upgrade on an epoch boundary");
    assert_eq!(ls.era, Era::Conway);
    assert!(
        dugite_ledger::era_rule_disagreements() > before,
        "but it is counted: the rule refuses this block"
    );

    let mut ls = ledger_at(Era::Conway, 10);
    let down = block(Era::Babbage, EPOCH + 100, 2, tip_hash(&ls));
    assert!(ls
        .apply_block(&down, BlockValidationMode::ApplyOnly)
        .is_err());
}

/// Guards the assumption `era_due_at_next_boundary` keys on: the ledger's epoch
/// is the epoch of its tip block.
#[test]
fn the_ledger_epoch_is_the_epoch_of_its_tip() {
    let ls = ledger_in(Era::Conway);
    assert_eq!(ls.epoch, EpochNo(0));
}

// ── More than one epoch ahead ────────────────────────────────────────────────

const ALL: [Era; 8] = [
    Era::Byron,
    Era::Shelley,
    Era::Allegra,
    Era::Mary,
    Era::Alonzo,
    Era::Babbage,
    Era::Conway,
    Era::Dijkstra,
];

/// `due` is the only era a block at `slot` may have on `ls`.
fn assert_only_era(ls: &LedgerState, slot: u64, due: Era, why: &str) {
    for tag in ALL {
        let verdict = ls.check_block_era(&block(tag, slot, 2, tip_hash(ls)));
        assert_eq!(
            verdict.is_ok(),
            tag == due,
            "{why}: {tag:?} at {slot}, due {due:?}: {verdict:?}"
        );
    }
}

/// The hard-fork combinator reads the era from the state at the tip, however many
/// empty epochs follow (`extendToSlot`). An update that is decided only in one of them
/// changes the version, not the era. (This rule once let a block be one era higher per
/// skipped epoch, on the belief that the tick could not tell.)
#[test]
fn the_era_of_a_block_several_epochs_ahead_is_that_of_the_tip_state() {
    for epochs in [1, 2, 3, 10] {
        let slot = epochs * EPOCH + 100;
        assert_only_era(&ledger_at(Era::Conway, 10), slot, Era::Conway, "no fork");
        assert_only_era(&ledger_at(Era::Alonzo, 5), slot, Era::Alonzo, "no fork");

        let mut ls = ledger_at(Era::Babbage, 8);
        schedule_pv(&mut ls, 9);
        assert_only_era(&ls, slot, Era::Conway, "a voted fork at the first boundary");

        // Not decided at the tip: `futurePParams` is only a candidate.
        let mut ls = ledger_at(Era::Conway, 11);
        schedule_pv(&mut ls, 12);
        let gov = std::sync::Arc::make_mut(&mut ls.gov.governance);
        let FuturePParams::DefinitePParamsUpdate(pp) = std::mem::take(&mut gov.future_pparams)
        else {
            panic!("control: definite")
        };
        gov.future_pparams = FuturePParams::PotentialPParamsUpdate(Some(pp));
        assert_only_era(&ls, slot, Era::Conway, "a candidate");
    }
}

/// Each step starts from a state that was just translated, with no block after its voting
/// deadline: only a trigger can take the next one.
#[test]
fn a_tick_takes_every_step_that_is_due() {
    // By version to Babbage at epoch 1, by triggers to Conway at 3 and Dijkstra at 4.
    let mut ls = ledger_at(Era::Alonzo, 6);
    schedule_pv(&mut ls, 7);
    ls.set_hard_fork_triggers([(Era::Conway, 3), (Era::Dijkstra, 4)].into());
    for (epoch, due) in [
        (1, Era::Babbage),
        (2, Era::Babbage),
        (3, Era::Conway),
        (4, Era::Dijkstra),
        (9, Era::Dijkstra),
    ] {
        assert_only_era(&ls, epoch * EPOCH + 100, due, "mixed steps");
    }

    // A trigger takes the first step, and the update to 9 is not one for Conway any more.
    let mut ls = ledger_at(Era::Alonzo, 6);
    schedule_pv(&mut ls, 9);
    ls.set_hard_fork_triggers([(Era::Babbage, 1)].into());
    assert_only_era(&ls, EPOCH + 100, Era::Babbage, "a trigger, then a version");

    // The version of the era after the next one is not the next one's.
    let mut ls = ledger_at(Era::Alonzo, 6);
    schedule_pv(&mut ls, 9);
    assert_only_era(&ls, EPOCH + 100, Era::Alonzo, "past the first major");

    // A trigger replaces the version of its era.
    let mut ls = ledger_at(Era::Babbage, 8);
    schedule_pv(&mut ls, 9);
    ls.set_hard_fork_triggers([(Era::Conway, 5)].into());
    assert_only_era(&ls, EPOCH + 100, Era::Babbage, "the trigger is later");
    assert_only_era(&ls, 5 * EPOCH + 100, Era::Conway, "at the trigger");
}

/// Too few blocks after the voting deadline: the boundary adopts the version of the next
/// era and stays in the old one. That alone never brings the fork. Another update that is
/// decided in time does, also one that does not name a version, since it carries the
/// present one (`shelleyTransition` compares the parameters of the next epoch).
#[test]
fn after_a_missed_fork_the_next_update_brings_it() {
    let mut ls = ledger_at(Era::Babbage, 8);
    schedule_pv(&mut ls, 9);
    ls.blocks_after_voting = Some(3);
    let b = block(Era::Babbage, EPOCH + 100, 2, tip_hash(&ls));
    ls.apply_block(&b, BlockValidationMode::ValidateAll)
        .expect("the old era goes on");
    assert_eq!(ls.era, Era::Babbage);
    assert_eq!(ls.epochs.protocol_params.protocol_version_major, 9);

    let k = ls.security_param as u32;
    ls.blocks_after_voting = Some(k);
    let next = 2 * EPOCH + 100;
    assert_only_era(&ls, next, Era::Babbage, "nothing voted");
    let update = ProtocolParamUpdate {
        n_opt: Some(501),
        ..Default::default()
    };
    let votes = [1, 2].map(|i| (Hash32::from_bytes([i; 32]), update.clone()));
    let epoch = ls.epoch;
    ls.epochs.pending_pp_updates.insert(epoch, votes.into());
    assert_only_era(&ls, next, Era::Conway, "an update without a version");
    ls.blocks_after_voting = Some(k - 1);
    assert_only_era(&ls, next, Era::Babbage, "too few blocks again");

    // The same in Conway, where the governance state has the parameters.
    let mut ls = ledger_at(Era::Conway, 12);
    ls.blocks_after_voting = Some(k);
    assert_only_era(&ls, EPOCH + 100, Era::Conway, "nothing enacted");
    schedule_pv(&mut ls, 12);
    assert_only_era(&ls, EPOCH + 100, Era::Dijkstra, "a later update");
}

/// A re-tag that jumps two or more eras across a ONE-epoch gap is rejected: with
/// one boundary the forecast is complete and exact.
#[test]
fn a_jump_of_two_eras_across_a_one_epoch_gap_is_rejected() {
    let next = EPOCH + 100;
    // No fork due.
    let ls = ledger_at(Era::Alonzo, 5);
    assert!(ls
        .check_block_era(&block(Era::Conway, next, 2, tip_hash(&ls)))
        .is_err());
    // A fork to Babbage is due (PV7): Conway is two eras and still wrong.
    let mut ls = ledger_at(Era::Alonzo, 6);
    schedule_pv(&mut ls, 7);
    assert!(ls
        .check_block_era(&block(Era::Babbage, next, 2, tip_hash(&ls)))
        .is_ok());
    assert!(ls
        .check_block_era(&block(Era::Conway, next, 2, tip_hash(&ls)))
        .is_err());
}

// ── Config survives a ledger replacement ─────────────────────────────────────

/// Rollback via snapshot, fork-rollback replay and recovery all replace the
/// whole ledger with a state loaded from disk. The triggers are node config, not
/// part of the snapshot, so `adopt_snapshot_state` carries them over; a plain
/// `*ls = loaded` loses them and a legitimate `TestXHardForkAtEpoch` fork would
/// then be rejected.
#[test]
fn hard_fork_triggers_survive_a_snapshot_rollback_and_the_trigger_epoch_still_passes() {
    let mut ls = ledger_at(Era::Alonzo, 5);
    ls.set_hard_fork_triggers([(Era::Babbage, 1)].into_iter().collect());
    let fork = block(Era::Babbage, EPOCH + 100, 2, tip_hash(&ls));
    assert!(
        ls.check_block_era(&fork).is_ok(),
        "control: the fork is due"
    );

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rollback.snapshot");
    ls.save_snapshot(&path).expect("save snapshot");

    // What every reload used to do: `*ls = loaded`.
    let loaded = LedgerState::load_snapshot(&path).expect("load snapshot");
    assert!(
        loaded.hard_fork_triggers.is_empty(),
        "triggers are config, not snapshot content"
    );
    assert!(
        loaded.check_block_era(&fork).is_err(),
        "without the triggers the legitimate fork would be rejected (the halt)"
    );

    // What the node does now.
    ls.adopt_snapshot_state(loaded);
    assert_eq!(ls.hard_fork_triggers.get(&Era::Babbage), Some(&1));
    assert!(
        ls.check_block_era(&fork).is_ok(),
        "after the rollback the trigger epoch still passes"
    );
    assert!(ls
        .check_block_era(&block(Era::Alonzo, EPOCH + 100, 2, tip_hash(&ls)))
        .is_err());
}

// ── The forger's era (#1240) ─────────────────────────────────────────────────

/// `era_at_slot_after_tick` is the era of the ledger ticked to the forging
/// slot. Whatever shape the ledger has (no fork due, a due fork of every kind
/// mainnet took, a `TestXHardForkAtEpoch` trigger), the era it names is the one
/// and only tag the strict acceptance rule takes for a block at that slot.
#[test]
fn the_forger_era_is_the_only_era_the_acceptance_rule_takes() {
    let forks = [
        (Era::Shelley, 2, Some(3)),
        (Era::Allegra, 3, Some(4)),
        (Era::Mary, 4, Some(5)),
        (Era::Alonzo, 6, Some(7)),
        (Era::Babbage, 8, Some(9)),
        (Era::Conway, 11, Some(12)),
        // No fork due.
        (Era::Babbage, 8, None),
        (Era::Conway, 10, None),
    ];
    for (old, old_pv, new_pv) in forks {
        let mut ls = ledger_at(old, old_pv);
        if let Some(pv) = new_pv {
            schedule_pv(&mut ls, pv);
        }
        let slot = EPOCH + 100;
        let forged = ls.era_at_slot_after_tick(slot);
        for tag in ALL {
            let verdict = ls.check_block_era(&block(tag, slot, 2, tip_hash(&ls)));
            assert_eq!(
                verdict.is_ok(),
                tag == forged,
                "ledger {old} pv{old_pv} fork {new_pv:?}: forger stamps {forged}, tag {tag} -> {verdict:?}"
            );
        }
        // Inside the ledger's own epoch there is no tick.
        assert_eq!(ls.era_at_slot_after_tick(150), old);
    }
}

/// A `TestConwayHardForkAtEpoch` trigger is the same shape, with no
/// protocol-version change at all.
#[test]
fn the_forger_era_follows_a_trigger_fork() {
    let mut ls = ledger_at(Era::Babbage, 8);
    ls.set_hard_fork_triggers([(Era::Conway, 1)].into_iter().collect());
    let slot = EPOCH + 100;
    assert_eq!(ls.era_at_slot_after_tick(slot), Era::Conway);
    assert!(ls
        .check_block_era(&block(Era::Conway, slot, 2, tip_hash(&ls)))
        .is_ok());
    assert!(ls
        .check_block_era(&block(Era::Babbage, slot, 2, tip_hash(&ls)))
        .is_err());
}

/// The forger fills the block to the capacity of the ledger TICKED to its slot:
/// a limit that changes at the boundary the block crosses is the NEW limit.
/// Conway reads `futurePParams`; earlier eras read the PPUP quorum.
#[test]
fn the_forger_capacity_is_that_of_the_ticked_ledger() {
    use dugite_primitives::transaction::{ExUnits, ProtocolParamUpdate};

    // Conway: futurePParams shrinks the body size and the execution budget.
    let mut ls = ledger_at(Era::Conway, 10);
    let cur = ls.epochs.protocol_params.clone();
    let mut next = cur.clone();
    next.max_block_body_size = cur.max_block_body_size / 2;
    next.max_block_ex_units = ExUnits {
        mem: cur.max_block_ex_units.mem / 2,
        steps: cur.max_block_ex_units.steps / 2,
    };
    std::sync::Arc::make_mut(&mut ls.gov.governance).future_pparams =
        FuturePParams::DefinitePParamsUpdate(Box::new(next.clone()));
    let first_next = EPOCH + 100;
    assert_eq!(
        ls.block_capacity_after_tick(first_next),
        (
            next.max_block_body_size,
            next.max_block_ex_units.mem,
            next.max_block_ex_units.steps
        ),
        "a slot past the boundary is selected against the NEW capacity"
    );
    assert_eq!(
        ls.block_capacity_after_tick(150),
        (
            cur.max_block_body_size,
            cur.max_block_ex_units.mem,
            cur.max_block_ex_units.steps
        ),
        "a slot inside the ledger's epoch keeps the current capacity"
    );
    // Two epochs on: dugite's own apply steps every skipped boundary, so the
    // first boundary's limits hold (self-consistency; Haskell's TICKF is the
    // identity for a gap of two or more epochs and would use the current ones).
    assert_eq!(
        ls.block_capacity_after_tick(2 * EPOCH + 100),
        (
            next.max_block_body_size,
            next.max_block_ex_units.mem,
            next.max_block_ex_units.steps
        ),
        "a slot several epochs ahead is judged by the first boundary's limits"
    );

    // Babbage: a PPUP quorum voted a smaller body size and execution budget.
    let mut ls = ledger_at(Era::Babbage, 8);
    ls.set_update_quorum(2);
    let cur = ls.epochs.protocol_params.clone();
    let ppu = ProtocolParamUpdate {
        max_block_body_size: Some(cur.max_block_body_size / 2),
        max_block_ex_units: Some(ExUnits {
            mem: cur.max_block_ex_units.mem / 2,
            steps: cur.max_block_ex_units.steps / 2,
        }),
        ..Default::default()
    };
    let epoch = ls.epoch;
    ls.epochs.pending_pp_updates.insert(
        epoch,
        vec![
            (Hash32::from_bytes([1; 32]), ppu.clone()),
            (Hash32::from_bytes([2; 32]), ppu),
        ],
    );
    assert_eq!(
        ls.block_capacity_after_tick(first_next),
        (
            cur.max_block_body_size / 2,
            cur.max_block_ex_units.mem / 2,
            cur.max_block_ex_units.steps / 2
        )
    );
}

// -- The era-history transition epoch -----------------------------------------

/// The epoch recorded for an era transition is the epoch the new era STARTS in
/// (the epoch of the first block of the new era), not the epoch the ledger was
/// in before the boundary. The node feeds `pending_era_transition` straight
/// into `EraHistory::record_era_transition(new_era, epoch)`.
#[test]
fn pending_era_transition_names_the_epoch_the_new_era_starts_in() {
    let mut ls = ledger_at(Era::Babbage, 8);
    schedule_pv(&mut ls, 9);
    let b = block(Era::Conway, EPOCH + 100, 2, tip_hash(&ls));
    ls.apply_block(&b, BlockValidationMode::ValidateAll)
        .expect("the due fork block applies");
    let (prev, new, epoch) = ls.pending_era_transition.expect("a transition is pending");
    assert_eq!((prev, new), (Era::Babbage, Era::Conway));
    assert_eq!(ls.epoch.0, 1, "the block is in epoch 1");
    assert_eq!(
        epoch.0, 1,
        "Conway starts in epoch 1, not in the old epoch 0"
    );
}

/// A fork enacted at the SECOND skipped boundary is recorded at that boundary,
/// not at the first one and not at the block's epoch. A Babbage ledger with a
/// `TestConwayHardForkAtEpoch` trigger at epoch 2, and the next block in epoch 3.
#[test]
fn the_transition_epoch_is_the_first_skipped_boundary_that_adopts_the_era() {
    let mut ls = ledger_at(Era::Babbage, 8);
    ls.set_hard_fork_triggers([(Era::Conway, 2)].into_iter().collect());
    let b = block(Era::Conway, 3 * EPOCH + 100, 2, tip_hash(&ls));
    ls.apply_block(&b, BlockValidationMode::ValidateAll)
        .expect("the fork block applies");
    let (_, new, epoch) = ls.pending_era_transition.expect("a transition");
    assert_eq!(new, Era::Conway);
    assert_eq!(
        epoch.0, 2,
        "Conway starts at the trigger epoch 2, not 1 or 3"
    );
    assert_eq!(
        ls.era_starts,
        vec![(Era::Conway, dugite_primitives::time::EpochNo(2))],
        "the start is kept for the snapshot"
    );
}

/// The Conway genesis is node config, not snapshot content: decoding a snapshot
/// leaves `conway_genesis_init` at `None`. A rollback that adopts a snapshot
/// taken before the Babbage -> Conway hard fork must still seed the genesis
/// constitution (Haskell `TranslateEra` builds `ConwayGovState` from
/// `ConwayGenesis`), so `adopt_snapshot_state` keeps the live ledger's.
#[test]
fn the_conway_genesis_survives_a_snapshot_rollback_into_the_hard_fork() {
    use dugite_ledger::eras::ConwayGenesisInit;
    use dugite_primitives::transaction::{Anchor, Constitution};

    let constitution = Constitution {
        anchor: Anchor {
            url: "https://constitution.example.com".to_string(),
            data_hash: Hash32::from_bytes([0xab; 32]),
        },
        script_hash: None,
    };
    let mut ls = ledger_at(Era::Babbage, 8);
    ls.conway_genesis_init = Some(ConwayGenesisInit {
        constitution: Some(constitution.clone()),
        ..Default::default()
    });

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("before-the-fork.snapshot");
    ls.save_snapshot(&path).expect("save snapshot");
    let loaded = LedgerState::load_snapshot(&path).expect("load snapshot");
    assert!(
        loaded.conway_genesis_init.is_none(),
        "control: the Conway genesis is config, not snapshot content"
    );
    ls.adopt_snapshot_state(loaded);

    let fork = block(Era::Conway, EPOCH + 100, 2, tip_hash(&ls));
    ls.apply_block(&fork, BlockValidationMode::ApplyOnly)
        .expect("the Conway block applies");
    assert_eq!(ls.era, Era::Conway);
    assert_eq!(
        ls.gov.governance.constitution,
        Some(constitution),
        "the hard fork after the rollback seeds the genesis constitution"
    );
}

/// The forks around a slot are those of the state after `extendToSlot` (`HardFork/Combinator/
/// State.hs`): the ones that the tick takes are over, and only a trigger can tell of another one,
/// since no block has followed the voting deadline of the new era's epoch.
#[test]
fn the_forks_around_a_slot_are_those_of_the_ticked_state() {
    let in_epoch = |epoch: u64| epoch * EPOCH + 100;
    let mut ls = ledger_at(Era::Babbage, 8);
    for epoch in 0..3 {
        assert_eq!(ls.forks_around(in_epoch(epoch)), (None, None));
    }
    schedule_pv(&mut ls, 9);
    assert_eq!(ls.forks_around(in_epoch(0)), (None, Some(1)));
    assert_eq!(ls.forks_around(EPOCH - 1), (None, Some(1)));
    assert_eq!(ls.forks_around(EPOCH), (Some(1), None));
    assert_eq!(ls.forks_around(in_epoch(2)), (Some(1), None));

    ls.hard_fork_triggers.insert(Era::Dijkstra, 3);
    assert_eq!(ls.forks_around(in_epoch(0)), (None, Some(1)));
    assert_eq!(ls.forks_around(in_epoch(1)), (Some(1), Some(3)));
    assert_eq!(ls.forks_around(in_epoch(3)), (Some(3), None));

    let k = ls.security_param as u32;
    for (count, known) in [(Some(k - 1), None), (Some(k), Some(1)), (None, Some(1))] {
        ls.blocks_after_voting = count;
        assert_eq!(ls.forks_around(in_epoch(0)), (None, known), "{count:?}");
    }
}
