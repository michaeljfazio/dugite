//! Whether a refused header is held against the peer that sent it, and what we tell the
//! operator of it.
//!
//! In every case the header stays out and the session ends. cardano-node disconnects on
//! any of these errors (`checkValid`, ouroboros-consensus 5.5.0.0
//! `MiniProtocol/ChainSync/Client.hs` L1914-1932) and has no other case. We do: the state
//! we judge by can come from an import, and a part of it that no block has used yet can be
//! wrong. Every honest peer would then be blamed for it.
//!
//! The epoch nonce and the `set` distribution judge the epoch of the start tip, the
//! candidate nonce and `mark` the one after it, and the evolving nonce, once the candidate
//! is frozen, the one after that. So each of the three epochs is proven by an applied block
//! of its own whose header passed. A block of our own pool proves nothing: we made it by the
//! same state.

use std::collections::HashSet;
use std::net::IpAddr;
use std::time::Duration;

use dugite_consensus::praos::ConsensusError;
use dugite_primitives::time::EpochNo;
use tokio::time::Instant;

/// Who answers for a refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Blame {
    /// The peer: the header is wrong by itself, by its predecessor or by the genesis
    /// configuration.
    Peer,
    /// The peer, once the state of the header's epoch is proven ([`ProvenEpochs`]).
    PeerOnceProven,
    /// Nobody: this is about our clock, our reading of the bytes or our record of the
    /// peer's chain.
    Nobody,
}

/// What a header was refused for, as the metrics name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reason {
    Malformed,
    Predecessor,
    Checkpoint,
    Era,
    Size,
    ProtocolVersion,
    UnknownPool,
    VrfKey,
    VrfProof,
    Leader,
    OpcertSignature,
    OpcertCounter,
    KesPeriod,
    KesSignature,
    Overlay,
    Other,
}

impl Reason {
    /// Each of them, in the order of the variants, with its `reason` in the metrics.
    pub(crate) const ALL: [(Self, &'static str); 16] = [
        (Self::Malformed, "malformed"),
        (Self::Predecessor, "predecessor"),
        (Self::Checkpoint, "checkpoint"),
        (Self::Era, "era"),
        (Self::Size, "size"),
        (Self::ProtocolVersion, "protocol_version"),
        (Self::UnknownPool, "unknown_pool"),
        (Self::VrfKey, "vrf_key"),
        (Self::VrfProof, "vrf_proof"),
        (Self::Leader, "leader"),
        (Self::OpcertSignature, "opcert_signature"),
        (Self::OpcertCounter, "opcert_counter"),
        (Self::KesPeriod, "kes_period"),
        (Self::KesSignature, "kes_signature"),
        (Self::Overlay, "overlay"),
        (Self::Other, "other"),
    ];
}

/// What a header was refused for, and who answers for it.
///
/// The Haskell constructors are those of `PraosValidationErr` (`Protocol/Praos.hs`
/// L345-382), `HeaderEnvelopeError` (`HeaderValidation.hs` L262-282) and
/// `HardForkEnvelopeErr` (`HardFork/Combinator/Ledger.hs` L385-390). There is no
/// catch-all arm: a new error has to be classed.
pub(crate) fn class_of(error: &ConsensusError) -> (Reason, Blame) {
    use Blame::{Nobody, Peer, PeerOnceProven};
    use ConsensusError::*;
    match error {
        // The session compares the number with its own copy of the peer's chain first, and
        // that refusal (Haskell's `UnexpectedBlockNo`) is the peer's fault. Here the two
        // copies differ, so one of ours is wrong.
        UnexpectedBlockNo { .. } => (Reason::Predecessor, Nobody),
        // `UnexpectedPrevHash`.
        DoesNotExtendChain => (Reason::Predecessor, Peer),
        CheckpointMismatch { .. } => (Reason::Checkpoint, Peer),
        // `KESBeforeStartOCERT`, `KESAfterEndOCERT`: slots and genesis parameters.
        KesPeriodBeforeCert { .. } | KesExpired { .. } => (Reason::KesPeriod, Peer),
        // `InvalidSignatureOCERT`.
        InvalidOperationalCert => (Reason::OpcertSignature, Peer),
        // `InvalidKesSignatureOCERT`.
        InvalidKesSignature => (Reason::KesSignature, Peer),
        // A field of a wrong length. cardano-node's decoder refuses it, but for the VRF
        // output, which no proof gives in another length: `VRFKeyBadProof`, by any nonce.
        EmptyVrfKey | EmptyIssuerVkey | MalformedHeaderField { .. } => (Reason::Malformed, Peer),
        // About a block's body: no header check gives them.
        BodyHashMismatch { .. } | BodyExtractionFailed => (Reason::Other, Peer),

        // `VRFKeyUnknown`, `VRFKeyWrongVRFKey`: the pool distribution.
        UnregisteredPool { .. } | UnknownBlockIssuer(_) => (Reason::UnknownPool, PeerOnceProven),
        VrfKeyMismatch => (Reason::VrfKey, PeerOnceProven),
        // `VRFKeyBadProof`: the epoch nonce.
        InvalidVrfProof | VrfVerification(_) => (Reason::VrfProof, PeerOnceProven),
        // `VRFLeaderValueTooBig`: the stake.
        NotSlotLeader => (Reason::Leader, PeerOnceProven),
        // `VRFLeaderValueTooBig` again, and what else has no variant of its own.
        InvalidBlock(_) => (Reason::Other, PeerOnceProven),
        // `CounterTooSmallOCERT`, `CounterOverIncrementedOCERT`: the counters.
        OpcertSequenceRegression { .. } | OpcertCounterOverIncremented { .. } => {
            (Reason::OpcertCounter, PeerOnceProven)
        }
        // `envelopeChecks` reads the limits and the version from the ledger view
        // (`Shelley/Protocol/Praos.hs` L59-78).
        BlockHeaderTooLarge { .. } | BlockBodyTooLarge { .. } => (Reason::Size, PeerOnceProven),
        ObsoleteNode { .. } | HeaderProtVerTooHigh { .. } => {
            (Reason::ProtocolVersion, PeerOnceProven)
        }
        // `HardForkEnvelopeErrWrongEra`: the era is forecast from our ledger.
        WrongEra(_) => (Reason::Era, PeerOnceProven),
        // The overlay schedule: `d` and the genesis delegates.
        NotActiveOverlaySlot { .. }
        | WrongGenesisDelegate { .. }
        | UnknownGenesisKey(_)
        | GenesisVrfKeyMismatch { .. } => (Reason::Overlay, PeerOnceProven),

        FutureBlock { .. } | OutsideForecast(_) | HeaderUnmeasurable(_) => (Reason::Other, Nobody),
    }
}

/// A header that was refused. Its session ends.
#[derive(Debug)]
#[must_use]
pub(crate) struct Refusal {
    pub(crate) error: ConsensusError,
    /// Whether it is held against the peer.
    pub(crate) blames: bool,
}

/// The epochs of which we have applied a block whose header we judged. Kept in memory
/// only, so every start begins again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProvenEpochs {
    start: EpochNo,
    /// The start tip's epoch and the two after it. One flag each: a block of the second
    /// says nothing about the first, in which a peer on a fork can still have headers.
    judged: [bool; 3],
}

