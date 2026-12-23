//! How often each genesis-delegate rule (Shelley to Babbage) has judged a transaction.
//!
//! Updates and MIR certificates are rare: a replay in which none of these rules refuses a block
//! shows nothing unless the rules ran. A rule is counted when it had what it needs and reached a
//! verdict, whatever the verdict. The counts are of this process.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

static MIR_DEADLINE: AtomicU64 = AtomicU64::new(0);
static MIR_POTS: AtomicU64 = AtomicU64::new(0);
static MIR_QUORUM: AtomicU64 = AtomicU64::new(0);
static UPDATE_KEYS: AtomicU64 = AtomicU64::new(0);
static UPDATE_THIS_EPOCH: AtomicU64 = AtomicU64::new(0);
static UPDATE_NEXT_EPOCH: AtomicU64 = AtomicU64::new(0);
static UPDATE_WITNESSES: AtomicU64 = AtomicU64::new(0);

/// See the [module](self) documentation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GenesisRuleCounts {
    /// `MIRCertificateTooLateinEpochDELEG`, per certificate.
    pub mir_deadline: u64,
    /// The rules on the amounts and the pots, per certificate.
    pub mir_pots: u64,
    /// `MIRInsufficientGenesisSigsUTXOW`, per transaction with a MIR certificate.
    pub mir_quorum: u64,
    /// `NonGenesisUpdatePPUP`, per update.
    pub update_keys: u64,
    /// `PPUpdateWrongEpoch` before the voting deadline, per update.
    pub update_this_epoch: u64,
    /// `PPUpdateWrongEpoch` from the voting deadline on, per update.
    pub update_next_epoch: u64,
    /// `witsVKeyNeededGenDelegs`, per update.
    pub update_witnesses: u64,
}

/// The counts of this process so far.
pub fn genesis_rule_counts() -> GenesisRuleCounts {
    GenesisRuleCounts {
        mir_deadline: MIR_DEADLINE.load(Relaxed),
        mir_pots: MIR_POTS.load(Relaxed),
        mir_quorum: MIR_QUORUM.load(Relaxed),
        update_keys: UPDATE_KEYS.load(Relaxed),
        update_this_epoch: UPDATE_THIS_EPOCH.load(Relaxed),
        update_next_epoch: UPDATE_NEXT_EPOCH.load(Relaxed),
        update_witnesses: UPDATE_WITNESSES.load(Relaxed),
    }
}

pub(super) fn mir_deadline() {
    MIR_DEADLINE.fetch_add(1, Relaxed);
}

pub(super) fn mir_pots() {
    MIR_POTS.fetch_add(1, Relaxed);
}

pub(super) fn mir_quorum() {
    MIR_QUORUM.fetch_add(1, Relaxed);
}

pub(super) fn update_keys() {
    UPDATE_KEYS.fetch_add(1, Relaxed);
}

pub(super) fn update_epoch(period: super::VotingPeriod) {
    match period {
        super::VotingPeriod::ForThisEpoch => UPDATE_THIS_EPOCH.fetch_add(1, Relaxed),
        super::VotingPeriod::ForNextEpoch => UPDATE_NEXT_EPOCH.fetch_add(1, Relaxed),
    };
}

pub(super) fn update_witnesses() {
    UPDATE_WITNESSES.fetch_add(1, Relaxed);
}
