//! N2C (node-to-client) handshake version data codec.
//!
//! Supports protocol versions V23 and V24, as cardano-node 12.0.1 does.
//!
//! ## Bit-15 Version Encoding
//! N2C protocol versions use bit-15 encoding on the wire: the version number
//! is `v | 0x8000` (bit 15 set). For example, V23 = 32791 on the wire.
//! This distinguishes N2C versions from N2N versions in the handshake.
//!
//! Version data wire format: `[network_magic, query]`

use minicbor::{Decoder, Encoder};

use super::term;

/// N2C protocol version number (logical value, before bit-15 encoding).
pub const N2C_V23: u16 = 23;

/// Has `GetStakePoolState` and `GetLeiosCommittee`, and the genesis with its `extraConfig`.
pub const N2C_V24: u16 = 24;

/// All N2C versions we support, in preference order (highest first).
///
/// `supportedNodeToClientVersions` (ouroboros-consensus 6.1.0.0 `Cardano/Node.hs` L361-362):
/// 23 came with cardano-node 10.7.0, 24 with 12.0.0. `latestReleasedNodeVersion` (L365) is 24,
/// so it is offered without `ExperimentalProtocolsEnabled`. Older clients can talk to neither
/// node.
pub const N2C_VERSIONS: &[u16] = &[N2C_V24, N2C_V23];

/// Encode a logical N2C version to its wire representation (bit-15 set).
pub fn encode_n2c_version(v: u16) -> u16 {
    v | 0x8000
}

/// Decode a wire N2C version to its logical version number (clear bit-15).
pub fn decode_n2c_version(wire: u16) -> u16 {
    wire & 0x7FFF
}

/// Check if a wire version number is an N2C version (bit-15 set).
pub fn is_n2c_version(wire: u16) -> bool {
    wire & 0x8000 != 0
}

/// N2C version data exchanged during handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct N2CVersionData {
    /// Network magic identifying the Cardano network.
    pub network_magic: u64,
    /// Whether this is a query-only connection.
    pub query: bool,
}

/// Haskell's `show` of the `NodeToClientVersionData` (ouroboros-network f4bf3dd066
/// `Cardano/Network/NodeToClient/Version.hs` L116-120), which cardano-node puts in its refusals.
impl std::fmt::Display for N2CVersionData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "NodeToClientVersionData {{networkMagic = NetworkMagic {}, query = {}}}",
            self.network_magic,
            if self.query { "True" } else { "False" },
        )
    }
}

impl N2CVersionData {
    /// Create version data for a standard (non-query) N2C connection.
    pub fn new(network_magic: u64) -> Self {
        Self {
            network_magic,
            query: false,
        }
    }

    /// Encode as CBOR: `[network_magic, query]`.
    pub fn encode(&self, enc: &mut Encoder<&mut Vec<u8>>) {
        enc.array(2).expect("infallible");
        enc.u64(self.network_magic).expect("infallible");
        enc.bool(self.query).expect("infallible");
    }

    /// Decode the version data, a list of definite length with the magic and the query flag.
    /// It is the same in every version. An error is the text cardano-node gives, which is
    /// what it refuses a client with (`nodeToClientCodecCBORTerm`, ouroboros-network
    /// f4bf3dd066 `NodeToClient/Version.hs` L144-152).
    pub fn decode(dec: &mut Decoder<'_>, _version: u16) -> Result<Self, String> {
        let data = term::next_term(dec)?;
        let fields = term::list(data).and_then(|fields| match fields.as_slice() {
            [magic, query] => Some((term::int(magic)?, term::bool(query)?)),
            _ => None,
        });
        let (magic, query) =
            fields.ok_or_else(|| format!("unknown encoding: {}", term::show(data)))?;
        Ok(Self {
            network_magic: super::decode_network_magic(magic)?,
            query,
        })
    }