impl ProvenEpochs {
    pub(crate) fn starting_in(start: EpochNo) -> Self {
        Self {
            start,
            judged: [false; 3],
        }
    }

    /// A block of `epoch` was applied after its header passed. Not for a block we forged,
    /// nor for one that was applied unjudged.
    pub(crate) fn applied(&mut self, epoch: EpochNo) {
        if let Some(judged) = self.index(epoch).and_then(|i| self.judged.get_mut(i)) {
            *judged = true;
        }
    }

    /// Whether a refusal of a header in `epoch` may be held against its sender.
    pub(crate) fn may_blame(&self, epoch: EpochNo, blame: Blame) -> bool {
        match blame {
            Blame::Peer => true,
            Blame::Nobody => false,
            Blame::PeerOnceProven => self
                .index(epoch)
                .and_then(|i| self.judged.get(i))
                .copied()
                .unwrap_or(epoch > self.start),
        }
    }

    fn index(&self, epoch: EpochNo) -> Option<usize> {
        usize::try_from(epoch.0.checked_sub(self.start.0)?).ok()
    }
}

/// Peers on so many addresses are more likely right than our own state is.
const SEVERAL: usize = 3;

/// The operator is told again after this long.
const TELL_AGAIN: Duration = Duration::from_secs(600);

/// The addresses whose headers our state refused since it was last proven. It says that
/// the state may be wrong, also after the epochs above are proven: a pool's opcert counter
/// is only used by that pool's next block.
#[derive(Debug, Default)]
pub(crate) struct RefusedPeers {
    addresses: HashSet<IpAddr>,
    told: Option<Instant>,
}

impl RefusedPeers {
    /// A header from `address` was refused by what our state says. The number of
    /// addresses, when the operator is to be told.
    pub(crate) fn add(&mut self, address: IpAddr, now: Instant) -> Option<usize> {
        if self.addresses.len() < 1_024 {
            self.addresses.insert(address);
        }
        let due = self
            .told
            .is_none_or(|told| now.duration_since(told) >= TELL_AGAIN);
        if self.addresses.len() < SEVERAL || !due {
            return None;
        }
        self.told = Some(now);
        Some(self.addresses.len())
    }

