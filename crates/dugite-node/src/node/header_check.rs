//! The check of one header of a peer's chain, before its block is fetched:
//! ouroboros-consensus 5.5.0.0 `checkTime` and `checkValid`
//! (`MiniProtocol/ChainSync/Client.hs`), for the Praos eras (Babbage and later).
//!
//! [`prepare`] does what costs nothing: it takes the ledger view the header is
//! judged by and compares the envelope. What is left is the cryptography, a
//! [`CryptoCheck`], which holds all it needs and can run anywhere.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use dugite_consensus::praos::{BlockIssuerInfo, ConsensusError, OuroborosPraos};
use dugite_ledger::state::header_state::{
    EpochHeaderView, HeaderClock, HeaderMark, HeaderState, HeaderTip, HeaderViews, ViewLookup,
};
use dugite_primitives::block::BlockHeader;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224, Hash28, Hash32};
use dugite_primitives::nonce::Nonce;
use dugite_primitives::time::SlotNo;

/// A header as it arrived.
pub(crate) struct Arrived<'a> {
    pub header: &'a BlockHeader,
    /// The era tag of its wrapper. It is not part of the header's hash.
    pub era: Era,
    /// The length of the header's own bytes (Haskell `originalBytesSize`).
    pub size: u64,
}

/// The chain the header extends.
pub(crate) struct Chain<'a> {
    /// The header state where the peer's chain leaves ours.
    pub intersection: HeaderMark,
    /// The header state after the peer's previous header.
    pub parent: &'a HeaderState,
}

/// Why a header cannot be judged yet. Each ends when our own chain moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wait {
    /// The slot is past the forecast range of the intersection. Haskell waits
    /// here too.
    ForecastRange,
    /// The header is in a later epoch than the views from the intersection reach
    /// (only where an epoch is shorter than the forecast range).
    BeyondIntersection,
    /// How many blocks followed the voting deadline on the chain that ends with this
    /// one is not known, and with it whether a hard fork is (`shelleyAfterVoting`).
    /// Haskell has the number in its ledger state.
    UnknownVotes(HeaderTip),
    /// We have no view for the epoch. Haskell cannot get here: a lasting one is
    /// a defect of ours.
    NoView,
}

pub(crate) enum Prepared {
    Wait(Wait),
    Bad(ConsensusError),
    /// The header is of an era before Babbage, on a slot of that era: it is
    /// followed but not verified.
    OlderEra,
    Check(Box<CryptoCheck>),
}

/// The part of a header check that is left after [`prepare`].
#[derive(Clone)]
pub(crate) struct CryptoCheck {
    /// The header with the epoch nonce it is judged by.
    pub(super) header: BlockHeader,
    era: Era,
    /// The issuer's counter in the parent's state, when it has one.
    pub(super) counters: HashMap<Hash28, u64>,
    pub(super) issuer: Option<BlockIssuerInfo>,
    pub(super) protocol_major: u64,
}

/// Headers whose opcert signature, KES signature and VRF proof have been verified:
/// usually every peer sends the same ones. The hash covers every byte of a header,
/// the era says how they are read, and the epoch nonce is the one other input.
///
/// A failure is not kept: a peer can cause any number of them. A header that
/// passed was signed by a pool for a slot it won, so nobody can fill this at will.
#[derive(Default)]
pub(crate) struct KnownProofs(parking_lot::Mutex<(HashSet<ProofKey>, VecDeque<ProofKey>)>);

/// Header hash, era tag, epoch nonce.
type ProofKey = (Hash32, Era, Hash32);

impl KnownProofs {
    pub(super) const MOST: usize = 8_192;

    pub(super) fn contains(&self, key: &ProofKey) -> bool {
        self.0.lock().0.contains(key)
    }

    pub(super) fn add(&self, key: ProofKey) {
        let mut known = self.0.lock();
        let (keys, order) = &mut *known;
        if !keys.insert(key) {
            return;
        }
        order.push_back(key);
        if order.len() > Self::MOST {
            if let Some(oldest) = order.pop_front() {
                keys.remove(&oldest);
            }
        }
    }
}

impl CryptoCheck {
    pub(super) fn proofs(&self) -> ProofKey {
        (self.header.header_hash, self.era, self.header.epoch_nonce)
    }

