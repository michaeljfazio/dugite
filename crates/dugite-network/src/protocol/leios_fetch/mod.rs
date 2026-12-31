//! LeiosFetch, mini-protocol 19 from NodeToNodeV_16: the bodies of endorser blocks, and their
//! transactions.
//!
//! ```text
//! StIdle ──MsgLeiosBlockRequest──► StBlock ──MsgLeiosBlock──► StIdle
//! StIdle ──MsgLeiosBlockTxsRequest──► StBlockTxs ──MsgLeiosBlockTxs──► StIdle
//! StIdle ──MsgDone──► StDone
//! ```
//!
//! ```text
//! MsgDone = [0]
//! MsgLeiosBlockRequest = [1, point]                MsgLeiosBlock = [2, #6.24(bytes)]
//! MsgLeiosBlockTxsRequest = [3, point, bitmap]     MsgLeiosBlockTxs = [4, [+ #6.24(bytes)]]
//! bitmap = { + uint .size 2 => bytes .size 8 }
//! ```
//!
//! A server has no message for what it does not have: it ends the connection of a client that
//! asks for that. So a client asks only for what this peer has offered.
//!
//! ouroboros-consensus 12.0.1 `MiniProtocol/LeiosFetch/Type.hs`, `leiosfetch/messages.cddl`.

pub mod client;
pub mod server;

#[cfg(test)]
mod run_tests;

use std::collections::BTreeMap;

use dugite_primitives::leios::LeiosPoint;
use minicbor::{Decoder, Encoder};

use super::leios::{
    expect_end, read_break, read_embedded, read_list, read_point, write_embedded, write_point,
    Record,
};

/// `maxTxsPerEndorserBlock`: more references do not fit into a body of 600,000 bytes.
pub const MAX_TRANSACTIONS: usize = 17_142;

/// How many transactions one entry of the bitmap covers.
const CHUNK: usize = 64;

/// The bitmap has whole entries up to the one with the last transaction.
const CHUNKS: usize = MAX_TRANSACTIONS.div_ceil(CHUNK);

/// How many requests a client may have open.
pub const MAX_OPEN_REQUESTS: usize = 150;

/// The longest messages in StBlock and StBlockTxs (`byteLimitsLeiosFetch`).
pub const BLOCK_BYTE_LIMIT: usize = 600_010;
pub const TRANSACTIONS_BYTE_LIMIT: usize = 550_000;

/// `maxRequestedBytesSizePerPeer`: what may be requested of one peer and not have come. Haskell
/// allows 60 MB for a big ledger peer; here every peer has this. It is also what bounds the
/// requests to all peers, by the number of peers that we use. A limit for all of them together
/// could be used up by a few that do not answer, at the cost of the others (`peerBudget`).
pub const PEER_BYTES: u64 = 5_000_000;

/// Which transactions of an endorser block a request names, by their places in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bitmap(BTreeMap<u16, u64>);

impl Bitmap {
    /// `None` if there is no index, or one that no endorser block has.
    pub fn new(indices: impl IntoIterator<Item = usize>) -> Option<Self> {
        let mut chunks = BTreeMap::new();
        for index in indices {
            if index >= MAX_TRANSACTIONS {
                return None;
            }
            // The first transaction of a chunk is the highest bit.
            *chunks.entry((index / CHUNK) as u16).or_insert(0) |= 1 << (CHUNK - 1 - index % CHUNK);
        }
        (!chunks.is_empty()).then_some(Self(chunks))
    }

    /// The indices, ascending.
    pub fn indices(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().flat_map(|(&chunk, &bits)| {
            (0..CHUNK)
                .filter(move |place| bits >> (CHUNK - 1 - place) & 1 == 1)
                .map(move |place| usize::from(chunk) * CHUNK + place)
        })
    }

    /// How many transactions it names.
    pub fn count(&self) -> usize {
        self.0.values().map(|bits| bits.count_ones() as usize).sum()
    }

    /// `SparseBitmap.encodeCbor`: a map of indefinite length.
    fn write(&self, enc: &mut Encoder<&mut Vec<u8>>) {
        enc.begin_map().expect("infallible");
        for (&chunk, bits) in &self.0 {
            enc.u16(chunk).expect("infallible");
            enc.bytes(&bits.to_be_bytes()).expect("infallible");
        }
        enc.end().expect("infallible");
    }

