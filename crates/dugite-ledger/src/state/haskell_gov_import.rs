//! Governance terms of a Haskell ledger-state import: proposals and the DRep
//! pulser.
//!
//! cardano-ledger `95b369053fd32422695a81fb7d5289d6dd35eee2`.
//!
//! # The pulser a snapshot carries
//!
//! `Conway/Governance/DRepPulser.hs` L468-472 encodes a `DRepPulsingState` as
//! `DRComplete snap ratifyState` in BOTH constructors (the `DRPulsing` arm runs
//! `finishDRepPulser` first), so a snapshot never holds a half-pulsed state. The
//! `DRComplete` it holds is exactly what the next boundary consumes
//! (`Conway/Rules/Epoch.hs` L298-301, `extractDRepPulsingState`):
//!
//! ```haskell
//! pulsingState = epochState0 ^. epochStateDRepPulsingStateL
//! ratifyState@RatifyState {rsEnactState, rsEnacted, rsExpired} =
//!   extractDRepPulsingState pulsingState
//! ```
//!
//! An import that drops it leaves nothing to ratify at the first boundary after
//! the import (`Default (DRepPulsingState)` is `DRComplete def def`, an empty
//! result), which is the divergence this module closes.
//!
//! # What is on the wire and what is not
//!
//! `DRComplete` carries `PulsingSnapshot { psProposals, psDRepDistr,
//! psDRepState, psPoolDistr }` and `RatifyState { rsEnactState, rsEnacted,
//! rsExpired, rsDelayed }`. It does NOT carry the pulser's `dpCurrentEpoch`,
//! `dpCommitteeState` or the vote delegations: those lived in the `DRPulsing`
//! record that `finishDRepPulser` discarded. They are reconstructed as follows,
//! each from the term that provably equals it at the import point:
//!
//! * `dpCurrentEpoch` is `eNo` of the boundary that froze the pulser
//!   (`setFreshDRepPulsingState eNo`, `Conway/Governance.hs` L473-509), i.e. the
//!   epoch the snapshot's `NewEpochState` is in.
//! * the committee, the constitution and the four enacted roots at freeze time
//!   are the live ones: all of them change only at a boundary, and a boundary is
//!   where the pulser was frozen.
//! * the frozen treasury is the live epoch treasury: `setFreshDRepPulsingState`
//!   seals it into `dpEnactState` (`Conway/Governance.hs` L513), it moves only
//!   at a boundary, and the wire value of `ensTreasury` is always 0 because
//!   RATIFY's last step resets it (`Conway/Rules/Ratify.hs` L361).
//! * hot-key authorisations, resignations and vote delegations are taken from
//!   live state. They can differ from their freeze-time values only if the
//!   chain moved them mid-epoch; the boundary applies the plan's decision and
//!   never recomputes it, so none of the three is read until the NEXT pulser
//!   replaces this one.

use super::{
    Anchor, Constitution, DRepPulsingState, DRepRegistration, EnactedGovTerms, GovActionId,
    GovRelation, GovernanceState, ProposalState, PulsedRatifyState, PulsingSnapshot,
    VotingStakePoolDistr,
};
use dugite_primitives::credentials::Credential;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::time::EpochNo;
use dugite_primitives::transaction::{GovAction, Rational, Vote, Voter, VotingProcedure};
use dugite_primitives::value::Lovelace;
use dugite_serialization::haskell_snapshot::types::{
    HaskellConstitution, HaskellDRep, HaskellDRepPulsingState, HaskellGovActionId,
    HaskellGovActionState, HaskellVote,
};
use imbl::HashMap as ImblHashMap;
use imbl::OrdMap as ImblOrdMap;

/// The 32-byte typed key dugite uses for a credential: the 28-byte hash, with
/// byte 28 set to `1` for a script credential.
fn typed_credential_key(tag: u8, hash: &Hash28) -> Hash32 {
    let mut bytes = [0u8; 32];
    bytes[..28].copy_from_slice(hash.as_bytes());
    if tag == 1 {
        bytes[28] = 0x01;
    }
    Hash32::from_bytes(bytes)
}

pub(super) fn gov_action_id(id: &HaskellGovActionId) -> GovActionId {
    GovActionId {
        transaction_id: id.tx_hash,
        action_index: id.index as u32,
    }
}

pub(super) fn convert_constitution(c: &HaskellConstitution) -> Constitution {
    Constitution {
        anchor: Anchor {
            url: c.anchor_url.clone(),
            data_hash: c.anchor_hash,
        },
        script_hash: c.script_hash,
    }
}

