//! A vote on an endorser block, as LeiosNotify carries it (`encodeLeiosVote`, `decodeLeiosVote`,
//! ouroboros-consensus 12.0.1 `Ouroboros/Consensus/Leios/Types.hs` L275-285), and the body of an
//! endorser block (`deserialiseEndorserBlock` there, `DijkstraEbReferences` in cardano-ledger
//! 12.0.1 `Dijkstra/Block/Endorser.hs`).
//!
//! ```text
//! vote = [ announcing_block : bytes .size 32, seat : uint .size 2, signature : bytes .size 48 ]
//! endorser_block = { + transaction_hash : bytes .size 32 => size : uint .size 4 }
//! ```

use crate::cbor::{encode_array_close, encode_array_header, encode_array_open};
use crate::cbor::{encode_bytes, encode_map_header, encode_uint};
use crate::decode::era_dijkstra::decode_endorsed_transaction;
use crate::decode::header_fields::{read_fixed_bytes, read_header_hash32};
use crate::decode::helpers::{read_hash32, read_word16, read_word32};
use crate::decode::reader::Reader;
use crate::encode::block::{encode_block_certs, encode_dijkstra_transaction_in_block};
use crate::error::SerializationError;
use dugite_primitives::era::Era;
use dugite_primitives::hash::blake2b_256;
use dugite_primitives::leios::{EbReference, EndorserBlock, LeiosVote, MAX_ENDORSER_BLOCK_BYTES};
use dugite_primitives::transaction::Transaction;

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

/// The body of an endorser block that names these transactions, in this order. Its hash is that
/// of these bytes.
pub fn encode_endorser_block(references: &[EbReference]) -> Vec<u8> {
    let mut buf = encode_map_header(references.len());
    for reference in references {
        buf.extend(encode_bytes(reference.tx_hash.as_ref()));
        buf.extend(encode_uint(reference.size.into()));
    }
    buf
}

/// The bytes of a transaction that an endorser block names: as a block has it, with its flag, and
/// not as it came to the mempool (`originalBytes` of a `DijkstraTopTx`, which the decoder of a
/// `MempoolTx` makes with `mkMemoizedEra`; cardano-ledger 12.0.1 `Dijkstra/Tx.hs` L247-266).
pub fn endorsed_transaction(tx: &Transaction) -> Vec<u8> {
    let mut buf = Vec::new();
    encode_dijkstra_transaction_in_block(&mut buf, tx);
    buf
}

/// The transactions that an endorser block names, in order. The whole of `body` is one map, not
/// empty, no key twice, and in any encoding of a map: its hash is that of the bytes as they came.
pub fn decode_endorser_block(body: &[u8]) -> Result<Vec<EbReference>, SerializationError> {
    let refused = |why: String| SerializationError::CborDecode(format!("endorser block: {why}"));
    if body.len() > MAX_ENDORSER_BLOCK_BYTES {
        return Err(refused(format!(
            "{} bytes, at most {MAX_ENDORSER_BLOCK_BYTES} are allowed",
            body.len()
        )));
    }
    let mut r = Reader::for_era(body, Era::Dijkstra);
    let references = r.read_decode_pairs(read_hash32, read_word32)?;
    r.expect_full("endorser block")?;
    // `guardMaxTxsPerBlock` allows 65,535. So many do not fit into the bytes above.
    if references.is_empty() {
        return Err(refused("it names no transaction".into()));
    }
    Ok(references
        .into_iter()
        .map(|(tx_hash, size)| EbReference {
            tx_hash,
            size: size as u32,
        })
        .collect())
}