    /// `SparseBitmap.decodeCbor`: a map of either kind, the keys strictly ascending, no entry
    /// without a bit.
    fn read(dec: &mut Decoder<'_>) -> Result<Self, String> {
        let declared = dec.map().map_err(|e| e.to_string())?;
        if declared.is_some_and(|n| n > CHUNKS as u64) {
            return Err(format!("a bitmap of more than {CHUNKS} entries"));
        }
        let mut chunks = BTreeMap::new();
        loop {
            let ended = match declared {
                Some(n) => chunks.len() as u64 == n,
                None => read_break(dec)?,
            };
            if ended {
                break;
            }
            let chunk = dec.u16().map_err(|e| e.to_string())?;
            if usize::from(chunk) >= CHUNKS {
                return Err(format!("entry {chunk} of a bitmap of {CHUNKS}"));
            }
            if chunks
                .last_key_value()
                .is_some_and(|(&last, _)| chunk <= last)
            {
                return Err("the entries of the bitmap do not ascend".into());
            }
            let bytes = dec.bytes().map_err(|e| e.to_string())?;
            let bits = <[u8; 8]>::try_from(bytes)
                .map_err(|_| format!("{} bytes in the bitmap instead of 8", bytes.len()))?;
            let bits = u64::from_be_bytes(bits);
            if bits == 0 {
                return Err("an entry of the bitmap without a bit".into());
            }
            chunks.insert(chunk, bits);
        }
        if chunks.is_empty() {
            return Err("an empty bitmap".into());
        }
        Ok(Self(chunks))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeiosFetchMessage {
    Done,
    BlockRequest(LeiosPoint),
    /// The body.
    Block(Vec<u8>),
    TransactionsRequest(LeiosPoint, Bitmap),
    /// The requested transactions, by ascending index, each in the bytes that the endorser block
    /// has the hash of.
    Transactions(Vec<Vec<u8>>),
}

/// A state in which a message is awaited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeiosFetchState {
    Idle,
    Block,
    Transactions,
}

pub fn encode_message(message: &LeiosFetchMessage) -> Vec<u8> {
    let mut buf = Vec::new();
    let enc = &mut Encoder::new(&mut buf);
    let head = |enc: &mut Encoder<&mut Vec<u8>>, fields: u64, key: u8| {
        enc.array(fields).expect("infallible");
        enc.u8(key).expect("infallible");
    };
    match message {
        LeiosFetchMessage::Done => head(enc, 1, 0),
        LeiosFetchMessage::BlockRequest(point) => {
            head(enc, 2, 1);
            write_point(enc, point);
        }
        LeiosFetchMessage::Block(body) => {
            head(enc, 2, 2);
            write_embedded(enc, body);
        }
        LeiosFetchMessage::TransactionsRequest(point, bitmap) => {
            head(enc, 3, 3);
            write_point(enc, point);
            bitmap.write(enc);
        }
        LeiosFetchMessage::Transactions(transactions) => {
            head(enc, 2, 4);
            enc.array(transactions.len() as u64).expect("infallible");
            for transaction in transactions {
                write_embedded(enc, transaction);
            }
        }
    }
    buf
}

/// The message that `bytes` is in this state. A message of another state is an error.
pub fn decode_message(state: LeiosFetchState, bytes: &[u8]) -> Result<LeiosFetchMessage, String> {
    let mut dec = Decoder::new(bytes);
    let dec = &mut dec;
    let record = Record::open(dec)?;
    let key = dec.u64().map_err(|e| e.to_string())?;
    let (fields, message) = match (state, key) {
        (LeiosFetchState::Idle, 0) => (1, LeiosFetchMessage::Done),
        (LeiosFetchState::Idle, 1) => (2, LeiosFetchMessage::BlockRequest(read_point(dec)?)),
        (LeiosFetchState::Block, 2) => (2, LeiosFetchMessage::Block(read_embedded(dec)?.to_vec())),
        (LeiosFetchState::Idle, 3) => {
            let point = read_point(dec)?;
            let bitmap = Bitmap::read(dec)?;
            (3, LeiosFetchMessage::TransactionsRequest(point, bitmap))
        }
        (LeiosFetchState::Transactions, 4) => {
            let transactions = read_list(dec, "transactions", MAX_TRANSACTIONS, |dec| {
                read_embedded(dec).map(<[u8]>::to_vec)
            })?;
            (2, LeiosFetchMessage::Transactions(transactions))
        }
        (state, key) => return Err(format!("unexpected key {key} in {state:?}")),
    };
    record.close(dec, fields)?;
    expect_end(dec)?;
    Ok(message)
}

#[cfg(test)]
mod tests {
    use super::LeiosFetchMessage as Message;
    use super::LeiosFetchState::{Block, Idle, Transactions};
    use super::*;
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::time::SlotNo;

    fn point() -> LeiosPoint {
        LeiosPoint {
            slot: SlotNo(300),
            hash: Hash32::from_bytes([0x22; 32]),
        }
    }

    fn unhex(text: &str) -> Vec<u8> {
        hex::decode(text.replace(char::is_whitespace, "")).unwrap()
    }

