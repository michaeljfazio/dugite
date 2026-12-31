//! Shared CBOR encoding/decoding helpers for Ouroboros wire format.
//!
//! All encoding matches the Haskell cardano-node EncCBOR/DecCBOR instances.
//! - Point = `[]` for Origin, `[slot, hash]` for Specific.
//! - Tip = `[Point, block_number]`.
//!
//! Also provides [`try_decode_cbor_boundary`] for detecting complete CBOR values
//! in byte buffers, used by the multiplexer for message boundary detection.

use minicbor::{Decoder, Encoder};

/// A chain point: either the Origin (genesis) or a specific (slot, block header hash).
///
/// Wire format matches Haskell's `Point` type:
/// - Origin: empty CBOR array `[]`
/// - Specific: two-element CBOR array `[slot, hash_bytes]`
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Point {
    /// The genesis/origin point (before any blocks).
    Origin,
    /// A specific point identified by slot number and 32-byte block header hash.
    Specific(u64, [u8; 32]),
}

/// Encode a [`Point`] as CBOR.
///
/// Origin encodes as an empty array `[]`. Specific encodes as `[slot, hash_bytes]`.
/// Encoding to a `Vec<u8>` is infallible — unwrap is safe here.
pub fn encode_point(enc: &mut Encoder<&mut Vec<u8>>, point: &Point) {
    match point {
        Point::Origin => {
            enc.array(0).expect("infallible");
        }
        Point::Specific(slot, hash) => {
            enc.array(2).expect("infallible");
            enc.u64(*slot).expect("infallible");
            enc.bytes(hash).expect("infallible");
        }
    }
}

/// Decode a [`Point`] from CBOR.
///
/// Expects an array of length 0 (Origin) or 2 (Specific with slot + 32-byte hash).
pub fn decode_point(dec: &mut Decoder<'_>) -> Result<Point, minicbor::decode::Error> {
    let len = dec.array()?;
    match len {
        Some(0) => Ok(Point::Origin),
        Some(2) => {
            let slot = dec.u64()?;
            let hash_bytes = dec.bytes()?;
            if hash_bytes.len() != 32 {
                return Err(minicbor::decode::Error::message(
                    "point hash must be 32 bytes",
                ));
            }
            let mut hash = [0u8; 32];
            hash.copy_from_slice(hash_bytes);
            Ok(Point::Specific(slot, hash))
        }
        _ => Err(minicbor::decode::Error::message(
            "invalid point array length",
        )),
    }
}

/// Encode a chain tip as CBOR: `[[slot, hash], block_number]`, or `[[], 0]` without a block.
///
/// `encodeTip` (ouroboros-network `Block.hs`) writes the point with `encodePoint` and block
/// number 0 for `TipGenesis`. Slot 0 with the zero hash is the origin
/// ([`denotes_origin`](dugite_primitives::block::Point::denotes_origin)); a block at slot 0
/// has a hash.
/// Encoding to a `Vec<u8>` is infallible — unwrap is safe here.
pub fn encode_tip(enc: &mut Encoder<&mut Vec<u8>>, slot: u64, hash: &[u8; 32], block_number: u64) {
    // Outer array: [point, block_number]
    enc.array(2).expect("infallible");
    let at = dugite_primitives::block::Point::Specific(
        dugite_primitives::time::SlotNo(slot),
        dugite_primitives::hash::Hash32::from_bytes(*hash),
    );
    let point = if at.denotes_origin() {
        Point::Origin
    } else {
        Point::Specific(slot, *hash)
    };
    encode_point(enc, &point);
    // Block number follows the point
    enc.u64(block_number).expect("infallible");
}

