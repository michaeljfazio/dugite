//! N2N (node-to-node) handshake version data codec.
//!
//! Supports protocol versions V14 and V15, as cardano-node 11.2.4 does by default, and V16 of
//! cardano-node 12.0.1 in a build that follows protocol version 12.
//!
//! Version data wire format (CBOR array):
//! ```text
//! [network_magic, initiator_only_diffusion_mode, peer_sharing, query]
//! ```
//!
//! Acceptance rules (matching Haskell `acceptableVersion`):
//! - `network_magic`: must match exactly
//! - `initiator_only`: min(ours, theirs) — degrade to unidirectional if either side requests it
//! - `peer_sharing`: AND(ours, theirs) — both must opt in
//! - `query`: OR(ours, theirs) — either side can request query mode

use dugite_serialization::supported::HIGHEST_PROTOCOL_VERSION;
use minicbor::{Decoder, Encoder};

use super::term;

/// N2N protocol version numbers.
pub const N2N_V14: u16 = 14;
pub const N2N_V15: u16 = 15;
/// LeiosNotify and LeiosFetch run from here on. The version data is that of V14.
pub const N2N_V16: u16 = 16;

/// All N2N versions we support, in preference order (highest first).
///
/// 16 goes with protocol version 12: endorser blocks are of no use to a node that cannot follow
/// the chain that has them. What cardano-node 11.2.4 calls 16 is experimental there and never
/// offered. 17 adds Peras, which dugite does not have.
pub const N2N_VERSIONS: &[u16] = if HIGHEST_PROTOCOL_VERSION >= 12 {
    &[N2N_V16, N2N_V15, N2N_V14]
} else {
    &[N2N_V15, N2N_V14]
};

/// N2N version data exchanged during handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct N2NVersionData {
    /// Network magic identifying the Cardano network (e.g., 764824073 for mainnet, 2 for preview).
    pub network_magic: u64,
    /// If true, this node only initiates connections (never accepts inbound).
    pub initiator_only: bool,
    /// Whether this node supports peer sharing.
    pub peer_sharing: bool,
    /// Whether this is a query-only connection (no block sync).
    pub query: bool,
}

/// Haskell's `show` of the `NodeToNodeVersionData` (ouroboros-network f4bf3dd066
/// `Cardano/Network/NodeToNode/Version.hs` L117-124), which cardano-node puts in its refusals.
/// `perasSupport` is `PerasUnsupported` in every version before 17.
impl std::fmt::Display for N2NVersionData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "NodeToNodeVersionData {{networkMagic = NetworkMagic {}, diffusionMode = {}, \
             peerSharing = {}, query = {}, perasSupport = PerasUnsupported}}",
            self.network_magic,
            if self.initiator_only {
                "InitiatorOnlyDiffusionMode"
            } else {
                "InitiatorAndResponderDiffusionMode"
            },
            if self.peer_sharing {
                "PeerSharingEnabled"
            } else {
                "PeerSharingDisabled"
            },
            if self.query { "True" } else { "False" },
        )
    }
}

impl N2NVersionData {
    /// Create version data for a full (non-query) node connection.
    ///
    /// `initiator_only` should be `true` when the node's `DiffusionMode` is
    /// `InitiatorOnly` — this tells remote peers not to attempt reverse
    /// connections.  Matches the Haskell handshake encoding where
    /// `InitiatorOnly` sends `true` and `InitiatorAndResponder` sends `false`.
    pub fn new(network_magic: u64, initiator_only: bool, peer_sharing: bool) -> Self {
        Self {
            network_magic,
            initiator_only,
            peer_sharing,
            query: false,
        }
    }

    /// Encode as CBOR: `[network_magic, initiator_only, peer_sharing, query]`.
    pub fn encode(&self, enc: &mut Encoder<&mut Vec<u8>>) {
        enc.array(4).expect("infallible");
        enc.u64(self.network_magic).expect("infallible");
        enc.bool(self.initiator_only).expect("infallible");
        // peer_sharing: 0 = disabled, 1 = enabled
        enc.u8(if self.peer_sharing { 1 } else { 0 })
            .expect("infallible");
        enc.bool(self.query).expect("infallible");
    }

    /// Decode the version data of `version`. An error is the text cardano-node gives, which
    /// is what it refuses a peer with (`nodeToNodeCodecCBORTerm`, ouroboros-network
    /// f4bf3dd066 `NodeToNode/Version.hs` L191-227). In the versions we have, the data has
    /// no `perasSupport`.
    pub fn decode(dec: &mut Decoder<'_>, version: u16) -> Result<Self, String> {
        let data = term::next_term(dec)?;
        let fields = term::list(data).and_then(|fields| match fields.as_slice() {
            [magic, mode, sharing, query, peras @ ..] => Some((
                term::int(magic)?,
                term::bool(mode)?,
                term::int(sharing)?,
                term::bool(query)?,
                peras.to_vec(),
            )),
            _ => None,
        });
        let Some((magic, initiator_only, sharing, query, peras)) = fields else {
            return Err(format!(
                "unexpected encoding when decoding NodeToNodeVersionData: {}",
                term::show(data)
            ));
        };
        let network_magic = super::decode_network_magic(magic)?;
        let peer_sharing = match sharing {
            0 => false,
            1 => true,
            other => return Err(format!("peerSharing is out of bound: {other}")),
        };
        if !peras.is_empty() {
            return Err(format!(
                "invalid encoding for perasSupport given the version NodeToNodeV_{version}: {}",
                term::show_list(&peras)
            ));
        }
        Ok(Self {
            network_magic,
            initiator_only,
            peer_sharing,
            query,
        })
    }