    /// Every message in the bytes of `encodeLeiosFetch`, written out by hand from the CDDL.
    #[test]
    fn golden_messages() {
        let point_bytes = format!("82 19012c 5820{}", "22".repeat(32));
        let bitmap = Bitmap::new([0, 63, 64, 17_141]).unwrap();
        // 17,141 is place 53 of entry 267.
        let bitmap_bytes = "bf 00 48 8000000000000001 01 48 8000000000000000 \
                            19010b 48 0000000000000400 ff";
        for (state, message, bytes) in [
            (Idle, Message::Done, "8100".to_string()),
            (
                Idle,
                Message::BlockRequest(point()),
                format!("8201 {point_bytes}"),
            ),
            (Block, Message::Block(vec![0xa0]), "8202 d818 41a0".into()),
            (
                Idle,
                Message::TransactionsRequest(point(), bitmap),
                format!("8303 {point_bytes} {bitmap_bytes}"),
            ),
            (
                Transactions,
                Message::Transactions(vec![vec![1], vec![2, 3]]),
                "8204 82 d8184101 d818420203".into(),
            ),
        ] {
            let bytes = unhex(&bytes);
            assert_eq!(hex::encode(encode_message(&message)), hex::encode(&bytes));
            assert_eq!(decode_message(state, &bytes).as_ref(), Ok(&message));
            for other in [Idle, Block, Transactions] {
                assert_eq!(decode_message(other, &bytes).is_ok(), other == state);
            }
            for cut in 0..bytes.len() {
                assert!(decode_message(state, &bytes[..cut]).is_err(), "{cut}");
            }
            let mut longer = bytes.clone();
            longer.push(0);
            assert!(decode_message(state, &longer).is_err());
        }
    }

    #[test]
    fn a_bitmap_names_its_indices_in_order() {
        let indices = [0, 1, 62, 63, 64, 127, 128, 9_000, 17_141];
        let bitmap = Bitmap::new(indices.into_iter().rev()).unwrap();
        assert_eq!(bitmap.indices().collect::<Vec<_>>(), indices);
        assert_eq!(bitmap.count(), indices.len());
        assert_eq!(Bitmap::new([]), None);
        assert_eq!(Bitmap::new([0, 17_142]), None);
        let all = Bitmap::new(0..MAX_TRANSACTIONS).unwrap();
        assert_eq!(all.count(), MAX_TRANSACTIONS);
        assert_eq!(all.0.len(), 268);
    }

    #[test]
    fn the_decoder_takes_maps_and_lists_of_both_kinds() {
        let request = |map: &str| {
            let bytes = format!("8303 82 19012c 5820{} {map}", "22".repeat(32));
            decode_message(Idle, &unhex(&bytes))
        };
        let expected = Message::TransactionsRequest(point(), Bitmap::new([0]).unwrap());
        assert_eq!(request("a1 00 48 8000000000000000"), Ok(expected.clone()));
        assert_eq!(request("bf 1800 48 8000000000000000 ff"), Ok(expected));
        // Bits after the last transaction are in the last whole entry: the server refuses them,
        // as every index that the endorser block does not have.
        assert!(request("a1 19010b 48 0000000000000001").is_ok());
        assert_eq!(
            decode_message(Transactions, &unhex("9f 04 9f d8184101 ff ff")),
            Ok(Message::Transactions(vec![vec![1]]))
        );
    }

    #[test]
    fn what_the_decoder_refuses() {
        let point_bytes = format!("82 01 5820{}", "22".repeat(32));
        let one = "48 8000000000000000";
        for (why, map) in [
            ("an empty bitmap", "a0".to_string()),
            ("an empty bitmap", "bfff".into()),
            ("without a bit", "a1 00 48 0000000000000000".into()),
            ("instead of 8", "a1 00 47 80000000000000".into()),
            ("instead of 8", "a1 00 49 800000000000000000".into()),
            ("do not ascend", format!("a2 01 {one} 00 {one}")),
            ("do not ascend", format!("bf 01 {one} 01 {one} ff")),
            ("entry 268", format!("a1 19010c {one}")),
            ("more than 268 entries", "b9010d".into()),
            ("more than 268 entries", "bbffffffffffffffff".into()),
        ] {
            let bytes = unhex(&format!("8303 {point_bytes} {map}"));
            let error = decode_message(Idle, &bytes).unwrap_err();
            assert!(error.contains(why), "{map}: {error}");
        }
        for (state, why, bytes) in [
            (Transactions, "no transactions", "820480"),
            (Transactions, "no transactions", "82049fff"),
            (Transactions, "more than 17142", "8204 9942f7"),
            (Transactions, "tag 25", "8204 81 d8194101"),
            (Block, "tag 25", "8202 d81941a0"),
            (Idle, "instead of 1", "820000"),
            (Idle, "unexpected key 5", "8105"),
        ] {
            let error = decode_message(state, &unhex(bytes)).unwrap_err();
            assert!(error.contains(why), "{bytes}: {error}");
        }
    }

    /// One more transaction than an endorser block can have, in a list of indefinite length.
    #[test]
    fn too_many_transactions_in_an_indefinite_list() {
        let message = |n: usize| [unhex("82049f"), unhex("d81840").repeat(n), vec![0xff]].concat();
        assert!(decode_message(Transactions, &message(MAX_TRANSACTIONS)).is_ok());
        let error = decode_message(Transactions, &message(MAX_TRANSACTIONS + 1)).unwrap_err();
        assert!(error.contains("more than 17142"), "{error}");
    }

    /// The longest body fits into the limit of StBlock.
    #[test]
    fn the_longest_body_fits_into_the_limit() {
        let longest = vec![0; dugite_primitives::leios::MAX_ENDORSER_BLOCK_BYTES];
        let bytes = encode_message(&Message::Block(longest));
        assert_eq!(bytes.len(), 600_009);
        assert!(bytes.len() <= BLOCK_BYTE_LIMIT);
    }
}
