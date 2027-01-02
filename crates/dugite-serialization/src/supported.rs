//! Which blocks this version of dugite supports. **The one place to change when an era is
//! added.** Everything that has to tell a block of a later era from a damaged one asks here.

use crate::haskell_snapshot::cbor_utils::skip_cbor_value;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;

/// The highest major protocol version this node supports: what it writes in the headers it
/// forges, answers to `GetMaxMajorProtocolVersion`, and refuses every block above.
///
/// cardano-node 12.0.1 has 12 here as well.
pub const HIGHEST_PROTOCOL_VERSION: u64 = 12;

/// The newest supported era, by the tag of a stored block (`[tag, block]`): the one that
/// [`HIGHEST_PROTOCOL_VERSION`] belongs to.
///
/// The tag alone decides, not the protocol version in the header: that is the version the
/// producer is ready for, and a header may name any. Preview's last Conway blocks name 12, and
/// only mainnet limits it (`HeaderProtVerTooHigh` of cardano-ledger's Conway BBODY rule).
pub const NEWEST_ERA_TAG: u64 = match HIGHEST_PROTOCOL_VERSION {
    9..=11 => 7,
    12 => 8,
    _ => panic!("the era of this protocol version is not written down here"),
};

/// The newest era whose header is known to begin as those since Babbage do: `[[block number,
/// slot, previous hash, .., [major, _], ..], signature]`, the version in the tenth place. Of a
/// later era nothing but the tag is read.
const NEWEST_KNOWN_HEADER: u64 = 8;

/// A whole block that this version does not support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnsupportedBlock {
    pub era_tag: u64,
    /// `None`: the header is of an unknown form.
    pub header: Option<HeaderStart>,
}

/// What can be read of a header without a full decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeaderStart {
    pub slot: u64,
    /// `None`: the block follows genesis.
    pub prev: Option<Hash32>,
    pub protocol_major: u64,
}

/// `Some` if `block` is one well-formed CBOR item, `[tag, ..]`, of an era after the supported
/// ones. This is no proof that the bytes are the ones that were written:
/// the caller has to have that, from a CRC32 for example.
pub fn unsupported_block(block: &[u8]) -> Option<UnsupportedBlock> {
    block_after_era(block, newest_era_tag())
}

/// [`NEWEST_ERA_TAG`]. A test can lower it for its own thread (`for_tests`).
pub fn newest_era_tag() -> u64 {
    #[cfg(feature = "test-fixtures")]
    if let Some(tag) = for_tests::LOWERED_TO.get() {
        return tag;
    }
    NEWEST_ERA_TAG
}

/// A version that ends before the newest era, in tests: real blocks of that era are then what
/// blocks of the next one are to us.
#[cfg(feature = "test-fixtures")]
pub mod for_tests {
    thread_local! {
        pub(super) static LOWERED_TO: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    }

    /// Until this is dropped, this thread supports stored blocks up to Conway's.
    #[must_use]
    pub struct UpToConway(());

    pub fn support_up_to_conway() -> UpToConway {
        LOWERED_TO.set(Some(7));
        UpToConway(())
    }

    impl Drop for UpToConway {
        fn drop(&mut self) {
            LOWERED_TO.set(None);
        }
    }
}

/// [`unsupported_block`] with `newest` for the newest supported era.
pub fn block_after_era(block: &[u8], newest: u64) -> Option<UnsupportedBlock> {
    let mut d = minicbor::Decoder::new(block);
    if d.array().ok()? != Some(2) {
        return None;
    }
    let era_tag = d.u64().ok()?;
    if era_tag <= newest || skip_cbor_value(block).ok() != Some(block.len()) {
        return None;
    }
    let header = (era_tag <= NEWEST_KNOWN_HEADER)
        .then(|| header_start(&mut d))
        .flatten();
    Some(UnsupportedBlock { era_tag, header })
}

/// `d` is at the block, behind the era tag.
fn header_start(d: &mut minicbor::Decoder) -> Option<HeaderStart> {
    // The block, the header and the header's body.
    for _ in 0..3 {
        d.array().ok()?;
    }
    d.u64().ok()?;
    let slot = d.u64().ok()?;
    let prev = if d.datatype().ok()? == minicbor::data::Type::Null {
        d.skip().ok()?;
        None
    } else {
        Some(Hash32::from_bytes(d.bytes().ok()?.try_into().ok()?))
    };
    // Issuer key, VRF key, VRF result, body size, body hash, operational certificate.
    for _ in 0..6 {
        d.skip().ok()?;
    }
    d.array().ok()?;
    Some(HeaderStart {
        slot,
        prev,
        protocol_major: d.u64().ok()?,
    })
}