/// Decode a chain tip from CBOR. Returns `(slot, hash, block_number)`.
///
/// Expects the Haskell `Tip` encoding: `[[slot, hash_bytes], block_number]`, or `[[], 0]` for
/// the origin, which is slot 0 and the zero hash here.
pub fn decode_tip(dec: &mut Decoder<'_>) -> Result<(u64, [u8; 32], u64), minicbor::decode::Error> {
    // Outer array: [point, block_number]
    dec.array()?;
    // Inner point: either [slot, hash] for Specific, or [] for Origin.
    let arr_len = dec.array()?;
    if arr_len == Some(0) {
        // Origin tip — peer is at genesis with no blocks.
        let block_number = dec.u64()?;
        return Ok((0, [0u8; 32], block_number));
    }
    let slot = dec.u64()?;
    let hash_bytes = dec.bytes()?;
    if hash_bytes.len() != 32 {
        return Err(minicbor::decode::Error::message(
            "tip hash must be 32 bytes",
        ));
    }
    let mut hash = [0u8; 32];
    hash.copy_from_slice(hash_bytes);
    let block_number = dec.u64()?;
    Ok((slot, hash, block_number))
}

/// Try to find a complete CBOR value at the start of a byte buffer.
///
/// Returns `Some(consumed_bytes)` if a complete CBOR data item was found starting
/// at position 0, or `None` if the buffer contains an incomplete item (needs more data) or one
/// that is malformed ([`CborBoundary`] tells them apart).
///
/// This is used by MuxChannel for message boundary detection — the multiplexer
/// may deliver partial CBOR across SDU segments, so we need to detect when a
/// complete message has been assembled before dispatching it.
pub fn try_decode_cbor_boundary(data: &[u8]) -> Option<usize> {
    CborBoundary::default().find_end(data)
}

/// Where a walk to the end of the first CBOR value of a growing buffer has got to.
///
/// A message comes in as many SDUs as it takes. [`Self::find_end`] continues after the last
/// item that was complete, so all calls for one message together read it once.
#[derive(Debug)]
pub struct CborBoundary {
    /// What is begun and not at its end, outermost first.
    open: Vec<Open>,
    /// How many containers may be open at once.
    max_depth: usize,
    /// The outermost value has begun.
    started: bool,
    /// The end of the last complete item, or of the last header of a container.
    position: usize,
    /// Why the item at `position` is no CBOR we take, whatever comes after it.
    malformed: Option<String>,
}

/// A container, or a string that comes in chunks, whose end has not been reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Open {
    /// This many items are still to come.
    Items(u64),
    /// Items up to a break.
    UntilBreak,
    /// Definite byte strings up to a break.
    ByteChunks,
    /// Definite text strings up to a break.
    TextChunks,
}

impl Default for CborBoundary {
    fn default() -> Self {
        Self::with_max_depth(MAX_CBOR_DEPTH)
    }
}

impl CborBoundary {
    /// A walk that takes `max_depth` containers one in another.
    pub(crate) fn with_max_depth(max_depth: usize) -> Self {
        Self {
            open: Vec::new(),
            max_depth,
            started: false,
            position: 0,
            malformed: None,
        }
    }

    /// As [`try_decode_cbor_boundary`]. `data` is what it was in the calls before, and maybe
    /// more after it. For another value, start with a new walk.
    pub fn find_end(&mut self, data: &[u8]) -> Option<usize> {
        if self.malformed.is_some() {
            return None;
        }
        let mut dec = Decoder::new(data);
        dec.set_position(self.position);
        match self.walk(&mut dec) {
            Ok(()) => Some(self.position),
            Err(e) => {
                if !e.is_end_of_input() {
                    self.malformed = Some(format!("{e}, in the item at byte {}", self.position));
                }
                None
            }
        }
    }

    /// Why the value never ends, if [`Self::find_end`] has found that it does not.
    pub(crate) fn malformed(&self) -> Option<&str> {
        self.malformed.as_deref()
    }

