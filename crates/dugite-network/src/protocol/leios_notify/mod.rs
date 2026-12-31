//! LeiosNotify, mini-protocol 18 from NodeToNodeV_16: a peer tells which endorser blocks are
//! announced, which of them it has, and the votes on them.
//!
//! ```text
//! StIdle ──MsgLeiosNotificationRequestNext──► StBusy
//! StBusy ──an announcement, an offer, votes, MsgCanceled──► StIdle
//! StIdle ──MsgQuit──► StQuit ──MsgDone (from the server)──► StDone
//! ```
//!
//! ```text
//! MsgDone = [0]    MsgQuit = [1]    MsgCanceled = [2]    MsgLeiosNotificationRequestNext = [3]
//! MsgLeiosBlockAnnouncement = [4, header], the header as ChainSync sends it
//! MsgLeiosBlockOffer = [5, point, size of the body]
//! MsgLeiosBlockTxsOffer = [6, point]
//! MsgLeiosVotes = [7, [1*16 vote]]
//! ```
//!
//! ouroboros-consensus 12.0.1 `MiniProtocol/LeiosNotify/Type.hs`, `leiosnotify/messages.cddl`.

pub mod client;
pub mod server;

#[cfg(test)]
mod run_tests;

use dugite_primitives::leios::{LeiosPoint, LeiosVote};
use dugite_serialization::leios::{decode_leios_vote, encode_leios_vote};
use minicbor::{Decoder, Encoder};

use super::chainsync::decode_hfc_wrapped_header_shape;
use super::leios::{expect_end, read_list, read_point, write_point, Record};

/// `maxLeiosVotesPerMessage`.
pub const MAX_VOTES_PER_MESSAGE: usize = 16;

/// How many requests a client may have open. A server ends the connection of a client that has
/// more (`ExcessiveRequests`).
pub const MAX_OPEN_REQUESTS: usize = 1_000;

/// The longest message in StBusy (`byteLimitsLeiosNotify`).
pub const BUSY_BYTE_LIMIT: usize = 1_536;

/// What a notification says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notification {
    /// A header that announces an endorser block, in the envelope in which ChainSync sends
    /// headers: `[era, #6.24(bytes)]`.
    Announcement(Vec<u8>),
    /// The peer has the body of this endorser block, which is this long.
    Body(LeiosPoint, u32),
    /// The peer has all transactions of this endorser block.
    Transactions(LeiosPoint),
    /// 1 to [`MAX_VOTES_PER_MESSAGE`] votes.
    Votes(Vec<LeiosVote>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeiosNotifyMessage {
    Done,
    Quit,
    Canceled,
    RequestNext,
    Notify(Notification),
}

/// A state in which a message is awaited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeiosNotifyState {
    Idle,
    Busy,
    Quit,
}

pub fn encode_message(message: &LeiosNotifyMessage) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    let mut head = |fields: u64, key: u8| {
        enc.array(fields).expect("infallible");
        enc.u8(key).expect("infallible");
    };
    match message {
        LeiosNotifyMessage::Done => head(1, 0),
        LeiosNotifyMessage::Quit => head(1, 1),
        LeiosNotifyMessage::Canceled => head(1, 2),
        LeiosNotifyMessage::RequestNext => head(1, 3),
        LeiosNotifyMessage::Notify(Notification::Announcement(header)) => {
            head(2, 4);
            buf.extend_from_slice(header);
        }
        LeiosNotifyMessage::Notify(Notification::Body(point, size)) => {
            head(3, 5);
            write_point(&mut enc, point);
            enc.u32(*size).expect("infallible");
        }
        LeiosNotifyMessage::Notify(Notification::Transactions(point)) => {
            head(2, 6);
            write_point(&mut enc, point);
        }
        LeiosNotifyMessage::Notify(Notification::Votes(votes)) => {
            head(2, 7);
            enc.array(votes.len() as u64).expect("infallible");
            for vote in votes {
                buf.extend(encode_leios_vote(vote));
            }
        }
    }
    buf
}

/// The message that `bytes` is in this state. A message of another state is an error.
pub fn decode_message(state: LeiosNotifyState, bytes: &[u8]) -> Result<LeiosNotifyMessage, String> {
    let mut dec = Decoder::new(bytes);
    let dec = &mut dec;
    let record = Record::open(dec)?;
    let key = dec.u64().map_err(|e| e.to_string())?;
    let (fields, message) = match (state, key) {
        (LeiosNotifyState::Quit, 0) => (1, LeiosNotifyMessage::Done),
        (LeiosNotifyState::Idle, 1) => (1, LeiosNotifyMessage::Quit),
        (LeiosNotifyState::Busy, 2) => (1, LeiosNotifyMessage::Canceled),
        (LeiosNotifyState::Idle, 3) => (1, LeiosNotifyMessage::RequestNext),
        (LeiosNotifyState::Busy, 4) => {
            let start = dec.position();
            decode_hfc_wrapped_header_shape(dec)?;
            let header = bytes[start..dec.position()].to_vec();
            (2, Notification::Announcement(header).into())
        }
        (LeiosNotifyState::Busy, 5) => {
            let point = read_point(dec)?;
            let size = dec.u32().map_err(|e| e.to_string())?;
            (3, Notification::Body(point, size).into())
        }
        (LeiosNotifyState::Busy, 6) => (2, Notification::Transactions(read_point(dec)?).into()),
        (LeiosNotifyState::Busy, 7) => {
            let votes = read_list(dec, "votes", MAX_VOTES_PER_MESSAGE, |dec| {
                let start = dec.position();
                dec.skip().map_err(|e| e.to_string())?;
                decode_leios_vote(&bytes[start..dec.position()]).map_err(|e| e.to_string())
            })?;
            (2, Notification::Votes(votes).into())
        }
        (state, key) => return Err(format!("unexpected key {key} in {state:?}")),
    };
    record.close(dec, fields)?;
    expect_end(dec)?;
    Ok(message)
}