/// An endorser block and the transactions that it names, decoded. They are the bytes with the
/// hashes and sizes in `body`, in its order (`decodeEndorserBlock`, ouroboros-consensus 12.0.1
/// `Shelley/Leios.hs`; `EbTxHashMismatch` and `EbTxSizeMismatch` of the ledger rule EBLEDGERS).
pub fn decode_endorsed<'a>(
    body: &[u8],
    transactions: impl IntoIterator<Item = &'a [u8]>,
) -> Result<EndorserBlock, SerializationError> {
    let refused = |why: String| SerializationError::CborDecode(format!("endorser block: {why}"));
    let references = decode_endorser_block(body)?;
    let mut decoded = Vec::with_capacity(references.len());
    for tx in transactions {
        let index = decoded.len();
        let named = references.get(index).is_some_and(|reference| {
            tx.len() == reference.size as usize && blake2b_256(tx) == reference.tx_hash
        });
        if !named {
            return Err(refused(format!(
                "transaction {index} is not the one it names"
            )));
        }
        let tx = decode_endorsed_transaction(tx)
            .map_err(|e| refused(format!("transaction {index}: {e}")))?;
        decoded.push(tx);
    }
    if decoded.len() != references.len() {
        let (have, all) = (decoded.len(), references.len());
        return Err(refused(format!("{have} of its {all} transactions")));
    }
    Ok(EndorserBlock {
        hash: blake2b_256(body),
        size: body.len() as u32,
        transactions_size: references.iter().map(|r| u64::from(r.size)).sum(),
        transactions: decoded,
    })
}