    /// Walks to the end of the value. After an error the walk is where the item that has it
    /// begins, whether that is not complete yet or malformed.
    fn walk(&mut self, dec: &mut Decoder<'_>) -> Result<(), minicbor::decode::Error> {
        use minicbor::data::Type;

        loop {
            // Close every container that is complete at this position.
            loop {
                match self.open.last() {
                    Some(Open::Items(0)) => {
                        self.open.pop();
                    }
                    Some(Open::UntilBreak | Open::ByteChunks | Open::TextChunks)
                        if dec.datatype()? == Type::Break =>
                    {
                        dec.skip()?;
                        self.open.pop();
                        self.position = dec.position();
                    }
                    _ => break,
                }
            }
            if self.started && self.open.is_empty() {
                return Ok(());
            }
            // A chunk is a definite string of the same kind: `bytes` and `str` take no other.
            if let Some(chunks @ (Open::ByteChunks | Open::TextChunks)) = self.open.last() {
                if *chunks == Open::ByteChunks {
                    dec.bytes()?;
                } else {
                    dec.str()?;
                }
                self.position = dec.position();
                continue;
            }
            // The value about to be read sits at depth `open.len()`.
            if self.open.len() > self.max_depth {
                return Err(minicbor::decode::Error::message(
                    "CBOR nesting depth exceeded maximum (A-004)",
                ));
            }
            let begun = skip_item(dec)?;
            // It was the next item of the enclosing container.
            if let Some(Open::Items(n)) = self.open.last_mut() {
                *n -= 1;
            }
            self.open.extend(begun);
            self.started = true;
            self.position = dec.position();
        }
    }
}

/// Maximum CBOR nesting depth the mux boundary walk accepts, on every channel but that of the
/// handshake.
///
/// The walk runs over a peer-controlled reassembly buffer of up to the ingress limit
/// (23 MB on a BlockFetch channel). Without a bound, a buffer of `0x81` bytes would
/// cost a work-stack frame per byte, 16 to 21 times the buffer: an unauthenticated
/// memory amplification (finding A-004, security audit 2026-05-19, was the stack-overflow
/// form of the same input).
///
/// The bound is safe because nothing legitimate nests anywhere near it at this layer.
/// Transactions, blocks and headers cross the mux as tag-24 embedded CBOR *bytes*
/// (TxSubmission2 `MsgReplyTxs`, ChainSync `MsgRollForward`, BlockFetch `MsgBlock`),
/// so the mux sees an envelope a few levels deep and never the nesting inside. A
/// transaction nested 16,000 levels deep (valid in Haskell, which bounds messages by
/// bytes only: `smallByteLimit` / `largeByteLimit` in
/// `Ouroboros.Network.Protocol.Limits`) is therefore decoded by the typed decoders,
/// which have no depth limit, and not by this walk.
///
/// The typed decoders of the messages may use the native stack for each level, so a higher
/// bound would have to be shown safe for each of them. The handshake has one of its own, see
/// `handshake::MAX_HANDSHAKE_DEPTH`.
pub const MAX_CBOR_DEPTH: usize = 64;

/// Skip one complete CBOR data item, descending into containers.
///
/// This doesn't allocate or interpret values: it just advances the decoder past a
/// complete item, which is exactly what we need for boundary detection. The walk
/// keeps an explicit stack of open containers, so the native stack use is constant,
/// and rejects nesting beyond [`MAX_CBOR_DEPTH`] with an error (which ends the connection
/// if it is met in a message).
pub fn skip_cbor_value(dec: &mut Decoder<'_>) -> Result<(), minicbor::decode::Error> {
    CborBoundary::default().walk(dec)
}

