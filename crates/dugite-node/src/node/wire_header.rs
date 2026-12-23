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
    /// The length of the header without its envelope. 0 for Byron.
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
        if let Some((kind, header)) = unwrap_byron_n2n_header(wrapped) {
            let facts = byron_facts(kind, header, byron_epoch_length).ok_or(Unreadable::Byron)?;
            return Ok(Self {
                facts,
                era: Era::Byron,
                size: 0,
                header: None,
            });
        }
        let (index, inner) = dugite_serialization::unwrap_wire_header(wrapped)?;
        if index == 0 {
            return Err(Unreadable::OldByronForm);
        }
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
            size: inner.len() as u64,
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

fn byron_facts(kind: u8, header: &[u8], epoch_length: u64) -> Option<HeaderFacts> {
    let (slot, block_no) = decode_byron_header_slot_difficulty(header, kind, epoch_length)?;
    // The hash covers `[kind, header]`.
    let mut hashed = Vec::with_capacity(2 + header.len());
    hashed.extend([0x82, kind]);
    hashed.extend_from_slice(header);
    Some(HeaderFacts {
        slot,
        hash: *blake2b_256(&hashed).as_bytes(),
        prev_hash: byron_header_prev_hash(header)?,
        block_no,
        byron: true,
        byron_ebb: kind == 0,
    })
}

/// `prev_hash` of a Byron header: field 1 of `[magic, prev_hash, ...]`.
fn byron_header_prev_hash(byron_header: &[u8]) -> Option<[u8; 32]> {
    let mut dec = minicbor::Decoder::new(byron_header);
    dec.array().ok()?;
    dec.u64().ok()?; // protocol magic
    dec.bytes().ok()?.try_into().ok()
}

/// Unwrap a Byron N2N header from its HFC + `ABoundaryOrRegular` wrappers.
///
/// The Byron N2N wire form sent by `cardano-node` is:
///
/// ```text
///   array(2)
///     uint(0)                                 // HFC era index for Byron
///     array(2)
///       array(2) [ uint(isEbb), uint(size) ]  // ABoundaryOrRegular tag + ann. size
///       tag(24)(bytes(byron_header_cbor))
/// ```
///
/// Returns `Some((isEbb, byron_header_bytes))` on success.  Both EBB
/// (`isEbb == 0`) and main-block (`isEbb == 1`) headers are accepted.
pub(super) fn unwrap_byron_n2n_header(header_cbor: &[u8]) -> Option<(u8, &[u8])> {
    use minicbor::Decoder;
    let mut dec = Decoder::new(header_cbor);

    // Outer: array(2) [era_id=0, payload]
    if dec.array().ok()? != Some(2) {
        return None;
    }
    // era_id must be uint(0) (Byron). Reject any other type so we never
    // mistake a Shelley+ wrap for a Byron one.
    if !matches!(
        dec.datatype().ok()?,
        minicbor::data::Type::U8
            | minicbor::data::Type::U16
            | minicbor::data::Type::U32
            | minicbor::data::Type::U64
    ) {
        return None;
    }
    let era_id = dec.u64().ok()?;
    if era_id != 0 {
        return None;
    }

    // Payload: array(2) [ [isEbb, size], tag24(bytes(...)) ]
    if dec.array().ok()? != Some(2) {
        return None;
    }
    // [isEbb, size]
    if dec.array().ok()? != Some(2) {
        return None;
    }
    let is_ebb_u64 = dec.u64().ok()?;
    if is_ebb_u64 > 1 {
        return None;
    }
    let _size = dec.u64().ok()?; // annotation-size hint; not load-bearing
                                 // tag24(bytes(byron_header_cbor))
    let tag = dec.tag().ok()?;
    if tag != minicbor::data::Tag::new(24) {
        return None;
    }
    let inner = dec.bytes().ok()?;
    Some((is_ebb_u64 as u8, inner))
}

/// Slot and number (`difficulty`) of a raw Byron header.
///
/// `byron_header_cbor` is the array(5) header
/// `[protocol_magic, prev_hash, body_proof, consensus_data, extra_data]`
/// extracted from the Byron HFC + `ABoundaryOrRegular` wrappers.
///
/// * EBB (`is_ebb == 0`): `consensus_data = [uint(epoch), array(1)[difficulty]]`
///   (matching Haskell `ABoundaryConsensusData`), slot = `epoch * epoch_length`.
/// * Main block (`is_ebb == 1`):
///   `consensus_data = [array(2)[epoch, rel_slot], issuer, array(1)[difficulty], block_sig]`,
///   slot = `epoch * epoch_length + rel_slot`.
///
/// `byron_epoch_length == 0` selects the mainnet formula
/// (`epoch * 21_600 + rel_slot`, derived from `(epoch * 432_000) / 20`).
fn decode_byron_header_slot_difficulty(
    byron_header_cbor: &[u8],
    is_ebb: u8,
    byron_epoch_length: u64,
) -> Option<(u64, u64)> {
    use minicbor::Decoder;

    let mut dec = Decoder::new(byron_header_cbor);
    // header = array(5) [protocol_magic, prev_hash, body_proof, consensus_data, extra_data]
    if dec.array().ok()? != Some(5) {
        return None;
    }
    let _protocol_magic = dec.u64().ok()?;
    dec.skip().ok()?; // prev_hash
    dec.skip().ok()?; // body_proof

    // consensus_data
    let (epoch, rel_slot, difficulty) = match is_ebb {
        0 => {
            // EBB: consensus_data = [uint(epoch), array(1)[difficulty]]
            if dec.array().ok()? != Some(2) {
                return None;
            }
            let epoch = dec.u64().ok()?;
            if dec.array().ok()? != Some(1) {
                return None;
            }
            let difficulty = dec.u64().ok()?;
            (epoch, 0u64, difficulty)
        }
        1 => {
            // Main: consensus_data =
            //   [array(2)[epoch, rel_slot], issuer, array(1)[difficulty], block_sig]
            if dec.array().ok()? != Some(4) {
                return None;
            }
            if dec.array().ok()? != Some(2) {
                return None;
            }
            let epoch = dec.u64().ok()?;
            let rel_slot = dec.u64().ok()?;
            dec.skip().ok()?; // issuer
            if dec.array().ok()? != Some(1) {
                return None;
            }
            let difficulty = dec.u64().ok()?;
            (epoch, rel_slot, difficulty)
        }
        _ => return None,
    };

    let slot = if byron_epoch_length > 0 {
        epoch
            .checked_mul(byron_epoch_length)?
            .checked_add(rel_slot)?
    } else {
        epoch
            .checked_mul(MAINNET_BYRON_SLOTS_PER_EPOCH)?
            .checked_add(rel_slot)?
    };
    Some((slot, difficulty))
}

/// Mainnet Byron epoch length in slots used when `byron_epoch_length == 0`.
/// Matches the mainnet formula `(epoch * 432_000) / 20 = epoch * 21_600`.
const MAINNET_BYRON_SLOTS_PER_EPOCH: u64 = 21_600;
