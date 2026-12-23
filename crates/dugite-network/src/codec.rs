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
/// at position 0, or `None` if the buffer contains an incomplete item (needs more data).
///
/// This is used by MuxChannel for message boundary detection — the multiplexer
/// may deliver partial CBOR across SDU segments, so we need to detect when a
/// complete message has been assembled before dispatching it.
pub fn try_decode_cbor_boundary(data: &[u8]) -> Option<usize> {
    if data.is_empty() {
        return None;
    }
    let mut dec = Decoder::new(data);
    match skip_cbor_value(&mut dec) {
        Ok(()) => Some(dec.position()),
        Err(_) => None,
    }
}

/// Maximum CBOR nesting depth the mux boundary walk accepts.
///
/// The walk runs over a peer-controlled reassembly buffer of up to the ingress limit
/// (48 MiB on a BlockFetch channel) and is repeated whenever another chunk arrives.
/// Without a bound, a buffer of `0x81` bytes would cost a work-stack frame per byte,
/// 16 to 21 times the buffer, on every walk: an unauthenticated memory and CPU
/// amplification (finding A-004, security audit 2026-05-19, was the stack-overflow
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
pub const MAX_CBOR_DEPTH: usize = 64;

/// Skip one complete CBOR data item, descending into containers.
///
/// This doesn't allocate or interpret values: it just advances the decoder past a
/// complete item, which is exactly what we need for boundary detection. The walk
/// keeps an explicit stack of open containers, so the native stack use is constant,
/// and rejects nesting beyond [`MAX_CBOR_DEPTH`] with an error (which the mux treats
/// as "no complete message yet", and the ingress limit then ends the connection).
pub fn skip_cbor_value(dec: &mut Decoder<'_>) -> Result<(), minicbor::decode::Error> {
    use minicbor::data::Type;

    /// An open container: remaining item count, or `None` for indefinite.
    struct Open(Option<u64>);

    let mut stack: Vec<Open> = Vec::new();
    let mut started = false;
    loop {
        // Close every container that is complete at this position.
        loop {
            match stack.last() {
                Some(Open(Some(0))) => {
                    stack.pop();
                }
                Some(Open(None)) if dec.datatype()? == Type::Break => {
                    dec.skip()?;
                    stack.pop();
                }
                _ => break,
            }
        }
        if started && stack.is_empty() {
            return Ok(());
        }
        started = true;
        // The value about to be read sits at depth `stack.len()`.
        if stack.len() > MAX_CBOR_DEPTH {
            return Err(minicbor::decode::Error::message(
                "CBOR nesting depth exceeded maximum (A-004)",
            ));
        }
        // This value is the next item of the enclosing container.
        if let Some(Open(Some(n))) = stack.last_mut() {
            *n -= 1;
        }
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
            // Byte strings (definite and indefinite length)
            Type::Bytes | Type::BytesIndef => {
                dec.bytes()?;
            }
            // Text strings (definite and indefinite length)
            Type::String | Type::StringIndef => {
                dec.str()?;
            }
            // CBOR tags: skip the tag, then exactly one tagged value
            Type::Tag => {
                dec.tag()?;
                stack.push(Open(Some(1)));
            }
            Type::Array => {
                let len = dec.array()?.expect("definite array");
                stack.push(Open(Some(len)));
            }
            Type::ArrayIndef => {
                dec.array()?; // consume the indefinite-length header
                stack.push(Open(None));
            }
            Type::Map => {
                let len = dec.map()?.expect("definite map");
                stack.push(Open(Some(len.saturating_mul(2))));
            }
            Type::MapIndef => {
                dec.map()?; // consume the indefinite-length header
                stack.push(Open(None));
            }
            // Simple values (other than bool/null/undefined)
            Type::Simple => {
                dec.simple()?;
            }
            // Floating point numbers (minicbor 0.25: F16, F32, F64)
            Type::F16 | Type::F32 | Type::F64 => {
                dec.f64()?;
            }
            // Large integers that span multiple CBOR bytes
            Type::Int => {
                dec.i64()?;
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
    }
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

    /// A buffer at the BlockFetch ingress limit (48 MiB) of nested-array headers must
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