/// Skip one CBOR data item, of a container, a tag or an indefinite string the header only. The
/// result is then what belongs to it.
///
/// Every item is taken that cborg's `decodeTerm` takes (`Codec/CBOR/Term.hs` L126-198): the
/// handshake reads the versions and their data with it. The other protocols have typed
/// decoders, which refuse what does not belong into their messages.
fn skip_item(dec: &mut Decoder<'_>) -> Result<Option<Open>, minicbor::decode::Error> {
    use minicbor::data::Type;

    match dec.datatype()? {
        // Unsigned integers
        Type::U8 | Type::U16 | Type::U32 | Type::U64 => {
            dec.u64()?;
        }
        // Signed integers
        Type::I8 | Type::I16 | Type::I32 | Type::I64 => {
            dec.i64()?;
        }
        Type::Bool => {
            dec.bool()?;
        }
        Type::Null => {
            dec.null()?;
        }
        Type::Bytes => {
            dec.bytes()?;
        }
        Type::String => {
            dec.str()?;
        }
        // Indefinite strings: the header is one byte.
        Type::BytesIndef => {
            dec.set_position(dec.position() + 1);
            return Ok(Some(Open::ByteChunks));
        }
        Type::StringIndef => {
            dec.set_position(dec.position() + 1);
            return Ok(Some(Open::TextChunks));
        }
        // CBOR tags: skip the tag, then exactly one tagged value
        Type::Tag => {
            dec.tag()?;
            return Ok(Some(Open::Items(1)));
        }
        Type::Array => {
            let len = dec.array()?.expect("definite array");
            return Ok(Some(Open::Items(len)));
        }
        Type::ArrayIndef => {
            dec.array()?;
            return Ok(Some(Open::UntilBreak));
        }
        Type::Map => {
            let len = dec.map()?.expect("definite map");
            return Ok(Some(Open::Items(len.saturating_mul(2))));
        }
        Type::MapIndef => {
            dec.map()?;
            return Ok(Some(Open::UntilBreak));
        }
        // Simple values (other than bool/null/undefined)
        Type::Simple => {
            dec.simple()?;
        }
        Type::F32 | Type::F64 => {
            dec.f64()?;
        }
        // `f16` needs a feature of minicbor that is not on. This is no container, so `skip`
        // reads the item and nothing else.
        Type::F16 => {
            dec.skip()?;
        }
        // Negative integers below `i64::MIN`
        Type::Int => {
            dec.int()?;
        }
        Type::Undefined => {
            dec.undefined()?;
        }
        // A break outside an indefinite container is consumed, as before.
        Type::Break => {
            dec.skip()?;
        }
        t => {
            return Err(minicbor::decode::Error::message(format!(
                "unsupported CBOR type: {t:?}"
            )));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn point_origin_roundtrip() {
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        encode_point(&mut enc, &Point::Origin);
        let mut dec = Decoder::new(&buf);
        assert_eq!(decode_point(&mut dec).unwrap(), Point::Origin);
    }

    #[test]
    fn point_specific_roundtrip() {
        let hash = [0xAB; 32];
        let point = Point::Specific(42000, hash);
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        encode_point(&mut enc, &point);
        let mut dec = Decoder::new(&buf);
        assert_eq!(decode_point(&mut dec).unwrap(), point);
    }

    #[test]
    fn tip_roundtrip() {
        let hash = [0xCD; 32];
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        encode_tip(&mut enc, 100, &hash, 50);
        let mut dec = Decoder::new(&buf);
        let (slot, h, bn) = decode_tip(&mut dec).unwrap();
        assert_eq!(slot, 100);
        assert_eq!(h, hash);
        assert_eq!(bn, 50);
    }

    /// The point tells the origin from a block at slot 0 with number 0.
    #[test]
    fn the_tip_without_a_block_is_the_origin() {
        let mut block_0 = vec![0x82, 0x82, 0x00, 0x58, 0x20];
        block_0.extend([0xCD; 32]);
        block_0.push(0x00);
        for (hash, wire) in [([0; 32], vec![0x82, 0x80, 0x00]), ([0xCD; 32], block_0)] {
            let mut buf = Vec::new();
            encode_tip(&mut Encoder::new(&mut buf), 0, &hash, 0);
            assert_eq!(buf, wire);
            assert_eq!(decode_tip(&mut Decoder::new(&wire)).unwrap(), (0, hash, 0));
        }
    }

    #[test]
    fn cbor_boundary_complete_array() {
        // A complete CBOR array [0] = 0x81 0x00
        let complete = vec![0x81, 0x00];
        assert_eq!(try_decode_cbor_boundary(&complete), Some(2));
    }

    #[test]
    fn cbor_boundary_incomplete_array() {
        // Incomplete CBOR array (array of 2 with only 1 element)
        let incomplete = vec![0x82, 0x00];
        assert_eq!(try_decode_cbor_boundary(&incomplete), None);
    }

    /// Items that typed decoders do not take and cborg's `decodeTerm` does.
    const LENIENT: [&[u8]; 7] = [
        // Byte and text strings in chunks, also in none.
        &[0x5f, 0x41, 0x00, 0x58, 0x02, 0xff, 0xff, 0xff],
        &[0x5f, 0xff],
        &[0x7f, 0x61, 0x61, 0x60, 0xff],
        &[0x7f, 0xff],
        // -2^63 - 1 and -2^64
        &[0x3b, 0x80, 0, 0, 0, 0, 0, 0, 0],
        &[0x3b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
        // A half float.
        &[0xf9, 0x3c, 0x00],
    ];

    /// The end is known with the last byte and not before, wherever the item is.
    #[test]
    fn the_walk_takes_what_decode_term_takes() {
        for item in LENIENT {
            for message in [
                item.to_vec(),
                [&[0x82][..], item, &[0x00]].concat(),
                [&[0x9f][..], item, item, &[0xff]].concat(),
                [&[0xa1][..], item, &[0xd8, 0x18], item].concat(),
            ] {
                let mut walk = CborBoundary::default();
                for len in 0..message.len() {
                    assert_eq!(walk.find_end(&message[..len]), None, "{message:02x?} {len}");
                    assert_eq!(walk.malformed, None, "{message:02x?} {len}");
                }
                assert_eq!(walk.find_end(&message), Some(message.len()));
            }
        }
    }

    /// In an indefinite string only definite strings of its own kind, and each text chunk is
    /// UTF-8 by itself (cborg `Codec/CBOR/Read.hs`).
    #[test]
    fn a_chunk_that_is_no_string_of_its_kind_is_malformed() {
        for message in [
            &[0x5f, 0x00][..],
            &[0x5f, 0x61, 0x61],
            &[0x5f, 0x5f, 0x40, 0xff],
            &[0x5f, 0xc2, 0x41, 0x00],
            &[0x7f, 0x41, 0x61],
            &[0x7f, 0x7f, 0x60, 0xff],
            // "é" in two chunks
            &[0x7f, 0x61, 0xc3, 0x61, 0xa9, 0xff],
        ] {
            let mut walk = CborBoundary::default();
            assert_eq!(walk.find_end(message), None);
            assert!(walk.malformed.is_some(), "{message:02x?}");
        }
    }

    /// A pseudo-random CBOR value, or something close to one: every kind of item, containers
    /// in containers, and now and then a byte that belongs to nothing.
    fn random_item(next: &mut impl FnMut(u64) -> u64, depth: u64, out: &mut Vec<u8>) {
        let mut enc = Encoder::new(&mut *out);
        let kinds = if depth == 0 { 9 } else { 14 };
        match next(kinds) {
            0 => enc.u64(next(u64::MAX)).map(|_| ()).unwrap(),
            1 => enc.i64(-1 - next(1 << 40) as i64).map(|_| ()).unwrap(),
            2 => enc.bool(true).map(|_| ()).unwrap(),
            3 => enc.null().map(|_| ()).unwrap(),
            4 => enc.undefined().map(|_| ()).unwrap(),
            5 => enc.f64(1.5).map(|_| ()).unwrap(),
            6 => enc
                .bytes(&vec![0xff; next(300) as usize])
                .map(|_| ())
                .unwrap(),
            7 => enc.str(&"é".repeat(next(20) as usize)).map(|_| ()).unwrap(),
            // A break, a reserved header, text that is not UTF-8, a chunk of the wrong kind.
            8 if next(20) == 0 => {
                let odd: [&[u8]; 4] = [&[0xff], &[0x1c], &[0x61, 0xff], &[0x5f, 0x61, 0x61, 0xff]];
                out.extend_from_slice(odd[next(4) as usize]);
            }
            8 => {
                let rare = LENIENT[next(LENIENT.len() as u64) as usize];
                out.extend_from_slice(rare);
            }
            kind => {
                let (header, items, indefinite) = match (kind, next(5)) {
                    (9, n) => (vec![0x80 | n as u8], n, false),
                    (10, n) => (vec![0xa0 | n as u8], 2 * n, false),
                    (11, n) => (vec![0x9f], n, true),
                    (12, n) => (vec![0xbf], 2 * n, true),
                    _ => (vec![0xd8, 0x18], 1, false),
                };
                out.extend(header);
                for _ in 0..items {
                    random_item(next, depth - 1, out);
                }
                if indefinite {
                    out.push(0xff);
                }
            }
        }
    }

    /// However a value is cut up, the walk that continues finds the same end at the same
    /// moment as one from the start.
    #[test]
    fn a_continued_boundary_walk_agrees_with_one_from_the_start() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |below: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % below
        };
        let (mut ended, mut never) = (0, 0);
        for _ in 0..3_000 {
            let mut data = Vec::new();
            random_item(&mut next, 5, &mut data);
            // What follows belongs to the next message.
            data.extend_from_slice(&[0x01, 0x82]);
            let mut walk = CborBoundary::default();
            let (mut len, mut end) = (0, None);
            while end.is_none() && len < data.len() {
                len = data.len().min(len + next(40) as usize);
                end = walk.find_end(&data[..len]);
                assert_eq!(end, try_decode_cbor_boundary(&data[..len]), "{data:02x?}");
            }
            match end {
                // Asked again, it still knows.
                Some(_) => {
                    assert_eq!(walk.find_end(&data), end);
                    ended += 1;
                }
                None => never += 1,
            }
        }
        assert!(ended > 1_000 && never > 10, "{ended} ended, {never} never");
    }

    /// Each call reads what is new, not what was read before: a count, not a clock. Also when
    /// the walk cannot get on, in an item that is not complete or that is malformed.
    #[test]
    fn a_continued_boundary_walk_reads_each_item_once() {
        // `[_ 0, 0, ..]` and strings of empty chunks, a byte at a time.
        for (open, item) in [(0x9f, 0x00), (0x5f, 0x40), (0x7f, 0x60)] {
            let mut data = vec![open];
            let mut walk = CborBoundary::default();
            for _ in 0..1_000 {
                data.push(item);
                let mut dec = Decoder::new(&data);
                dec.set_position(walk.position);
                let from = dec.position();
                assert!(walk.walk(&mut dec).is_err());
                assert!(dec.position() - from <= 2);
                assert_eq!(walk.position, data.len());
            }
        }
        // A byte string that is not all there, a reserved header, and text that is not UTF-8.
        for (stuck, malformed) in [
            (&[0x5a, 0x00, 0x10, 0x00, 0x00][..], false),
            (&[0x1c][..], true),
            (&[0x62, 0x20, 0xff][..], true),
        ] {
            let mut data = [&[0x82, 0x00][..], stuck].concat();
            let mut walk = CborBoundary::default();
            for _ in 0..3 {
                data.resize(data.len() + 1_000, 0x00);
                assert_eq!(walk.find_end(&data), None);
                assert_eq!(
                    (walk.position, walk.malformed.is_some()),
                    (2, malformed),
                    "{stuck:02x?}"
                );
            }
        }
    }

    #[test]
    fn cbor_boundary_empty() {
        assert_eq!(try_decode_cbor_boundary(&[]), None);
    }

    #[test]
    fn point_origin_wire_format() {
        // Origin should encode as a single byte: 0x80 (empty array)
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        encode_point(&mut enc, &Point::Origin);
        assert_eq!(buf, vec![0x80]);
    }

    #[test]
    fn decode_point_rejects_wrong_hash_length() {
        // Build a point with a 16-byte hash (invalid)
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u64(100).unwrap();
        enc.bytes(&[0xAA; 16]).unwrap();
        let mut dec = Decoder::new(&buf);
        assert!(decode_point(&mut dec).is_err());
    }

    // ── A-004: the mux walk is iterative AND depth-bounded ────────────────────
    //
    // The walk keeps one work-stack frame per open level, so without a bound a
    // peer-controlled buffer of `0x81` bytes costs a multiple of its own size on every
    // walk. Every test runs on a 2 MiB thread.

    /// Run `f` on a thread with a 2 MiB stack.
    fn on_small_stack<F: FnOnce() + Send + 'static>(f: F) {
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(f)
            .expect("spawn")
            .join()
            .expect("the walk must not overflow the stack or panic");
    }

    /// Build a deeply-nested definite-length CBOR array: array(1)[array(1)[...]] to depth D.
    fn build_nested_array(depth: usize) -> Vec<u8> {
        // Each array(1) header is 0x81 (1 byte); leaf value is integer 0 (0x00).
        let mut buf: Vec<u8> = std::iter::repeat_n(0x81u8, depth).collect();
        buf.push(0x00);
        buf
    }

    #[test]
    fn cbor_depth_at_limit_succeeds() {
        let buf = build_nested_array(MAX_CBOR_DEPTH);
        let mut dec = Decoder::new(&buf);
        assert!(skip_cbor_value(&mut dec).is_ok());
        assert_eq!(dec.position(), buf.len());
    }

    #[test]
    fn cbor_depth_one_over_limit_fails() {
        let buf = build_nested_array(MAX_CBOR_DEPTH + 1);
        let mut dec = Decoder::new(&buf);
        assert!(skip_cbor_value(&mut dec).is_err());
        assert_eq!(try_decode_cbor_boundary(&buf), None);
    }

    #[test]
    fn cbor_depth_lattice() {
        for depth in 0..=(MAX_CBOR_DEPTH * 4) {
            let buf = build_nested_array(depth);
            let mut dec = Decoder::new(&buf);
            assert_eq!(
                skip_cbor_value(&mut dec).is_ok(),
                depth <= MAX_CBOR_DEPTH,
                "depth {depth}"
            );
        }
    }

    #[test]
    fn cbor_depth_tag_and_map_nesting_is_bounded() {
        let mut tags: Vec<u8> = std::iter::repeat_n(0xC0u8, MAX_CBOR_DEPTH + 1).collect();
        tags.push(0x00);
        assert!(skip_cbor_value(&mut Decoder::new(&tags)).is_err());
        let mut maps = Vec::new();
        for _ in 0..(MAX_CBOR_DEPTH + 2) {
            maps.extend_from_slice(&[0xa1, 0x00]); // map(1) { 0 => ...
        }
        maps.push(0x00);
        assert!(skip_cbor_value(&mut Decoder::new(&maps)).is_err());
        let mut indef: Vec<u8> = std::iter::repeat_n(0x9fu8, MAX_CBOR_DEPTH + 2).collect();
        indef.extend(std::iter::repeat_n(0xffu8, MAX_CBOR_DEPTH + 2));
        assert!(skip_cbor_value(&mut Decoder::new(&indef)).is_err());
    }

    #[test]
    fn cbor_depth_pathological_inputs_do_not_overflow_the_stack() {
        on_small_stack(|| {
            for byte in [0x81u8, 0xC0, 0x9f, 0xa1] {
                let buf = vec![byte; 1_000_000];
                assert_eq!(try_decode_cbor_boundary(&buf), None);
            }
        });
    }

    /// A buffer of nested-array headers, larger than the BlockFetch ingress limit, must
    /// be refused after a bounded amount of work and memory, not walked into a work
    /// stack as large as the buffer. Memory is measured with a counting allocator in
    /// `tests/mux_walk_allocation.rs`; here the work: the walk reads one header per
    /// level, so it must stop within the first few headers past the depth bound
    /// instead of reading the buffer (a count, not a clock, so CPU load cannot fail it).
    #[test]
    fn cbor_boundary_walk_of_48_mib_of_headers_fails_fast() {
        const LEN: usize = 48 * 1024 * 1024;
        // At most two bytes a level (a map header and its key), for the levels up
        // to one past the bound.
        const BOUND: usize = 2 * (MAX_CBOR_DEPTH + 2);
        for byte in [0x81u8, 0xC0, 0x9f, 0xa1] {
            let buf = vec![byte; LEN];
            assert_eq!(try_decode_cbor_boundary(&buf), None);
            let mut dec = Decoder::new(&buf);
            assert!(skip_cbor_value(&mut dec).is_err(), "byte {byte:#04x}");
            let consumed = dec.position();
            assert!(
                consumed <= BOUND,
                "byte {byte:#04x}: the walk read {consumed} of {LEN} bytes before refusing"
            );
        }
    }

    #[test]
    fn cbor_skip_stops_at_the_end_of_the_first_value() {
        let mut buf = build_nested_array(10);
        let first = buf.len();
        buf.extend_from_slice(&[0x01, 0x02]);
        assert_eq!(try_decode_cbor_boundary(&buf), Some(first));
    }
}