/// The stored Dijkstra block `block`, which certifies an endorser block, with the transactions of
/// that one, given as their bytes, in place of its own: it has none. So node-to-client clients get
/// it (`inlineCertifiedEbTxs`, ouroboros-consensus 12.0.1 `MiniProtocol/ChainSync/Server.hs`).
///
/// The header stays as it is, so the body no longer has the hash and the size in it.
pub fn inline_endorsed<'a>(
    block: &[u8],
    transactions: impl ExactSizeIterator<Item = &'a [u8]>,
) -> Result<Vec<u8>, SerializationError> {
    const DIJKSTRA: [u8; 2] = [0x82, 0x08];
    let inner = block.strip_prefix(&DIJKSTRA).ok_or_else(|| {
        SerializationError::CborDecode("only a Dijkstra block certifies an endorser block".into())
    })?;
    let parts = crate::split_block(inner)?;
    let count = transactions.len();
    let mut buf = DIJKSTRA.to_vec();
    buf.extend(encode_array_header(2));
    buf.extend_from_slice(&inner[parts.header_span]);
    buf.extend(encode_array_header(3));
    buf.extend(encode_array_open(count));
    transactions.for_each(|tx| buf.extend_from_slice(tx));
    encode_array_close(&mut buf, count);
    encode_block_certs(&mut buf, &parts.certs);
    Ok(buf)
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

    /// Three endorser blocks that cardano-node 12.0.1 forged and certified on a local network,
    /// with the transactions as its database holds them.
    #[test]
    fn endorser_blocks_of_cardano_node_decode_and_encode() {
        let folder = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/leios");
        for (slot, hash, count) in [
            (
                40,
                "c3dac3c6ca174913a9e5c2f53a72256c62ae1e7913aa2906016e14c1d30a14e8",
                11,
            ),
            (
                64,
                "734031fea3acd54625d9c889d98b3c43dc12c58bfa92ec15b71996d216650d43",
                79,
            ),
            (
                71,
                "590710945c9fb874257e92bc9bbefa8ff9b6eaebe27dc470e6716ea652cc8d38",
                66,
            ),
        ] {
            let read = |what: &str| std::fs::read(format!("{folder}/{slot}.{what}")).unwrap();
            let (body, txs) = (read("body"), read("txs"));
            assert_eq!(blake2b_256(&body).to_hex(), hash);
            let references = decode_endorser_block(&body).unwrap();
            assert_eq!(references.len(), count, "{slot}");
            assert_eq!(encode_endorser_block(&references), body, "{slot}");
            let mut rest = &txs[..];
            let mut each = Vec::new();
            for reference in references {
                let (tx, after) = rest.split_at(reference.size as usize);
                assert_eq!(blake2b_256(tx), reference.tx_hash);
                each.push(tx);
                rest = after;
            }
            assert!(rest.is_empty(), "{slot}");

            let decoded = decode_endorsed(&body, each.iter().copied()).unwrap();
            assert_eq!(
                (decoded.hash.to_hex(), decoded.size),
                (hash.into(), body.len() as u32)
            );
            assert_eq!(decoded.transactions_size, txs.len() as u64);
            for (tx, bytes) in decoded.transactions.iter().zip(&each) {
                // In the block's form: `[body, witnesses, auxiliary data, is valid]`.
                let body = tx.raw_body_cbor.as_deref().unwrap();
                assert!(bytes[1..].starts_with(body) && bytes.ends_with(&[0xf6, 0xf5]));
                assert_eq!(tx.hash, blake2b_256(body));
                assert!(tx.is_valid && tx.era == Era::Dijkstra);
            }
            let refused = |txs: &[&[u8]]| {
                let refused = decode_endorsed(&body, txs.iter().copied());
                refused.expect_err("refused").to_string()
            };
            assert!(refused(&each[1..]).contains("transaction 0 is not the one"));
            assert!(refused(&each[..count - 1]).contains(&format!("of its {count}")));
            let mut swapped = each.clone();
            swapped.swap(0, 1);
            assert!(refused(&swapped).contains("transaction 0 is not the one"));
            each.push(each[0]);
            assert!(refused(&each).contains(&format!("transaction {count} is not the one")));
        }
    }

    #[test]
    fn an_endorser_block_is_a_map_without_repeats() {
        let key = |n: u8| format!("5820{}", hex::encode([n; 32]));
        let decode = |parts: &[&str]| {
            let decoded = decode_endorser_block(&hex::decode(parts.concat()).unwrap());
            Some(Vec::from_iter(
                decoded
                    .ok()?
                    .iter()
                    .map(|r| (r.tx_hash.as_bytes()[0], r.size)),
            ))
        };
        let (one, two) = (key(1), key(2));
        // In the order they are written, which is not that of the hashes.
        let both = Some(vec![(2, 5), (1, 300)]);
        assert_eq!(decode(&["a2", &two, "05", &one, "19012c"]), both);
        assert_eq!(
            decode(&["bf", &two, "1805", &one, "1a0000012c", "ff"]),
            both
        );
        assert_eq!(decode(&["b801", &one, "00"]), Some(vec![(1, 0)]));
        assert_eq!(
            decode(&["a1", &one, "1affffffff"]),
            Some(vec![(1, u32::MAX)])
        );

        for refused in [
            vec!["a0"],
            vec!["bfff"],
            vec!["a2", &one, "05", &one, "05"],
            vec!["bf", &one, "05", &one, "06", "ff"],
            vec!["a1", &one, "05", "00"],
            vec!["a2", &one, "05"],
            vec!["bf", &one, "05"],
            vec!["a1", &one, "1b0000000100000000"],
            vec!["a1", &one, "20"],
            vec!["a1", "581f", &one[4..66], "05"],
            vec!["a1", "5f", &one, "ff", "05"],
            vec!["81", &one],
            vec!["bb00000000ffffffff", &one, "05"],
        ] {
            assert_eq!(decode(&refused), None, "{refused:?}");
        }
    }

    /// The length of the bytes counts, not that of the canonical encoding.
    #[test]
    fn an_endorser_block_has_at_most_600_000_bytes() {
        let body = |bytes: usize| {
            // 3 bytes of the map, 34 of a hash; the first sizes are padded to 5 bytes.
            let count = (bytes - 3) / 35;
            let mut padding = (bytes - 3) % 35;
            let mut body = encode_map_header(count);
            assert_eq!(body.len(), 3);
            for n in 0..count as u32 {
                let mut hash = [0; 32];
                hash[..4].copy_from_slice(&n.to_be_bytes());
                body.extend(encode_bytes(&hash));
                match padding.min(4) {
                    4 => body.extend([0x1a, 0, 0, 0, 7]),
                    2 | 3 => body.extend([0x19, 0, 7]),
                    1 => body.extend([0x18, 7]),
                    _ => body.push(7),
                }
                padding -= match padding.min(4) {
                    3 => 2,
                    p => p,
                };
            }
            assert_eq!(body.len(), bytes, "control");
            body
        };
        let decoded = decode_endorser_block(&body(600_000)).unwrap();
        assert_eq!(decoded.len(), 17_142);
        assert!(decode_endorser_block(&body(600_001)).is_err());
    }
}