fn era_name(tag: u64) -> String {
    match u16::try_from(tag - 1).ok().and_then(Era::from_era_index) {
        Some(era) => format!("era tag {tag}, {era}"),
        None => format!("era tag {tag}"),
    }
}

impl std::fmt::Display for UnsupportedBlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let version = match self.header {
            Some(h) => format!("protocol version {}", h.protocol_major),
            None => "an unknown protocol version".into(),
        };
        write!(
            f,
            "a block of {version} ({}), which this version of dugite does not support. The \
             newest it supports is {}",
            era_name(self.era_tag),
            era_name(NEWEST_ERA_TAG),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Preview's block at slot 131,763,848, protocol version 12.
    const DIJKSTRA: &[u8] = include_bytes!("../tests/fixtures/preview_dijkstra_block_5003366.cbor");

    fn conway() -> Vec<u8> {
        hex::decode(include_str!("../tests/test_vectors/conway.hex").trim()).unwrap()
    }

    /// The Conway block with another protocol major in its header.
    fn conway_with_major(major: u8) -> Vec<u8> {
        let mut block = conway();
        let decoded = crate::decode_block_minimal(&block).unwrap();
        let version = &decoded.header.protocol_version;
        let (was, minor) = (version.major as u8, version.minor as u8);
        assert!(was < 24 && minor < 24 && major < 24, "one byte each");
        // Behind the 64 bytes of the certificate's signature.
        let sigma = &decoded.header.operational_cert.sigma;
        let at = block.windows(64).position(|w| w == &sigma[..]).unwrap() + 64;
        assert_eq!(block[at..at + 3], [0x82, was, minor], "control");
        block[at + 1] = major;
        block
    }

    #[test]
    fn the_newest_era_is_that_of_the_highest_protocol_version() {
        let index = u16::try_from(NEWEST_ERA_TAG - 1).unwrap();
        let era = Era::from_protocol_major(HIGHEST_PROTOCOL_VERSION);
        assert_eq!(Era::from_era_index(index), Some(era));
    }

    #[test]
    fn a_real_dijkstra_block_is_supported_and_was_not_before_version_12() {
        assert_eq!(unsupported_block(DIJKSTRA), None);
        let found = block_after_era(DIJKSTRA, 7).expect("not supported");
        assert_eq!(found.era_tag, 8);
        let header = found.header.expect("a known header");
        assert_eq!((header.slot, header.protocol_major), (131_763_848, 12));
        assert!(header.prev.unwrap().to_hex().starts_with("30864831"));
        let text = found.to_string();
        for part in ["(era tag 8, Dijkstra)", "protocol version 12"] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(
            text.ends_with("The newest it supports is era tag 8, Dijkstra"),
            "{text}"
        );
    }

    /// The version in a header is what its producer is ready for, and no reason to refuse a
    /// Conway block.
    #[test]
    fn a_conway_block_may_name_any_version() {
        for major in [9, 11, 12, 13, 14, 23] {
            assert_eq!(
                unsupported_block(&conway_with_major(major)),
                None,
                "{major}"
            );
        }
    }

    #[test]
    fn a_later_era_is_not_supported_whatever_is_in_the_block() {
        let found = unsupported_block(&[0x82, 0x09, 0x81, 0x00]).expect("not supported");
        assert_eq!((found.era_tag, found.header), (9, None));
        // The real block under a later tag: its header is not looked at.
        let mut block = DIJKSTRA.to_vec();
        block[1] = 9;
        assert_eq!(unsupported_block(&block), Some(found));
    }

    #[test]
    fn what_is_no_whole_block_is_not_called_unsupported() {
        for len in [0, 1, 2, 100, DIJKSTRA.len() - 1] {
            assert_eq!(unsupported_block(&DIJKSTRA[..len]), None, "{len} bytes");
        }
        let longer = [DIJKSTRA, &[0]].concat();
        assert_eq!(unsupported_block(&longer), None);
        assert_eq!(unsupported_block(&[0x83, 0x08, 0x80, 0x80]), None);
    }
}
