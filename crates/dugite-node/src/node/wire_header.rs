//! A header as ChainSync carries it, read in one place.
//!
//! The ChainSync client asks many things of a header before it follows it: slot,
//! number, parent, hash, era, size, and what the full check verifies. All of them come
//! from the one [`WireHeader`] made on arrival. Readers of their own could take the same
//! bytes for different headers, and a check then says nothing about what is fetched.
//!
//! A header that does not decode ends the session, as in cardano-node, whose ChainSync
//! codec decodes each one: `[era, #6.24(header)]`
//! (`unwrapCBORinCBOR ((Right .) <$> decodeShelleyHeader)`, ouroboros-consensus 5.5.0.0
//! `Shelley/Node/Serialisation.hs`), and Byron's `[0, [[kind, size], #6.24(header)]]`.

use dugite_ledger::state::header_state::HeaderTip;
use dugite_primitives::block::BlockHeader;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_256, Hash32};
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_serialization::SerializationError;

use super::sync::HeaderFacts;

/// A header off the wire.
#[derive(Debug)]
pub(crate) struct WireHeader {
    pub facts: HeaderFacts,
    /// The era it is tagged with. The hash does not cover it.
    pub era: Era,
    /// The size of the header as `maxBlockHeaderSize` limits it
    /// ([`dugite_serialization::header_size`]). 0 for Byron.
    pub size: u64,
    /// `None` for Byron.
    pub header: Option<BlockHeader>,
}

/// Why a header cannot be read.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Unreadable {
    /// `[0, #6.24(header)]`, as dugite served Byron headers up to 2.8.0. cardano-node
    /// refuses it too: whether it is a boundary block's, which its hash covers, is not
    /// in it.
    #[error(
        "a Byron header without the kind and size of its block, as dugite up to 2.8.0 serves it. \
         Sync this part of the chain from another node"
    )]
    OldByronForm,
    #[error("a malformed Byron header")]
    Byron,
    #[error("unknown era {0}")]
    Era(u64),
    #[error(transparent)]
    Header(#[from] SerializationError),
}

impl WireHeader {
    /// `byron_epoch_length`: 0 for mainnet's.
    pub(crate) fn read(wrapped: &[u8], byron_epoch_length: u64) -> Result<Self, Unreadable> {
        if is_byron(wrapped) {
            let Some((kind, header)) = unwrap_byron_n2n_header(wrapped) else {
                return Err(match dugite_serialization::unwrap_wire_header(wrapped) {
                    Ok(_) => Unreadable::OldByronForm,
                    Err(_) => Unreadable::Byron,
                });
            };
            let facts = byron_facts(kind, header, byron_epoch_length).ok_or(Unreadable::Byron)?;
            return Ok(Self {
                facts,
                era: Era::Byron,
                size: 0,
                header: None,
            });
        }
        let (index, inner) = dugite_serialization::unwrap_wire_header(wrapped)?;
        let era = u16::try_from(index)
            .ok()
            .and_then(Era::from_era_index)
            .ok_or(Unreadable::Era(index))?;
        let header = dugite_serialization::decode_wire_wrapped_block_header(wrapped)?;
        Ok(Self {
            facts: HeaderFacts {
                slot: header.slot.0,
                hash: *header.header_hash.as_bytes(),
                prev_hash: *header.prev_hash.as_bytes(),
                block_no: header.block_number.0,
                byron: false,
                byron_ebb: false,
            },
            era,
            size: dugite_serialization::header_size(era, inner).ok_or(Unreadable::Era(index))?,
            header: Some(header),
        })
    }

    pub(crate) fn tip(&self) -> HeaderTip {
        HeaderTip {
            slot: SlotNo(self.facts.slot),
            hash: Hash32::from_bytes(self.facts.hash),
            block_no: BlockNo(self.facts.block_no),
        }
    }

    /// The size of the block's body as the header declares it, for the exact accounting
    /// of a fetched range (Haskell's `blockFetchSize`). Byron declares none.
    pub(crate) fn body_size(&self) -> Option<u64> {
        self.header.as_ref().map(|h| h.body_size)
    }
}

