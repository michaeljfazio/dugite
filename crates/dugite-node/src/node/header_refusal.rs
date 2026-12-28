//! Whether a refused header is held against the peer that sent it, and what we tell the
//! operator of it.
//!
//! In every case the header stays out and the session ends. cardano-node disconnects on
//! any of these errors (`checkValid`, ouroboros-consensus 5.5.0.0
//! `MiniProtocol/ChainSync/Client.hs` L1914-1932) and has no other case, and so do we for
//! every header that is wrong by what we know. That includes our own ledger state, which can
//! come from an import and be wrong: every honest peer is then disconnected, and the
//! operator is told that the state is the likely cause ([`RefusedPeers`]).

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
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
    LeiosAnnouncement,
    LeiosCert,
    Other,
}

impl Reason {
    /// Each of them, in the order of the variants, with its `reason` in the metrics.
    pub(crate) const ALL: [(Self, &'static str); 18] = [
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
        (Self::LeiosAnnouncement, "leios_announcement"),
        (Self::LeiosCert, "leios_cert"),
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
        BodyHashMismatch { .. }
        | BodyExtractionFailed
        | LeiosCertFlagMismatch { .. }
        | LeiosCertWithTransactions { .. } => (Reason::Other, Peer),

        // What the predecessor's header announces, and whether an epoch began since.
        LeiosCertWithoutAnnouncement { .. } => (Reason::LeiosCert, Peer),
        // The periods and the size are parameters.
        LeiosCertTooYoung { .. } => (Reason::LeiosCert, PeerByOurState),
        LeiosEbTooBig { .. } => (Reason::LeiosAnnouncement, PeerByOurState),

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
        ObsoleteNode { .. } => (Reason::ProtocolVersion, PeerByOurState),
        // `HardForkEnvelopeErrWrongEra`: the era is forecast from our ledger.
        WrongEra(_) => (Reason::Era, PeerByOurState),
        // The overlay schedule: `d` and the genesis delegates.
        NotActiveOverlaySlot { .. }
        | WrongGenesisDelegate { .. }
        | UnknownGenesisKey(_)
        | GenesisVrfKeyMismatch { .. } => (Reason::Overlay, PeerByOurState),

        FutureBlock { .. }
        | OutsideForecast(_)
        | HeaderUnmeasurable(_)
        | LeiosParametersUnknown => (Reason::Other, Nobody),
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
pub(super) const SEVERAL: usize = 3;

/// The operator is told again after this long.
pub(super) const TELL_AGAIN: Duration = Duration::from_secs(600);

/// So long without a block of a peer, and with nothing but refused peers, is too long for a
/// node with one or two peers.
pub(super) const NOBODY_LEFT: Duration = Duration::from_secs(300);

/// Many more peers than a node has. A forger can come from ever new ports.
pub(super) const MOST: usize = 1_024;

/// The addresses whose headers our state refused since we last applied a block that
/// another pool made. Several of them say that the state may be wrong, and so does one, if
/// there is no peer that says otherwise.
#[derive(Debug, Default)]
pub(crate) struct RefusedPeers {
    addresses: HashSet<IpAddr>,
    told: Option<Instant>,
    /// From the first of these refusals on.
    episode: Option<Episode>,
}

#[derive(Debug)]
struct Episode {
    since: Instant,
    /// What was found of each peer's last header, and when.
    peers: HashMap<SocketAddr, (Last, Instant)>,
    told: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Last {
    Refused,
    Followed,
}

impl RefusedPeers {
    /// A header from `peer` was refused: by what our state says, or by itself. The number
    /// of addresses our state refused, when the operator is to be told.
    pub(crate) fn add(
        &mut self,
        peer: SocketAddr,
        by_our_state: bool,
        now: Instant,
    ) -> Option<usize> {
        if by_our_state {
            self.episode.get_or_insert_with(|| Episode {
                since: now,
                peers: HashMap::new(),
                told: false,
            });
        }
        if let Some(episode) = &mut self.episode {
            if episode.peers.len() < MOST || episode.peers.contains_key(&peer) {
                episode.peers.insert(peer, (Last::Refused, now));
            }
        }
        if !by_our_state {
            return None;
        }
        if self.addresses.len() < MOST {
            self.addresses.insert(peer.ip());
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

    /// A header from `peer` was right as far as we can tell.
    pub(crate) fn followed(&mut self, peer: SocketAddr, now: Instant) {
        // Nothing is kept once the operator was told.
        if let Some(episode) = self.episode.as_mut().filter(|e| !e.told) {
            // One that finds no room is among the sessions of `nobody_left`.
            if episode.peers.len() < MOST || episode.peers.contains_key(&peer) {
                episode.peers.insert(peer, (Last::Followed, now));
            }
        }
    }

    /// Whether for [`NOBODY_LEFT`] no block of a peer was applied and every peer that sent
    /// headers was refused: how many they are, and for how long. Once until a block is
    /// applied.
    ///
    /// `sessions` are the peers we follow now. One of them that was not refused may be an
    /// honest peer with nothing new to send, on a chain that stands still: then nothing is
    /// said, since the refused ones can be forgers.
    pub(crate) fn nobody_left<'a>(
        &mut self,
        mut sessions: impl Iterator<Item = &'a SocketAddr>,
        now: Instant,
    ) -> Option<(usize, Duration)> {
        let episode = self.episode.as_mut().filter(|e| !e.told)?;
        let recent = |at: Instant| now.duration_since(at) < NOBODY_LEFT;
        episode
            .peers
            .retain(|_, (last, at)| *last == Last::Refused || recent(*at));
        let peers = &episode.peers;
        let refused = |(last, _): &(Last, Instant)| *last == Last::Refused;
        if recent(episode.since)
            || !peers.values().all(refused)
            || sessions.any(|peer| !peers.get(peer).is_some_and(refused))
        {
            return None;
        }
        episode.told = true;
        Some((peers.len(), now.duration_since(episode.since)))
    }

    /// We applied a block whose header passed, and which our own pool did not make.
    pub(crate) fn block_applied(&mut self) {
        self.addresses.clear();
        self.episode = None;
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

        // Leios. The body is the peer's; the parameters are our state; a node without them has
        // its own configuration to blame.
        use dugite_primitives::leios::WhyNotCertifiable::NothingAnnounced;
        for (error, reason, blame) in [
            (
                ConsensusError::LeiosCertWithoutAnnouncement {
                    why: NothingAnnounced,
                    predecessor: None,
                    slot: 1,
                },
                Reason::LeiosCert,
                Blame::Peer,
            ),
            (
                ConsensusError::LeiosCertTooYoung {
                    announced: 1,
                    slot: 2,
                    earliest: 3,
                },
                Reason::LeiosCert,
                Blame::PeerByOurState,
            ),
            (
                ConsensusError::LeiosEbTooBig {
                    announced: 2,
                    max: 1,
                },
                Reason::LeiosAnnouncement,
                Blame::PeerByOurState,
            ),
            (
                ConsensusError::LeiosCertFlagMismatch {
                    header: true,
                    body: false,
                },
                Reason::Other,
                Blame::Peer,
            ),
            (
                ConsensusError::LeiosCertWithTransactions { transactions: 1 },
                Reason::Other,
                Blame::Peer,
            ),
            (
                ConsensusError::LeiosParametersUnknown,
                Reason::Other,
                Blame::Nobody,
            ),
        ] {
            assert_eq!(class_of(&error), (reason, blame), "{error}");
        }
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
        let add = |refused: &mut RefusedPeers, n: u8, port: u16| {
            refused.add(([192, 0, 2, n], port).into(), true, Instant::now())
        };
        for port in 1..=10 {
            assert_eq!(add(&mut refused, 1, port), None);
        }
        assert_eq!(add(&mut refused, 2, 1), None);
        let by_itself = refused.add(([192, 0, 2, 3], 1).into(), false, Instant::now());
        assert_eq!(by_itself, None, "says nothing about our state");
        assert_eq!(add(&mut refused, 3, 1), Some(3));
        assert_eq!(add(&mut refused, 4, 1), None, "just told");
        tokio::time::advance(TELL_AGAIN).await;
        assert_eq!(add(&mut refused, 4, 1), Some(4));
        tokio::time::advance(TELL_AGAIN).await;
        refused.block_applied();
        assert_eq!(add(&mut refused, 1, 1), None);
    }

    fn peer(n: u8) -> SocketAddr {
        ([192, 0, 2, n], 3001).into()
    }

    /// With one or two peers, five minutes in which each was refused raise the alarm: once,
    /// and again only after a block of a peer. A node without peers, or with peers that send
    /// nothing, has no refusal and no alarm.
    #[test]
    fn a_node_whose_every_peer_is_refused_says_so_once() {
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        for peers in [1, 2] {
            let mut refused = RefusedPeers::default();
            assert_eq!(refused.nobody_left([].iter(), at(9_000)), None);
            assert_eq!(refused.nobody_left([peer(1)].iter(), at(9_000)), None);
            for episode in [0, 10_000] {
                for n in 1..=peers {
                    assert_eq!(refused.add(peer(n), true, at(episode)), None);
                }
                // They are connected again, and have sent nothing yet.
                let sessions: Vec<_> = (1..=peers).map(peer).collect();
                let mut look = |secs| refused.nobody_left(sessions.iter(), at(episode + secs));
                assert_eq!(look(299), None);
                assert_eq!(look(300), Some((peers.into(), NOBODY_LEFT)));
                assert_eq!(look(5_000), None, "once");
                refused.block_applied();
                let sessions = sessions.iter();
                assert_eq!(refused.nobody_left(sessions, at(episode + 9_000)), None);
            }
        }
    }

    /// One peer that is not refused is enough for silence: one whose headers are followed,
    /// or one that we follow and that has nothing new. When it is refused as well, or gone,
    /// the alarm comes.
    #[test]
    fn a_peer_that_is_not_refused_keeps_the_alarm_silent() {
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let (forger, honest) = (peer(1), peer(2));
        let fresh = || {
            let mut refused = RefusedPeers::default();
            refused.add(forger, true, at(0));
            refused
        };

        let mut refused = fresh();
        refused.followed(honest, at(200));
        assert_eq!(refused.nobody_left([forger].iter(), at(400)), None);
        assert_eq!(refused.nobody_left([honest].iter(), at(600)), None);
        assert!(refused.nobody_left([].iter(), at(600)).is_some(), "gone");

        let mut refused = fresh();
        assert_eq!(refused.nobody_left([forger, honest].iter(), at(400)), None);
        // By itself, which counts for nothing alone.
        refused.add(honest, false, at(401));
        assert!(refused
            .nobody_left([forger, honest].iter(), at(402))
            .is_some());

        let mut by_itself = RefusedPeers::default();
        by_itself.add(forger, false, at(0));
        assert_eq!(by_itself.nobody_left([].iter(), at(400)), None);
    }
}
