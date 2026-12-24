//! Whether a refused header is held against the peer that sent it, and what we tell the
//! operator of it.
//!
//! In every case the header stays out and the session ends. cardano-node disconnects on
//! any of these errors (`checkValid`, ouroboros-consensus 5.5.0.0
//! `MiniProtocol/ChainSync/Client.hs` L1914-1932) and has no other case, and so do we for
//! every header that is wrong by what we know. That includes our own ledger state, which can
//! come from an import and be wrong: every honest peer is then disconnected, and the
//! operator is told that the state is the likely cause ([`RefusedPeers`]).

use std::collections::HashSet;
use std::net::IpAddr;
use std::time::Duration;

use dugite_consensus::praos::ConsensusError;
use tokio::time::Instant;

/// Who answers for a refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Blame {
    /// The peer: the header is wrong by itself, by its predecessor or by the genesis
    /// configuration.
    Peer,
    /// The peer: the header is wrong by what our ledger state says. Refusals of several
    /// peers point at that state ([`RefusedPeers`]).
    PeerByOurState,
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
///
/// [`LEADER_VALUE_TOO_BIG`] is how the Praos check begins its refusal of a leader value.
pub(crate) fn class_of(error: &ConsensusError) -> (Reason, Blame) {
    use Blame::{Nobody, Peer, PeerByOurState};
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
        UnregisteredPool { .. } | UnknownBlockIssuer(_) => (Reason::UnknownPool, PeerByOurState),
        VrfKeyMismatch => (Reason::VrfKey, PeerByOurState),
        // `VRFKeyBadProof`: the epoch nonce.
        InvalidVrfProof | VrfVerification(_) => (Reason::VrfProof, PeerByOurState),
        // `VRFLeaderValueTooBig`: the stake.
        NotSlotLeader => (Reason::Leader, PeerByOurState),
        // `VRFLeaderValueTooBig` as the Praos check gives it, which has no variant for it.
        InvalidBlock(why) if why.starts_with(LEADER_VALUE_TOO_BIG) => {
            (Reason::Leader, PeerByOurState)
        }
        // What else has no variant of its own.
        InvalidBlock(_) => (Reason::Other, PeerByOurState),
        // `CounterTooSmallOCERT`, `CounterOverIncrementedOCERT`: the counters.
        OpcertSequenceRegression { .. } | OpcertCounterOverIncremented { .. } => {
            (Reason::OpcertCounter, PeerByOurState)
        }
        // `envelopeChecks` reads the limits and the version from the ledger view
        // (`Shelley/Protocol/Praos.hs` L59-78).
        BlockHeaderTooLarge { .. } | BlockBodyTooLarge { .. } => (Reason::Size, PeerByOurState),
        ObsoleteNode { .. } | HeaderProtVerTooHigh { .. } => {
            (Reason::ProtocolVersion, PeerByOurState)
        }
        // `HardForkEnvelopeErrWrongEra`: the era is forecast from our ledger.
        WrongEra(_) => (Reason::Era, PeerByOurState),
        // The overlay schedule: `d` and the genesis delegates.
        NotActiveOverlaySlot { .. }
        | WrongGenesisDelegate { .. }
        | UnknownGenesisKey(_)
        | GenesisVrfKeyMismatch { .. } => (Reason::Overlay, PeerByOurState),

        FutureBlock { .. } | OutsideForecast(_) | HeaderUnmeasurable(_) => (Reason::Other, Nobody),
    }
}

/// A header that was refused. Its session ends.
#[derive(Debug)]
#[must_use]
pub(crate) struct Refusal {
    pub(crate) error: ConsensusError,
    /// Whether it is held against the peer: its connection is closed, as a failure.
    pub(crate) blames: bool,
}

/// The first words of `OuroborosPraos`'s refusal of a leader value over the threshold
/// (`dugite_consensus::praos`, in an `InvalidBlock`).
const LEADER_VALUE_TOO_BIG: &str = "VRF leader eligibility check failed";

/// Peers on so many addresses are more likely right than our own state is.
const SEVERAL: usize = 3;

/// The operator is told again after this long.
const TELL_AGAIN: Duration = Duration::from_secs(600);

/// The addresses whose headers our state refused since we last applied a block that
/// another pool made. Several of them say that the state may be wrong.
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

    /// We applied a block whose header passed, and which our own pool did not make.
    pub(crate) fn block_applied(&mut self) {
        self.addresses.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What our state says is the peer's fault as much as what the header shows by itself.
    /// What is about our clock or our own records never is.
    #[test]
    fn only_what_is_ours_blames_nobody() {
        let hash = dugite_primitives::hash::Hash32::ZERO;
        let by_itself = [
            ConsensusError::InvalidKesSignature,
            ConsensusError::InvalidOperationalCert,
            ConsensusError::CheckpointMismatch {
                block_no: 1,
                expected: hash,
                got: hash,
            },
        ];
        let by_our_state = [
            ConsensusError::InvalidVrfProof,
            ConsensusError::VrfKeyMismatch,
            ConsensusError::NotSlotLeader,
            ConsensusError::WrongEra(String::new()),
            ConsensusError::BlockHeaderTooLarge {
                header_size: 2,
                max_block_header_size: 1,
            },
        ];
        let ours = [
            ConsensusError::FutureBlock {
                current: 1,
                block: 9,
            },
            ConsensusError::UnexpectedBlockNo {
                expected: 1,
                actual: 2,
            },
        ];
        assert_eq!(by_itself.map(|e| class_of(&e).1), [Blame::Peer; 3]);
        assert_eq!(
            by_our_state.map(|e| class_of(&e).1),
            [Blame::PeerByOurState; 5]
        );
        assert_eq!(ours.map(|e| class_of(&e).1), [Blame::Nobody; 2]);
    }

    /// A leader value over the threshold is counted as that, and another `InvalidBlock`
    /// is not. That the Praos check words it so: `era_tag_tests`,
    /// `a_peers_first_header_of_the_next_epoch_is_elected_by_the_stake_of_mark`.
    #[test]
    fn a_leader_value_over_the_threshold_has_its_own_reason() {
        let over = ConsensusError::InvalidBlock(
            "VRF leader eligibility check failed: slot=7, sigma=1/2, proto=10".into(),
        );
        assert_eq!(class_of(&over), (Reason::Leader, Blame::PeerByOurState));
        let other = ConsensusError::InvalidBlock("the body is not the header's".into());
        assert_eq!(class_of(&other), (Reason::Other, Blame::PeerByOurState));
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
        refused.block_applied();
        assert_eq!(refused.add(ip(1), Instant::now()), None);
    }
}