    /// Compute accepted version data from our data and the remote's.
    ///
    /// Returns `None` if network magic doesn't match.
    /// Otherwise applies the Haskell acceptance rules:
    /// - `initiator_only`: min(ours, theirs)
    /// - `peer_sharing`: AND
    /// - `query`: OR
    pub fn accept(&self, theirs: &Self) -> Option<Self> {
        if self.network_magic != theirs.network_magic {
            return None;
        }
        Some(Self {
            network_magic: self.network_magic,
            // min(ours, theirs) — if either side is initiator-only, use initiator-only
            initiator_only: self.initiator_only || theirs.initiator_only,
            // AND — both must opt in for peer sharing
            peer_sharing: self.peer_sharing && theirs.peer_sharing,
            // OR — either side can request query mode
            query: self.query || theirs.query,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let data = N2NVersionData::new(2, false, true);
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        data.encode(&mut enc);
        let mut dec = Decoder::new(&buf);
        let decoded = N2NVersionData::decode(&mut dec, 15).unwrap();
        assert_eq!(data, decoded);
    }

    /// Texts of `decodeTerm` (cardano-diffusion 1.4.1.0 `NodeToNode/Version.hs` L200-225).
    #[test]
    fn what_is_wrong_is_said_as_cardano_node_says_it() {
        for (data, version, text) in [
            // The first field that is out of bound counts.
            (
                &[0x84, 0x20, 0xf4, 0x02, 0xf4][..],
                14,
                "networkMagic out of bound: -1",
            ),
            (
                &[0x85, 0x02, 0xf4, 0x20, 0xf4, 0xf4],
                14,
                "peerSharing is out of bound: -1",
            ),
            (
                &[0x85, 0x02, 0xf4, 0x00, 0xf4, 0xf4],
                14,
                "invalid encoding for perasSupport given the version NodeToNodeV_14: [TBool False]",
            ),
            (
                &[0x86, 0x02, 0xf4, 0x00, 0xf4, 0xf5, 0x01],
                15,
                "invalid encoding for perasSupport given the version NodeToNodeV_15: \
                 [TBool True,TInt 1]",
            ),
            (
                &[0x9f, 0x02, 0xf4, 0x00, 0xf4, 0xff],
                15,
                "unexpected encoding when decoding NodeToNodeVersionData: \
                 TListI [TInt 2,TBool False,TInt 0,TBool False]",
            ),
        ] {
            let result = N2NVersionData::decode(&mut Decoder::new(data), version);
            assert_eq!(result.unwrap_err(), text);
        }
    }

    /// `decodePeerSharing` (cardano-diffusion 1.4.1.0 `NodeToNode/Version.hs`
    /// L210-213) knows 0 and 1.
    #[test]
    fn peer_sharing_is_zero_or_one() {
        let decode = |flag| {
            let bytes = [0x84, 0x02, 0xf4, flag, 0xf4];
            N2NVersionData::decode(&mut Decoder::new(&bytes), 15).map(|data| data.peer_sharing)
        };
        assert!(!decode(0).unwrap());
        assert!(decode(1).unwrap());
        for flag in [2, 0x17, 0x20] {
            assert!(decode(flag).is_err(), "{flag:#x}");
        }
    }

    /// `decodeNetworkMagic` (`NodeToNode/Version.hs`): a `Word32`.
    #[test]
    fn a_magic_has_32_bits() {
        let decode = |magic: u64| {
            let mut bytes = vec![0x84, 0x1b];
            bytes.extend(magic.to_be_bytes());
            bytes.extend([0xf4, 0x00, 0xf4]);
            N2NVersionData::decode(&mut Decoder::new(&bytes), 15).map(|data| data.network_magic)
        };
        assert_eq!(decode(0xffff_ffff).unwrap(), 0xffff_ffff);
        assert!(decode(0x1_0000_0000).is_err());
    }

    #[test]
    fn accept_matching_magic() {
        let ours = N2NVersionData::new(2, false, true);
        let theirs = N2NVersionData {
            network_magic: 2,
            initiator_only: false,
            peer_sharing: true,
            query: true,
        };
        let accepted = ours.accept(&theirs).unwrap();
        assert_eq!(accepted.network_magic, 2);
        assert!(!accepted.initiator_only); // min(false, false) = false
        assert!(accepted.peer_sharing); // AND(true, true)
        assert!(accepted.query); // OR(false, true)
    }

    #[test]
    fn accept_mismatched_magic() {
        let ours = N2NVersionData::new(2, false, true);
        let theirs = N2NVersionData::new(764824073, false, true);
        assert!(ours.accept(&theirs).is_none());
    }

    #[test]
    fn accept_initiator_only_takes_min() {
        let ours = N2NVersionData {
            network_magic: 2,
            initiator_only: true,
            peer_sharing: false,
            query: false,
        };
        let theirs = N2NVersionData::new(2, false, false);
        let accepted = ours.accept(&theirs).unwrap();
        // min means "degrade to initiator_only if either side sets it"
        assert!(accepted.initiator_only);
    }

    #[test]
    fn accept_peer_sharing_and() {
        let ours = N2NVersionData::new(2, false, true);
        let theirs = N2NVersionData::new(2, false, false);
        let accepted = ours.accept(&theirs).unwrap();
        assert!(!accepted.peer_sharing); // AND(true, false) = false
    }
}