    pub(crate) fn run(
        &self,
        consensus: &OuroborosPraos,
        known: &KnownProofs,
    ) -> Result<(), ConsensusError> {
        let proofs = self.proofs();
        let (counters, issuer) = (&self.counters, self.issuer.as_ref());
        let protocol_major = Some(self.protocol_major);
        if known.contains(&proofs) {
            return consensus.validate_stored_header_again(
                counters,
                &self.header,
                issuer,
                None,
                protocol_major,
            );
        }
        consensus.validate_stored_header_full(
            counters,
            &self.header,
            issuer,
            None,
            protocol_major,
        )?;
        known.add(proofs);
        Ok(())
    }
}

/// The ledger view a header at `slot` is judged by, and the era the slot is in.
/// The era is `None` while our own chain is empty: the ledger takes its first
/// block's.
pub(crate) fn slot_view(
    clock: &HeaderClock,
    views: &HeaderViews,
    security_param: u64,
    chain: &Chain<'_>,
    slot: SlotNo,
) -> Result<(Arc<EpochHeaderView>, Option<Era>), Wait> {
    let Chain {
        intersection,
        parent,
    } = chain;
    // `checkTime`. The range comes first: past it the view, and with it the era,
    // is not known yet.
    if slot.0 >= clock.forecast_end(intersection.tip.map(|t| t.slot), slot) {
        return Err(Wait::ForecastRange);
    }
    let intersection_epoch = intersection.epoch(clock);
    let epoch = clock.epoch_of_slot(slot);
    let view = match views.lookup(intersection_epoch, parent.epoch(clock), epoch) {
        ViewLookup::Known(view) => view,
        ViewLookup::BeyondIntersection => return Err(Wait::BeyondIntersection),
        ViewLookup::NotPublished => return Err(Wait::NoView),
    };
    let era = views
        .era_from(
            intersection_epoch,
            intersection.after_voting,
            security_param,
            epoch,
        )
        .map_err(Wait::UnknownVotes)?;
    Ok((view, era))
}

/// The error for a header of `slot` whose tag is not the era the slot is in.
pub(crate) fn wrong_era(slot: SlotNo, due: Era, tagged: Era) -> ConsensusError {
    ConsensusError::WrongEra(format!(
        "slot {} is in {due}, the header is tagged {tagged}",
        slot.0
    ))
}

/// What an announcement of an endorser block that did not come with its chain is judged by, once
/// [`prepare_announcement`] found nothing wrong.
pub(crate) struct AnnouncementCheck {
    pub check: Box<CryptoCheck>,
    /// The operational certificate is older than the last one of its issuer that we know of
    /// (`StaleOCIN`). That can be for our lag, so it is no fault, but the header is not used.
    pub stale: bool,
}

/// Judges a header by our last final block, `chain`, and not by its predecessor
/// (`validateAnnouncementHeader`, ouroboros-consensus 12.0.1
/// `MiniProtocol/LeiosNotify/Client/Announcements/Validation.hs`, and
/// `validateLeiosAnnouncementPolyPraos`): without the checks against the predecessor, that on
/// what it certifies among them, and with an operational certificate of any later number.
pub(crate) fn prepare_announcement(
    clock: &HeaderClock,
    views: &HeaderViews,
    security_param: u64,
    consensus: &OuroborosPraos,
    chain: &Chain<'_>,
    arrived: &Arrived<'_>,
) -> Result<Result<AnnouncementCheck, ConsensusError>, Wait> {
    let mut check = match prepare_by(
        clock,
        views,
        security_param,
        consensus,
        chain,
        arrived,
        false,
    ) {
        Prepared::Wait(why) => return Err(why),
        Prepared::Bad(e) => return Ok(Err(e)),
        Prepared::OlderEra => {
            let what = "an announcement in an era without endorser blocks".into();
            return Ok(Err(ConsensusError::WrongEra(what)));
        }
        Prepared::Check(check) => check,
    };
    let pool = blake2b_224(&arrived.header.issuer_vkey);
    let number = arrived.header.operational_cert.sequence_number;
    let stale = check.counters.get(&pool).is_some_and(|last| number < *last);
    check.counters.insert(pool, number);
    Ok(Ok(AnnouncementCheck { check, stale }))
}

pub(crate) fn prepare(
    clock: &HeaderClock,
    views: &HeaderViews,
    security_param: u64,
    consensus: &OuroborosPraos,
    chain: &Chain<'_>,
    arrived: &Arrived<'_>,
) -> Prepared {
    prepare_by(
        clock,
        views,
        security_param,
        consensus,
        chain,
        arrived,
        true,
    )
}

