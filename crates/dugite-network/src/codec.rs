//! Shared CBOR encoding/decoding helpers for Ouroboros wire format.
//!
//! All encoding matches the Haskell cardano-node EncCBOR/DecCBOR instances.
//! - Point = `[]` for Origin, `[slot, hash]` for Specific.
//! - Tip = `[[slot, hash], block_number]`.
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

/// Encode a chain tip as CBOR: `[[slot, hash], block_number]`.
///
/// Matches the Haskell `Tip` encoding where the point is nested as a sub-array.
/// Encoding to a `Vec<u8>` is infallible — unwrap is safe here.
pub fn encode_tip(enc: &mut Encoder<&mut Vec<u8>>, slot: u64, hash: &[u8; 32], block_number: u64) {
    // Outer array: [point, block_number]
    enc.array(2).expect("infallible");
    // Inner point array: [slot, hash]
    enc.array(2).expect("infallible");
    enc.u64(slot).expect("infallible");
    enc.bytes(hash).expect("infallible");
    // Block number follows the point
    enc.u64(block_number).expect("infallible");
}

/// Decode a chain tip from CBOR. Returns `(slot, hash, block_number)`.
///
/// Expects the Haskell `Tip` encoding: `[[slot, hash_bytes], block_number]`.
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

/// Skip one complete CBOR data item, descending into containers.
///
/// This doesn't allocate or interpret values — it just advances the decoder
/// past a complete item, which is exactly what we need for boundary detection.
///
/// There is no nesting limit: the walk keeps its own heap-allocated stack of
/// open containers, so the native stack use is constant and the memory use is
/// bounded by the input length. Finding A-004 (security audit 2026-05-19) was a
/// native-stack overflow from a deeply nested mux frame; the explicit stack
/// removes that without rejecting what Haskell accepts. The Haskell mini-protocol
/// codecs bound a message by bytes only (`smallByteLimit`/`largeByteLimit` in
/// `Ouroboros.Network.Protocol.Limits`) and never by CBOR depth, and cborg's
/// decoder has no depth limit, so a depth cap here would stall a peer's valid
/// `MsgReplyTxs` or `MsgRollForward` carrying a deeply nested transaction.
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

    // ── A-004: CBOR nesting must never overflow the stack ─────────────────────
    //
    // The recursion guard of audit finding A-004 used to be a depth cap of 64,
    // which stalled the mux on valid messages Haskell accepts (a transaction's
    // metadata may be thousands of levels deep; only its byte size is bounded).
    // The stack safety now comes from the explicit work stack. Every test below
    // runs on a 2 MiB thread, the size of a test or tokio-worker stack, and
    // goes far past the depth at which the recursive walk overflowed it.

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
    fn cbor_depth_has_no_limit_and_is_stack_safe() {
        on_small_stack(|| {
            for depth in [0usize, 63, 64, 65, 1024, 16_057, 100_000, 1_000_000] {
                let buf = build_nested_array(depth);
                let mut dec = Decoder::new(&buf);
                assert!(skip_cbor_value(&mut dec).is_ok(), "depth {depth}");
                assert_eq!(dec.position(), buf.len(), "depth {depth}");
                assert_eq!(try_decode_cbor_boundary(&buf), Some(buf.len()));
            }
        });
    }

    #[test]
    fn cbor_depth_truncated_deep_value_is_incomplete_not_a_panic() {
        on_small_stack(|| {
            let mut buf = build_nested_array(100_000);
            buf.pop(); // drop the leaf: the message is not complete yet
            assert_eq!(try_decode_cbor_boundary(&buf), None);
        });
    }

    #[test]
    fn cbor_depth_tag_nesting_is_stack_safe() {
        on_small_stack(|| {
            let mut buf: Vec<u8> = std::iter::repeat_n(0xC0u8, 100_000).collect();
            buf.push(0x00); // leaf integer
            let mut dec = Decoder::new(&buf);
            assert!(skip_cbor_value(&mut dec).is_ok());
            assert_eq!(dec.position(), buf.len());
        });
    }

    #[test]
    fn cbor_depth_map_nesting_is_stack_safe() {
        on_small_stack(|| {
            // map(1){ 0 => map(1){ 0 => ... } }
            let mut buf = Vec::new();
            for _ in 0..100_000 {
                buf.push(0xa1); // map(1)
                buf.push(0x00); // key: integer 0
            }
            buf.push(0x00); // leaf value at deepest level
            let mut dec = Decoder::new(&buf);
            assert!(skip_cbor_value(&mut dec).is_ok());
            assert_eq!(dec.position(), buf.len());
        });
    }

    #[test]
    fn cbor_depth_indefinite_nesting_is_stack_safe() {
        on_small_stack(|| {
            // 0x9f ... 0xff nested 100k deep.
            let depth = 100_000;
            let mut buf: Vec<u8> = std::iter::repeat_n(0x9fu8, depth).collect();
            buf.extend(std::iter::repeat_n(0xffu8, depth));
            let mut dec = Decoder::new(&buf);
            assert!(skip_cbor_value(&mut dec).is_ok());
            assert_eq!(dec.position(), buf.len());
        });
    }

    #[test]
    fn cbor_skip_stops_at_the_end_of_the_first_value() {
        let mut buf = build_nested_array(10);
        let first = buf.len();
        buf.extend_from_slice(&[0x01, 0x02]);
        assert_eq!(try_decode_cbor_boundary(&buf), Some(first));
    }
}