/// Why the header in `message` cannot be read, and its length, when `message` is a
/// `MsgRollForward` that the ChainSync codec refused. `None` when something else is wrong
/// with the message.
///
/// The codec looks at the envelope of a header first and says less about it than
/// [`WireHeader::read`] does.
pub(crate) fn unreadable_header_in(
    message: &[u8],
    byron_epoch_length: u64,
) -> Option<(usize, Unreadable)> {
    const ROLL_FORWARD: u64 = 2;
    let mut dec = minicbor::Decoder::new(message);
    if dec.array().ok()? != Some(3) || dec.u64().ok()? != ROLL_FORWARD {
        return None;
    }
    let start = dec.position();
    dec.skip().ok()?;
    let header = message.get(start..dec.position())?;
    let why = WireHeader::read(header, byron_epoch_length).err()?;
    Some((header.len(), why))
}

fn byron_facts(kind: u8, header: &[u8], epoch_length: u64) -> Option<HeaderFacts> {
    let fields = dugite_serialization::decode_byron_header(header, kind == 0).ok()?;
    let epoch_length = match epoch_length {
        0 => MAINNET_BYRON_SLOTS_PER_EPOCH,
        n => n,
    };
    // The hash covers `[kind, header]`.
    let mut hashed = Vec::with_capacity(2 + header.len());
    hashed.extend([0x82, kind]);
    hashed.extend_from_slice(header);
    Some(HeaderFacts {
        slot: fields
            .epoch
            .checked_mul(epoch_length)?
            .checked_add(fields.rel_slot)?,
        hash: *blake2b_256(&hashed).as_bytes(),
        prev_hash: *fields.prev_hash.as_bytes(),
        block_no: fields.difficulty,
        byron: true,
        byron_ebb: kind == 0,
    })
}

/// Whether the envelope is of the first era: `[0, ..]`.
fn is_byron(wrapped: &[u8]) -> bool {
    let mut dec = minicbor::Decoder::new(wrapped);
    matches!(dec.array(), Ok(Some(2))) && matches!(dec.u64(), Ok(0))
}

/// The kind of block (0 a boundary block, 1 a main one) and the header in Byron's envelope
/// `[0, [[kind, size], #6.24(header)]]`, and nothing after it.
///
/// ouroboros-consensus 5.5.0.0, `Byron/Node/Serialisation.hs` L244-253, under the
/// `enforceSize "DecodeDisk GenDepPair" 2` of `Storage/Serialisation.hs` L206-211:
///
/// ```haskell
/// decodeDiskDepIx _ccfg = do
///   enforceSize "decodeDiskDepIx ByronBlock" 2
///   CBOR.decodeWord8 >>= \case
///     0 -> SomeSecond . NestedCtxt . CtxtByronBoundary . SizeInBytes <$> CBOR.decodeWord32
///     1 -> SomeSecond . NestedCtxt . CtxtByronRegular . SizeInBytes <$> CBOR.decodeWord32
///     t -> cborError $ DecoderErrorUnknownTag "decodeDiskDepIx ByronBlock" ..
/// ```
///
/// The size is the block's and only a hint: cardano-node does not compare it either. That
/// the header fills its byte string is `fromSerialised`'s check (ouroboros-network 2.1.1.0
/// `Ouroboros/Network/Block.hs` L477-486, `"trailing bytes in CBOR-in-CBOR"`), done here by
/// [`dugite_serialization::decode_byron_header`].
pub(super) fn unwrap_byron_n2n_header(wrapped: &[u8]) -> Option<(u8, &[u8])> {
    let (kind, _, header) = read_byron_envelope(wrapped)?;
    Some((kind, header))
}

/// The size of a Byron block as it comes with its header, for the plan of a fetch
/// (`estimateBlockSize`, ouroboros-consensus 12.0.1 `Byron/Ledger/Serialisation.hs` L117). It
/// is the peer's word: neither the hash nor the signature covers it. `None` for another era.
pub(super) fn byron_block_size(wrapped: &[u8]) -> Option<u32> {
    read_byron_envelope(wrapped).map(|(_, size, _)| size)
}

fn read_byron_envelope(wrapped: &[u8]) -> Option<(u8, u32, &[u8])> {
    let mut dec = minicbor::Decoder::new(wrapped);
    let pair = |dec: &mut minicbor::Decoder<'_>| (dec.array().ok()? == Some(2)).then_some(());
    pair(&mut dec)?;
    if dec.u64().ok()? != 0 {
        return None;
    }
    pair(&mut dec)?;
    pair(&mut dec)?;
    let kind = u8::try_from(dec.u64().ok()?).ok().filter(|k| *k <= 1)?;
    let size = u32::try_from(dec.u64().ok()?).ok()?;
    if dec.tag().ok()? != minicbor::data::Tag::new(24) {
        return None;
    }
    let header = dec.bytes().ok()?;
    (dec.position() == wrapped.len()).then_some((kind, size, header))
}

