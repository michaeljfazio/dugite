//! What the codecs of LeiosNotify and LeiosFetch have in common.

use dugite_primitives::hash::Hash32;
use dugite_primitives::leios::LeiosPoint;
use dugite_primitives::time::SlotNo;
use minicbor::data::{Tag, Type};
use minicbor::{Decoder, Encoder};

use super::CBOR_TAG_EMBEDDED;

/// The two ends of one mini-protocol, joined without a multiplexer.
#[cfg(test)]
pub(super) fn joined() -> (
    crate::mux::channel::MuxChannel,
    crate::mux::channel::MuxChannel,
) {
    use crate::mux::channel::MuxChannel;
    use crate::Direction::{InitiatorDir, ResponderDir};
    use tokio::sync::mpsc;

    let (client_out, mut from_client) = mpsc::channel(8);
    let (server_out, mut from_server) = mpsc::channel(8);
    let (to_server, server_in) = mpsc::channel(8);
    let (to_client, client_in) = mpsc::channel(8);
    tokio::spawn(async move {
        while let Some((_, _, bytes)) = from_client.recv().await {
            if to_server.send(bytes).await.is_err() {
                break;
            }
        }
    });
    tokio::spawn(async move {
        while let Some((_, _, bytes)) = from_server.recv().await {
            if to_client.send(bytes).await.is_err() {
                break;
            }
        }
    });
    let end =
        |direction, out, inn| MuxChannel::new(0, direction, out, inn, 1 << 20, Default::default());
    (
        end(InitiatorDir, client_out, client_in),
        end(ResponderDir, server_out, server_in),
    )
}

/// An array of `fields` items, of definite or indefinite length (`decodeRecordSum` and
/// `decodeRecordNamed` in cardano-ledger-binary).
pub(super) struct Record {
    fields: u64,
    left: Option<u64>,
}

impl Record {
    pub(super) fn open(dec: &mut Decoder<'_>) -> Result<Self, String> {
        let left = dec.array().map_err(|e| e.to_string())?;
        Ok(Self { fields: 0, left })
    }

    /// The record has `fields` items, all of which are read now.
    pub(super) fn close(mut self, dec: &mut Decoder<'_>, fields: u64) -> Result<(), String> {
        self.fields = fields;
        match self.left {
            Some(n) if n == self.fields => Ok(()),
            Some(n) => Err(format!("a record of {n} items instead of {fields}")),
            None if read_break(dec)? => Ok(()),
            None => Err(format!("a record of more than {fields} items")),
        }
    }
}

/// Whether the array or map of indefinite length ends here. Reads the break if so.
pub(super) fn read_break(dec: &mut Decoder<'_>) -> Result<bool, String> {
    if dec.datatype().map_err(|e| e.to_string())? != Type::Break {
        return Ok(false);
    }
    dec.skip().map_err(|e| e.to_string())?;
    Ok(true)
}

/// A list of 1 to `most` elements, of definite or indefinite length (`decodeListUpTo`).
pub(super) fn read_list<'b, T>(
    dec: &mut Decoder<'b>,
    what: &str,
    most: usize,
    mut element: impl FnMut(&mut Decoder<'b>) -> Result<T, String>,
) -> Result<Vec<T>, String> {
    let declared = dec.array().map_err(|e| e.to_string())?;
    let too_long = || format!("more than {most} {what}");
    if declared.is_some_and(|n| n > most as u64) {
        return Err(too_long());
    }
    // The length is not reserved: the elements may not come.
    let mut elements = Vec::new();
    loop {
        let ended = match declared {
            Some(n) => elements.len() as u64 == n,
            None => read_break(dec)?,
        };
        if ended {
            break;
        }
        if elements.len() == most {
            return Err(too_long());
        }
        elements.push(element(dec)?);
    }
    if elements.is_empty() {
        return Err(format!("no {what}"));
    }
    Ok(elements)
}

/// Nothing follows the message.
pub(super) fn expect_end(dec: &Decoder<'_>) -> Result<(), String> {
    let (read, all) = (dec.position(), dec.input().len());
    if read == all {
        Ok(())
    } else {
        Err(format!("{} bytes after the message", all - read))
    }
}

/// `encodeLeiosPoint`: `[slot, hash]`.
pub(super) fn write_point(enc: &mut Encoder<&mut Vec<u8>>, point: &LeiosPoint) {
    enc.array(2).expect("infallible");
    enc.u64(point.slot.0).expect("infallible");
    enc.bytes(point.hash.as_ref()).expect("infallible");
}

/// `decodeLeiosPoint`.
pub(super) fn read_point(dec: &mut Decoder<'_>) -> Result<LeiosPoint, String> {
    let record = Record::open(dec)?;
    let slot = SlotNo(dec.u64().map_err(|e| e.to_string())?);
    let hash = dec.bytes().map_err(|e| e.to_string())?;
    let hash = <[u8; 32]>::try_from(hash)
        .map_err(|_| format!("a hash of {} bytes instead of 32", hash.len()))?;
    record.close(dec, 2)?;
    Ok(LeiosPoint {
        slot,
        hash: Hash32::from_bytes(hash),
    })
}

/// `#6.24(bytes)`.
pub(super) fn write_embedded(enc: &mut Encoder<&mut Vec<u8>>, bytes: &[u8]) {
    enc.tag(Tag::new(CBOR_TAG_EMBEDDED)).expect("infallible");
    enc.bytes(bytes).expect("infallible");
}

pub(super) fn read_embedded<'b>(dec: &mut Decoder<'b>) -> Result<&'b [u8], String> {
    let tag = dec.tag().map_err(|e| e.to_string())?.as_u64();
    if tag != CBOR_TAG_EMBEDDED {
        return Err(format!("tag {tag} instead of 24"));
    }
    dec.bytes().map_err(|e| e.to_string())
}