    /// We applied a block whose header passed.
    pub(crate) fn proven(&mut self) {
        self.addresses.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const E: u64 = 7;

    fn blames(proven: &ProvenEpochs, epoch: u64) -> bool {
        proven.may_blame(EpochNo(epoch), Blame::PeerOnceProven)
    }

    /// What is wrong in an import shows in the epoch that first uses it: the epoch nonce
    /// in the start tip's, the candidate nonce in the next, the evolving one in the third.
    /// Each is proven by a block of its own epoch and by no other.
    #[test]
    fn each_of_the_first_three_epochs_is_proven_by_its_own_block() {
        for proven_epoch in E..E + 3 {
            let mut proven = ProvenEpochs::starting_in(EpochNo(E));
            for epoch in E..E + 3 {
                assert!(!blames(&proven, epoch), "{epoch} at the start");
            }
            proven.applied(EpochNo(proven_epoch));
            for epoch in E..E + 3 {
                assert_eq!(blames(&proven, epoch), epoch == proven_epoch, "{epoch}");
            }
        }
    }

    /// The start tip is the last block of its epoch, and we apply one of the next. An
    /// honest peer on a fork that still has a block in the start tip's epoch is judged by
    /// a nonce that nothing has proven.
    #[test]
    fn a_block_of_the_next_epoch_does_not_prove_the_start_tips() {
        let mut proven = ProvenEpochs::starting_in(EpochNo(E));
        proven.applied(EpochNo(E + 1));
        assert!(!blames(&proven, E));
        assert!(blames(&proven, E + 1));
        assert!(!blames(&proven, E + 2));
    }

    /// From the fourth epoch on the nonce was made by blocks we applied. That is not so for
    /// what a header check reads of a single pool: the rewards of an imported snapshot are in
    /// the leader distribution up to the fifth epoch, and a pool's opcert counter and VRF key
    /// hash stay as imported until it uses them. For these no block of another pool is a
    /// proof, and the error of [`RefusedPeers`] is what tells. Nothing is known of an epoch
    /// before the start.
    #[test]
    fn later_epochs_blame_and_earlier_ones_do_not() {
        let mut proven = ProvenEpochs::starting_in(EpochNo(E));
        proven.applied(EpochNo(E - 1));
        proven.applied(EpochNo(E + 3));
        assert_eq!(proven, ProvenEpochs::starting_in(EpochNo(E)));
        assert!(blames(&proven, E + 3));
        assert!(!blames(&proven, E - 1));
    }

    /// What does not come from our state is the peer's fault from the first header on, and
    /// what is about our clock or our own records never is.
    #[test]
    fn only_what_our_state_says_waits_for_a_proof() {
        let hash = dugite_primitives::hash::Hash32::ZERO;
        let mut proven = ProvenEpochs::starting_in(EpochNo(E));
        let refusals = |proven: &ProvenEpochs| {
            [
                ConsensusError::InvalidKesSignature,
                ConsensusError::InvalidOperationalCert,
                ConsensusError::CheckpointMismatch {
                    block_no: 1,
                    expected: hash,
                    got: hash,
                },
                ConsensusError::InvalidVrfProof,
                ConsensusError::VrfKeyMismatch,
                ConsensusError::WrongEra(String::new()),
                ConsensusError::BlockHeaderTooLarge {
                    header_size: 2,
                    max_block_header_size: 1,
                },
                ConsensusError::FutureBlock {
                    current: 1,
                    block: 9,
                },
                ConsensusError::UnexpectedBlockNo {
                    expected: 1,
                    actual: 2,
                },
            ]
            .map(|e| proven.may_blame(EpochNo(E), class_of(&e).1))
        };
        let (yes, no) = (true, false);
        assert_eq!(refusals(&proven), [yes, yes, yes, no, no, no, no, no, no]);
        proven.applied(EpochNo(E));
        assert_eq!(
            refusals(&proven),
            [yes, yes, yes, yes, yes, yes, yes, no, no]
        );
    }

    /// One peer cannot raise the alarm however often it comes. Three addresses do, once in
    /// ten minutes, and an applied block starts the count again.
    #[tokio::test(start_paused = true)]
    async fn several_addresses_raise_the_alarm_and_one_does_not() {
        let mut refused = RefusedPeers::default();
        let ip = |n: u8| IpAddr::from([192, 0, 2, n]);
        for _ in 0..10 {
            assert_eq!(refused.add(ip(1), Instant::now()), None);
        }
        assert_eq!(refused.add(ip(2), Instant::now()), None);
        assert_eq!(refused.add(ip(3), Instant::now()), Some(3));
        assert_eq!(refused.add(ip(4), Instant::now()), None, "just told");
        tokio::time::advance(TELL_AGAIN).await;
        assert_eq!(refused.add(ip(4), Instant::now()), Some(4));
        tokio::time::advance(TELL_AGAIN).await;
        refused.proven();
        assert_eq!(refused.add(ip(1), Instant::now()), None);
    }
}