/// `extends`: the header is the next one after `chain.parent`.
fn prepare_by(
    clock: &HeaderClock,
    views: &HeaderViews,
    security_param: u64,
    consensus: &OuroborosPraos,
    chain: &Chain<'_>,
    arrived: &Arrived<'_>,
    extends: bool,
) -> Prepared {
    let parent = chain.parent;
    let header = arrived.header;
    let slot = header.slot;
    let (view, era) = match slot_view(clock, views, security_param, chain, slot) {
        Ok(known) => known,
        Err(wait) => return Prepared::Wait(wait),
    };

    // `validateEnvelope`, in its order (`HeaderValidation.hs`).
    // Byron's is left out: an EBB shares its predecessor's number. A Byron tag on
    // a later era's slot is refused below.
    if extends && arrived.era != Era::Byron {
        if let Err(e) = envelope(consensus, parent, header) {
            return Prepared::Bad(e);
        }
    }
    if let Some(due) = era.filter(|due| *due != arrived.era) {
        return Prepared::Bad(wrong_era(slot, due, arrived.era));
    }
    if arrived.era < Era::Babbage {
        return Prepared::OlderEra;
    }
    // `ObsoleteNode`, which Haskell reports before the sizes, is checked again
    // with the cryptography; either error refuses the header.
    if let Err(e) = consensus.validate_envelope(
        slot,
        header.body_size,
        Some(arrived.size),
        view.max_block_body_size,
        view.max_block_header_size,
    ) {
        return Prepared::Bad(e);
    }

    // The first of the protocol's own checks, before the KES and VRF ones.
    let limits = view.leios.as_ref();
    let leios = if extends {
        dugite_consensus::check_leios_header(header, limits, parent.certifiable_at(clock, slot))
    } else {
        dugite_consensus::check_leios_announcement(header, limits)
    };
    if let Err(e) = leios {
        return Prepared::Bad(e);
    }

    let pool = blake2b_224(&header.issuer_vkey);
    let mut header = header.clone();
    header.epoch_nonce = parent.epoch_nonce_at(clock, arrived.era, view.extra_entropy, slot);
    Prepared::Check(Box::new(CryptoCheck {
        header,
        era: arrived.era,
        counters: parent
            .opcert_counter(&pool)
            .map(|n| (pool, n))
            .into_iter()
            .collect(),
        issuer: view.issuer(&pool).map(|v| BlockIssuerInfo {
            vrf_keyhash: v.vrf_keyhash,
            pool_stake: v.pool_stake,
            total_active_stake: v.total_active_stake,
        }),
        protocol_major: view.protocol_major,
    }))
}

/// `ppExtraEntropy` of the slot's epoch, which the header state of an era before
/// Babbage needs.
pub(crate) fn extra_entropy(
    clock: &HeaderClock,
    views: &HeaderViews,
    intersection: HeaderMark,
    parent: HeaderMark,
    slot: SlotNo,
) -> Nonce {
    match views.lookup(
        intersection.epoch(clock),
        parent.epoch(clock),
        clock.epoch_of_slot(slot),
    ) {
        ViewLookup::Known(view) => view.extra_entropy,
        _ => Nonce::Neutral,
    }
}

/// The header against its predecessor, from Shelley on.
fn envelope(
    consensus: &OuroborosPraos,
    parent: &HeaderState,
    header: &BlockHeader,
) -> Result<(), ConsensusError> {
    let parent = parent.tip();
    let expected = parent.map_or(0, |t| t.block_no.0.saturating_add(1));
    if header.block_number.0 != expected {
        return Err(ConsensusError::UnexpectedBlockNo {
            expected,
            actual: header.block_number.0,
        });
    }
    if let Some(parent) = parent.filter(|t| header.slot <= t.slot) {
        return Err(ConsensusError::InvalidBlock(format!(
            "slot {} is not after its predecessor's, {}",
            header.slot.0, parent.slot.0
        )));
    }
    // The first header of a chain names no block (`GenesisHash`).
    if header.prev_hash != parent.map_or(Hash32::ZERO, |t| t.hash) {
        return Err(ConsensusError::DoesNotExtendChain);
    }
    consensus.validate_if_checkpoint(header.block_number.0, &header.header_hash)
}