impl From<Notification> for LeiosNotifyMessage {
    fn from(notification: Notification) -> Self {
        Self::Notify(notification)
    }
}

#[cfg(test)]
mod tests {
    use super::LeiosNotifyMessage as Message;
    use super::LeiosNotifyState::{Busy, Idle, Quit};
    use super::*;
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::time::SlotNo;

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

    fn point() -> LeiosPoint {
        LeiosPoint {
            slot: SlotNo(300),
            hash: Hash32::from_bytes([0x22; 32]),
        }
    }

    fn unhex(text: &str) -> Vec<u8> {
        hex::decode(text.replace(char::is_whitespace, "")).unwrap()
    }

    /// Every message in the bytes of `encodeLeiosNotify`, written out by hand from the CDDL.
    #[test]
    fn golden_messages() {
        let hash = "22".repeat(32);
        let votes = |n: usize, list: &str| {
            let one = format!("83 5820{} 07 5830{SIGNATURE}", "11".repeat(32));
            format!("8207 {list} {}", one.repeat(n))
        };
        for (state, message, bytes) in [
            (Quit, Message::Done, "8100".to_string()),
            (Idle, Message::Quit, "8101".into()),
            (Busy, Message::Canceled, "8102".into()),
            (Idle, Message::RequestNext, "8103".into()),
            (
                Busy,
                Notification::Announcement(unhex("8207d81843820102")).into(),
                "8204 8207d81843820102".into(),
            ),
            (
                Busy,
                Notification::Body(point(), 70_000).into(),
                format!("8305 82 19012c 5820{hash} 1a00011170"),
            ),
            (
                Busy,
                Notification::Transactions(point()).into(),
                format!("8206 82 19012c 5820{hash}"),
            ),
            (
                Busy,
                Notification::Votes(vec![vote(7)]).into(),
                votes(1, "81"),
            ),
            (
                Busy,
                Notification::Votes(vec![vote(7); 16]).into(),
                votes(16, "90"),
            ),
        ] {
            let bytes = unhex(&bytes);
            assert_eq!(hex::encode(encode_message(&message)), hex::encode(&bytes));
            assert_eq!(decode_message(state, &bytes).as_ref(), Ok(&message));
            for other in [Idle, Busy, Quit] {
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

    /// Records and the list of votes may have an indefinite length, integers any width.
    #[test]
    fn other_encodings_that_the_decoder_takes() {
        let hash = "22".repeat(32);
        for (state, message, bytes) in [
            (Idle, Message::RequestNext, "9f03ff".to_string()),
            (Idle, Message::RequestNext, "980103".into()),
            (
                Busy,
                Notification::Body(point(), 5).into(),
                format!("9f05 9f 1a0000012c 5820{hash} ff 1b0000000000000005 ff"),
            ),
            (
                Busy,
                Notification::Votes(vec![vote(7)]).into(),
                format!(
                    "8207 9f 9f 5820{} 07 5830{SIGNATURE} ff ff",
                    "11".repeat(32)
                ),
            ),
        ] {
            assert_eq!(
                decode_message(state, &unhex(&bytes)),
                Ok(message),
                "{bytes}"
            );
        }
    }

    #[test]
    fn what_the_decoder_refuses() {
        let hash = "22".repeat(32);
        let one = format!("83 5820{} 07 5830{SIGNATURE}", "11".repeat(32));
        let bad_signature = format!("83 5820{} 07 5830{}", "11".repeat(32), "00".repeat(48));
        for (state, why, bytes) in [
            (Busy, "no votes", "820780".to_string()),
            (Busy, "no votes", "82079fff".into()),
            (Busy, "more than 16", format!("8207 91 {}", one.repeat(17))),
            (
                Busy,
                "more than 16",
                format!("8207 9f {} ff", one.repeat(17)),
            ),
            (Busy, "more than 16", "8207 9bffffffffffffffff".into()),
            (Busy, "signature", format!("8207 81 {bad_signature}")),
            (Idle, "instead of 1", "820300".into()),
            (Idle, "more than 1", "9f0300ff".into()),
            (Idle, "unexpected key 8", "8108".into()),
            (Busy, "instead of 32", "8206 82 01 41 22".into()),
            (Busy, "instead of 2", format!("8206 83 01 5820{hash} 00")),
            (
                Busy,
                "",
                format!("8305 82 01 5820{hash} 1b0000000100000000"),
            ),
            (Busy, "24", "8204 8207 43820102".into()),
            (Busy, "tag 25", "8204 8207d81943820102".into()),
        ] {
            let error = decode_message(state, &unhex(&bytes)).unwrap_err();
            assert!(error.contains(why), "{bytes}: {error}");
        }
    }

    /// 16 votes are the longest message but for a header, and fit into the limit.
    #[test]
    fn the_longest_votes_fit_into_the_limit() {
        let longest = Notification::Votes(vec![vote(u16::MAX); MAX_VOTES_PER_MESSAGE]);
        let bytes = encode_message(&longest.into());
        assert_eq!(bytes.len(), 3 + 16 * (1 + 34 + 3 + 50));
        assert!(bytes.len() <= BUSY_BYTE_LIMIT);
    }
}