/// One Haskell `GovActionState` as dugite's proposal record, plus its votes.
///
/// Used for both the live `Proposals` and the pulser's `psProposals`, so the two
/// sets are converted by one function and cannot drift.
pub(super) fn convert_gov_action_state(
    gas: &HaskellGovActionState,
    submission_index: u64,
) -> (
    GovActionId,
    ProposalState,
    ImblOrdMap<Voter, VotingProcedure>,
) {
    let action_id = gov_action_id(&gas.gas_id);
    let (mut yes, mut no, mut abstain) = (0u64, 0u64, 0u64);
    let mut votes: ImblOrdMap<Voter, VotingProcedure> = ImblOrdMap::new();
    let to_vote = |v: HaskellVote| match v {
        HaskellVote::No => Vote::No,
        HaskellVote::Yes => Vote::Yes,
        HaskellVote::Abstain => Vote::Abstain,
    };
    let mut tally = |v: HaskellVote| match v {
        HaskellVote::Yes => yes += 1,
        HaskellVote::No => no += 1,
        HaskellVote::Abstain => abstain += 1,
    };
    let to_credential = |tag: u8, h: Hash28| -> Credential {
        if tag == 0 {
            Credential::VerificationKey(h)
        } else {
            Credential::Script(h)
        }
    };
    for ((tag, hash28), v) in &gas.committee_votes {
        tally(*v);
        votes.insert(
            Voter::ConstitutionalCommittee(to_credential(*tag, *hash28)),
            VotingProcedure {
                vote: to_vote(*v),
                anchor: None,
            },
        );
    }
    for ((tag, hash28), v) in &gas.drep_votes {
        tally(*v);
        votes.insert(
            Voter::DRep(to_credential(*tag, *hash28)),
            VotingProcedure {
                vote: to_vote(*v),
                anchor: None,
            },
        );
    }
    for (pool_id, v) in &gas.pool_votes {
        tally(*v);
        // Voter::StakePool key is the 32-byte typed credential (28-byte key hash
        // zero-padded to 32 with type-byte 0 at position 28). Pool keys are key
        // credentials, so the type-byte stays 0 and `to_hash32_padded` suffices.
        votes.insert(
            Voter::StakePool(pool_id.to_hash32_padded()),
            VotingProcedure {
                vote: to_vote(*v),
                anchor: None,
            },
        );
    }

    let state = ProposalState {
        procedure: gas.procedure.clone(),
        proposed_epoch: gas.proposed_in,
        expires_epoch: gas.expires_after,
        yes_votes: yes,
        no_votes: no,
        abstain_votes: abstain,
        submission_index,
    };
    (action_id, state, votes)
}

/// Haskell `hasChangesToPParams` (`Conway/Governance.hs` L323-327).
fn has_changes_to_pparams(gas: &HaskellGovActionState) -> bool {
    matches!(
        gas.procedure.gov_action,
        GovAction::ParameterChange { .. } | GovAction::HardForkInitiation { .. }
    )
}