    /// Compute accepted version data.
    /// Returns `None` if network magic doesn't match.
    pub fn accept(&self, theirs: &Self) -> Option<Self> {
        if self.network_magic != theirs.network_magic {
            return None;
        }
        Some(Self {
            network_magic: self.network_magic,
            query: self.query || theirs.query,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bit15_encoding() {
        assert_eq!(encode_n2c_version(16), 32784); // 16 | 0x8000
        assert_eq!(encode_n2c_version(17), 32785);
        assert_eq!(encode_n2c_version(23), 32791);
    }

    #[test]
    fn bit15_decoding() {
        assert_eq!(decode_n2c_version(32784), 16);
        assert_eq!(decode_n2c_version(32791), 23);
    }

    #[test]
    fn is_n2c_detection() {
        assert!(is_n2c_version(32784)); // V16 on wire
        assert!(!is_n2c_version(14)); // N2N V14
        assert!(!is_n2c_version(15)); // N2N V15
    }

    #[test]
    fn roundtrip() {
        let data = N2CVersionData {
            network_magic: 764824073,
            query: true,
        };
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        data.encode(&mut enc);
        let mut dec = Decoder::new(&buf);
        let decoded = N2CVersionData::decode(&mut dec, 23).unwrap();
        assert_eq!(data, decoded);
    }

    #[test]
    fn accept_matching_magic() {
        let ours = N2CVersionData::new(2);
        let theirs = N2CVersionData {
            network_magic: 2,
            query: true,
        };
        let accepted = ours.accept(&theirs).unwrap();
        assert_eq!(accepted.network_magic, 2);
        assert!(accepted.query); // OR(false, true)
    }

    #[test]
    fn accept_mismatched_magic() {
        let ours = N2CVersionData::new(2);
        let theirs = N2CVersionData::new(764824073);
        assert!(ours.accept(&theirs).is_none());
    }

    /// `decodeTerm` of `nodeToClientCodecCBORTerm` (cardano-diffusion 1.4.1.0
    /// `NodeToClient/Version.hs`) knows a list of two only.
    #[test]
    fn version_data_is_a_list_of_two() {
        let decode = |bytes: &[u8]| N2CVersionData::decode(&mut Decoder::new(bytes), 23);
        assert_eq!(decode(&[0x82, 0x02, 0xf4]).unwrap(), N2CVersionData::new(2));
        assert!(decode(&[0x81, 0x02]).is_err(), "[magic]");
        assert!(
            decode(&[0x83, 0x02, 0xf4, 0xf5]).is_err(),
            "a third element"
        );
        assert!(
            decode(&[0x9f, 0x02, 0xf4, 0xff]).is_err(),
            "indefinite length"
        );
    }

    #[test]
    fn all_n2c_wire_versions() {
        // Verify all supported versions encode correctly
        for &v in N2C_VERSIONS {
            let wire = encode_n2c_version(v);
            assert!(is_n2c_version(wire));
            assert_eq!(decode_n2c_version(wire), v);
        }
    }

    // ── C10 tests: network_magic Word32 range validation ──────────────────────

    /// C10: network_magic = u32::MAX should be accepted (top of valid range).
    #[test]
    fn c10_network_magic_u32_max_accepted() {
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(2).expect("infallible");
        enc.u64(u32::MAX as u64).expect("infallible");
        enc.bool(false).expect("infallible");
        let mut dec = Decoder::new(&buf);
        let data = N2CVersionData::decode(&mut dec, 23).unwrap();
        assert_eq!(data.network_magic, u32::MAX as u64);
    }

    /// C10: network_magic = u32::MAX + 1 should be rejected.
    #[test]
    fn c10_network_magic_overflow_rejected_two_elem() {
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(2).expect("infallible");
        enc.u64(u32::MAX as u64 + 1).expect("infallible");
        enc.bool(false).expect("infallible");
        let mut dec = Decoder::new(&buf);
        assert!(
            N2CVersionData::decode(&mut dec, 23).is_err(),
            "network_magic > u32::MAX must be rejected"
        );
    }

    /// C10: mainnet magic (764824073) is within Word32 range and must be accepted.
    #[test]
    fn c10_mainnet_magic_accepted() {
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(2).expect("infallible");
        enc.u64(764_824_073u64).expect("infallible");
        enc.bool(false).expect("infallible");
        let mut dec = Decoder::new(&buf);
        let data = N2CVersionData::decode(&mut dec, 23).unwrap();
        assert_eq!(data.network_magic, 764_824_073);
    }
}
