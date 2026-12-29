//! A vote on an endorser block, as LeiosNotify carries it (`encodeLeiosVote`, `decodeLeiosVote`,
//! ouroboros-consensus 12.0.1 `Ouroboros/Consensus/Leios/Types.hs` L275-285).
//!
//! ```text
//! vote = [ announcing_block : bytes .size 32, seat : uint .size 2, signature : bytes .size 48 ]
//! ```

use crate::cbor::{encode_array_header, encode_bytes, encode_uint};
use crate::decode::header_fields::{read_fixed_bytes, read_header_hash32};
use crate::decode::helpers::read_word16;
use crate::decode::reader::Reader;
use crate::error::SerializationError;
use dugite_primitives::leios::LeiosVote;

pub fn encode_leios_vote(vote: &LeiosVote) -> Vec<u8> {
    let mut buf = encode_array_header(3);
    buf.extend(encode_bytes(vote.announcing_block.as_ref()));
    buf.extend(encode_uint(vote.seat.into()));
    buf.extend(encode_bytes(&vote.signature));
    buf
}

/// The whole of `cbor` is one vote. Its signature is a point of the curve; whether it is in the
/// subgroup and signs anything, `dugite_crypto::leios::verify_vote` tells.
pub fn decode_leios_vote(cbor: &[u8]) -> Result<LeiosVote, SerializationError> {
    let mut r = Reader::new(cbor);
    let indef = r.read_record_header("Leios vote", 3)?;
    let announcing_block = read_header_hash32(&mut r)?;
    let seat = read_word16(&mut r)?;
    let bytes = read_fixed_bytes(&mut r, 48, "the signature of a Leios vote")?;
    let signature = <[u8; 48]>::try_from(bytes).expect("48 bytes");
    blst::min_sig::Signature::uncompress(&signature).map_err(|e| {
        SerializationError::CborDecode(format!("the signature of a Leios vote: {e:?}"))
    })?;
    r.close_record(indef)?;
    r.expect_full("Leios vote")?;
    Ok(LeiosVote {
        announcing_block,
        seat: seat as u16,
        signature,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_primitives::hash::Hash32;

    /// The signature of cardano-ledger's `golden/LeiosCertPV12.cbor`.
    const SIGNATURE: &str = "b71cece5f014c266b1224e32c4489e8a4c04d893a59b76b36f540b7e1f8c579d\
                             7448feef86e5507a4d68716b5ca44cbb";

    fn vote(seat: u16) -> LeiosVote {
        LeiosVote {
            announcing_block: Hash32::from_bytes([0x11; 32]),
            seat,
            signature: hex::decode(SIGNATURE).unwrap().try_into().unwrap(),
        }
    }

    fn cbor(head: &str, hash: &str, seat: &str, signature: &str, tail: &str) -> Vec<u8> {
        hex::decode([head, hash, seat, signature, tail].concat()).unwrap()
    }

    #[test]
    fn a_vote_is_an_array_of_three() {
        let hash = format!("5820{}", "11".repeat(32));
        let signature = format!("5830{SIGNATURE}");
        for (seat, encoded) in [
            (0, "00"),
            (24, "1818"),
            (256, "190100"),
            (u16::MAX, "19ffff"),
        ] {
            let bytes = cbor("83", &hash, encoded, &signature, "");
            assert_eq!(encode_leios_vote(&vote(seat)), bytes);
            assert_eq!(decode_leios_vote(&bytes).unwrap(), vote(seat));
        }
        let accepted = |head: &str, hash: &str, seat: &str, signature: &str, tail: &str| {
            decode_leios_vote(&cbor(head, hash, seat, signature, tail)).is_ok()
        };
        assert!(accepted("9f", &hash, "00", &signature, "ff"));
        assert!(accepted("83", &hash, "1a0000ffff", &signature, ""));
        // The point at infinity is one of the curve. No signature check passes it.
        let infinity = format!("5830c0{}", "00".repeat(47));
        assert!(accepted("83", &hash, "00", &infinity, ""));

        assert!(!accepted("83", &hash, "00", &signature, "00"));
        assert!(!accepted("9f", &hash, "00", &signature, ""));
        assert!(!accepted("9f", &hash, "00", &signature, "00ff"));
        assert!(!accepted("82", &hash, "00", &signature, ""));
        assert!(!accepted("84", &hash, "00", &signature, "00"));
        assert!(!accepted("83", &hash, "1a00010000", &signature, ""));
        assert!(!accepted("83", &hash, "20", &signature, ""));
        let short = format!("581f{}", "11".repeat(31));
        assert!(!accepted("83", &short, "00", &signature, ""));
        for bytes in [
            format!("582f{}", &SIGNATURE[..94]),
            format!("5831{SIGNATURE}00"),
            format!("5f5830{SIGNATURE}ff"),
            format!("5830{}", "ff".repeat(48)),
        ] {
            assert!(!accepted("83", &hash, "00", &bytes, ""), "{bytes}");
        }
    }
}