/// Mainnet Byron epoch length in slots used when `byron_epoch_length == 0`.
/// Matches the mainnet formula `(epoch * 432_000) / 20 = epoch * 21_600`.
const MAINNET_BYRON_SLOTS_PER_EPOCH: u64 = 21_600;

#[cfg(test)]
mod tests {
    use super::*;

    fn wrap(era: u64, header: &[u8]) -> Vec<u8> {
        let mut e = minicbor::Encoder::new(Vec::new());
        e.array(2).unwrap().u64(era).unwrap();
        e.tag(minicbor::data::Tag::new(24)).unwrap();
        e.bytes(header).unwrap();
        e.into_writer()
    }

    /// The header of a real block. There is no real Allegra block here, and Mary's header
    /// has the same form.
    fn header_of(era: &str) -> Vec<u8> {
        let path = format!(
            "{}/../dugite-serialization/tests/test_vectors/{era}.hex",
            env!("CARGO_MANIFEST_DIR")
        );
        let block = hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap();
        let mut d = minicbor::Decoder::new(&block);
        d.array().unwrap();
        d.u64().unwrap();
        d.array().unwrap();
        let start = d.position();
        d.skip().unwrap();
        block[start..d.position()].to_vec()
    }

    /// `unwrapCBORinCBOR` fails with "trailing bytes in CBOR-in-CBOR", so junk in or after
    /// the tag-24 bytes is refused in every era. Otherwise a header would be known by a
    /// hash that covers the junk.
    #[test]
    fn a_header_with_trailing_bytes_is_refused() {
        for (name, era) in [
            ("shelley", 1),
            ("mary", 2),
            ("mary", 3),
            ("alonzo", 4),
            ("babbage", 5),
            ("conway", 6),
        ] {
            let header = header_of(name);
            let exact = wrap(era, &header);
            assert!(WireHeader::read(&exact, 0).is_ok(), "control: {name}");
            for junk in [&[0x00u8][..], &[0xf6], &[0x82, 0x00, 0x00]] {
                let inside = wrap(era, &[&header, junk].concat());
                let after = [&exact, junk].concat();
                for (bytes, at) in [(inside, "inside"), (after, "after")] {
                    let read = WireHeader::read(&bytes, 0);
                    assert!(
                        matches!(&read, Err(e) if e.to_string().contains("DecoderErrorLeftover")),
                        "{name}, {junk:02x?} {at}: {read:?}"
                    );
                }
            }
        }
    }

    /// The codec refuses each of these messages. Only a header at fault is named, by the
    /// reader's own words.
    #[test]
    fn a_header_the_codec_refuses_is_named() {
        use dugite_network::protocol::chainsync::{decode_message, encode_message};
        let message = |header: Vec<u8>| {
            encode_message(
                &dugite_network::protocol::chainsync::ChainSyncMessage::MsgRollForward {
                    header,
                    tip_slot: 1,
                    tip_hash: [1; 32],
                    tip_block_number: 1,
                },
            )
        };
        let header = header_of("babbage");
        let named = |message: &[u8]| {
            assert!(decode_message(message).is_err(), "control: the codec");
            unreadable_header_in(message, 0)
        };

        let old = wrap(0, &header);
        let found = named(&message(old.clone()));
        assert!(
            matches!(found, Some((len, Unreadable::OldByronForm)) if len == old.len()),
            "{found:?}"
        );
        // A byte string without an envelope.
        assert!(named(&message(vec![0x41, 0x00])).is_some());

        // The header is right and the tip is not, or the message ends in it.
        let right = message(wrap(5, &header));
        assert!(decode_message(&right).is_ok(), "control");
        let mut bad_tip = right.clone();
        let tip = 2 + wrap(5, &header).len();
        bad_tip[tip] = 0x00;
        assert!(named(&bad_tip).is_none());
        assert!(named(&right[..tip - 1]).is_none());
        // Another message.
        assert!(named(&[0x82, 0x00, 0x00]).is_none());
    }

    /// `decodeShelleyHeader` refuses the bytes, or `dispatchDecoder` the envelope.
    #[test]
    fn what_is_no_header_is_refused() {
        for era in 1..=7 {
            for junk in [&b"x"[..], b"garbage"] {
                assert!(WireHeader::read(&wrap(era, junk), 0).is_err(), "era {era}");
            }
        }
        assert!(WireHeader::read(&[0xff, 0x00], 0).is_err());
    }
}