/// Map a decoded `DRComplete` onto dugite's pulser.
///
/// `epoch` is the epoch of the imported `NewEpochState`. `live` is the
/// governance state already built from the rest of the snapshot (proposals,
/// committee, enacted roots, vote delegations); see the module docs for which
/// terms are read from it and why that is exact.
pub(super) fn convert_drep_pulsing_state(
    p: &HaskellDRepPulsingState,
    epoch: EpochNo,
    treasury: u64,
    mark_active_stake: u64,
    live: &GovernanceState,
) -> DRepPulsingState {
    let ens = &p.rs_enact_state;

    // ── PulsingSnapshot ─────────────────────────────────────────────────────
    let mut proposals: ImblOrdMap<GovActionId, ProposalState> = ImblOrdMap::new();
    let mut votes_by_action: ImblOrdMap<GovActionId, ImblOrdMap<Voter, VotingProcedure>> =
        ImblOrdMap::new();
    for (i, gas) in p.ps_proposals.iter().enumerate() {
        // A pulser proposal is one the live set also holds (proposals are only
        // ever appended mid-epoch), so reuse the live submission index; the
        // enumeration index is the same value for a prefix and is the fallback.
        let id = gov_action_id(&gas.gas_id);
        let idx = live
            .proposals
            .get(&id)
            .map_or(i as u64, |s| s.submission_index);
        let (id, state, votes) = convert_gov_action_state(gas, idx);
        proposals.insert(id.clone(), state);
        if !votes.is_empty() {
            votes_by_action.insert(id, votes);
        }
    }

    let mut drep_distr: ImblHashMap<Hash32, u64> = ImblHashMap::new();
    let (mut drep_no_confidence, mut drep_abstain) = (0u64, 0u64);
    let (mut drep_no_confidence_delegated, mut drep_abstain_delegated) = (false, false);
    for (drep, stake) in &p.ps_drep_distr {
        match drep {
            HaskellDRep::KeyHash(h) => {
                drep_distr.insert(typed_credential_key(0, h), *stake);
            }
            HaskellDRep::ScriptHash(h) => {
                drep_distr.insert(typed_credential_key(1, h), *stake);
            }
            // Ordinary keys of `psDRepDistr`: present only when an account
            // delegates to them, which is what the two flags record.
            HaskellDRep::AlwaysAbstain => {
                drep_abstain = *stake;
                drep_abstain_delegated = true;
            }
            HaskellDRep::AlwaysNoConfidence => {
                drep_no_confidence = *stake;
                drep_no_confidence_delegated = true;
            }
        }
    }

    // Verbatim, delegators included: they are the set as of the freeze, which the
    // live accounts no longer give.
    let drep_state: ImblOrdMap<Hash32, DRepRegistration> = p
        .ps_drep_state
        .iter()
        .map(|((tag, h), s)| {
            let drep = DRepRegistration {
                credential: if *tag == 0 {
                    Credential::VerificationKey(*h)
                } else {
                    Credential::Script(*h)
                },
                deposit: Lovelace(s.deposit),
                anchor: s.anchor.as_ref().map(|(url, data_hash)| Anchor {
                    url: url.clone(),
                    data_hash: *data_hash,
                }),
                registered_epoch: EpochNo(0), // Not in a Haskell snapshot.
                drep_expiry: s.expiry,
                active: epoch.0 <= s.expiry.0,
                delegs: s
                    .delegators
                    .iter()
                    .map(|(tag, h)| typed_credential_key(*tag, h))
                    .collect(),
            };
            (typed_credential_key(*tag, h), drep)
        })
        .collect();

    // `psPoolDistr` is `finalVotingStakePoolDistr` (`DRepPulser.hs` L398): the
    // proposal deposits are ALREADY in it, so it is taken verbatim. The total is
    // not on the wire. It is the sum of the pools, plus the 1 lovelace that
    // `nonZeroOr 1` seeds it with when the mark holds no active stake
    // (`State/Stake.hs` L157-159, cardano-ledger 8af7a3a915). The mark rotates
    // only at a boundary, so the imported one is the one this pulser was built on.
    let individual: ImblOrdMap<Hash28, u64> = p.ps_pool_distr.iter().copied().collect();
    let total = individual
        .values()
        .fold(u64::from(mark_active_stake == 0), |acc, s| {
            acc.saturating_add(*s)
        });
    let pool_distr = VotingStakePoolDistr { individual, total };

    let snapshot = PulsingSnapshot {
        proposals,
        votes_by_action,
        committee_hot_keys: live.committee_hot_keys.clone(),
        committee_expiration: live.committee_expiration.clone(),
        committee_resigned: live.committee_resigned.clone(),
        committee_threshold: live.committee_threshold.clone(),
        no_confidence: live.no_confidence,
        enacted_pparam_update: live.enacted_pparam_update.clone(),
        enacted_hard_fork: live.enacted_hard_fork.clone(),
        enacted_committee: live.enacted_committee.clone(),
        enacted_constitution: live.enacted_constitution.clone(),
        snapshot_epoch: epoch,
        // `ensTreasury` is not on the wire: RATIFY's last step zeroes it
        // (`Ratify.hs` L361). The sealed value is the epoch treasury at the
        // freeze, which moves only at a boundary, so it is the live one.
        treasury,
        vote_delegations: live.vote_delegations.clone(),
        drep_distr,
        drep_state,
        drep_no_confidence,
        drep_abstain,
        drep_no_confidence_delegated,
        drep_abstain_delegated,
        pool_distr,
    };

    // ── RatifyState ─────────────────────────────────────────────────────────
    let committee_expiration: ImblHashMap<Hash32, EpochNo> = ens
        .committee
        .iter()
        .flat_map(|c| c.members.iter())
        .map(|((tag, h), exp)| (typed_credential_key(*tag, h), EpochNo(*exp)))
        .collect();
    let to_opt = |o: &Option<HaskellGovActionId>| o.as_ref().map(gov_action_id);
    let roots = &ens.prev_gov_action_ids;
    let enact_state = EnactedGovTerms {
        committee_expiration,
        committee_threshold: ens.committee.as_ref().map(|c| Rational {
            numerator: c.threshold.0,
            denominator: c.threshold.1,
        }),
        constitution: ens.constitution.as_ref().map(convert_constitution),
        prev_gov_action_ids: GovRelation {
            pparam: to_opt(&roots.pparam_update),
            hard_fork: to_opt(&roots.hard_fork),
            committee: to_opt(&roots.committee),
            constitution: to_opt(&roots.constitution),
        },
    };
    let ratify_state = PulsedRatifyState {
        computed_at_epoch: epoch,
        enacted: p
            .rs_enacted
            .iter()
            .map(|g| gov_action_id(&g.gas_id))
            .collect(),
        expired: p.rs_expired.iter().map(gov_action_id).collect(),
        delayed: p.rs_delayed,
        cur_pparams: ens.cur_pparams.clone(),
        has_pparams_changes: p.rs_enacted.iter().any(has_changes_to_pparams),
        enact_state,
    };

    DRepPulsingState {
        snapshot,
        ratify_state,
    }
}
