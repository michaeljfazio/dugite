//! What LeiosNotify and LeiosFetch bring from a peer, read as the node reads it.

use dugite_crypto::leios::{verify_certificate, verify_vote, Seat};
use dugite_network::protocol::leios_fetch::{self, LeiosFetchMessage, LeiosFetchState};
use dugite_network::protocol::leios_notify::Notification;
use dugite_network::protocol::leios_notify::{self, LeiosNotifyMessage, LeiosNotifyState};
use dugite_primitives::hash::blake2b_256;
use dugite_primitives::leios::EbReference;
use dugite_primitives::transaction::Rational;
use dugite_serialization::leios::{decode_endorsed, inline_endorsed};
use dugite_serialization::{
    decode_block, decode_endorser_block, decode_leios_vote, decode_wire_wrapped_block_header,
    encode_endorser_block, encode_leios_vote, split_block,
};
use std::sync::OnceLock;

/// How far an input came.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reached {
    Refused,
    /// Its decoder took it.
    Decoded,
    /// And what is in it was decoded or verified too.
    Whole,
}

/// The blocks and keys of a network of three cardano-node 12.0.1 pools.
struct Network {
    keys: Vec<Vec<u8>>,
    /// The hash of the block that announces, and the block that certifies, with its era.
    certified: Vec<(Vec<u8>, Vec<u8>)>,
}

fn network() -> &'static Network {
    static NETWORK: OnceLock<Network> = OnceLock::new();
    NETWORK.get_or_init(|| {
        let file: serde_json::Value = serde_json::from_str(include_str!(
            "../../crates/dugite-ledger/tests/fixtures/leios_certificates_12_0_1.json"
        ))
        .unwrap();
        let bytes = |value: &serde_json::Value| hex::decode(value.as_str().unwrap()).unwrap();
        let seats = file["committee"].as_array().unwrap().iter();
        let pairs = file["pairs"].as_array().unwrap().iter();
        Network {
            keys: seats.map(|seat| bytes(&seat["key"])).collect(),
            certified: pairs
                .map(|pair| {
                    let announcing = decode_block(&bytes(&pair["announcing"])).unwrap();
                    let hash = announcing.header.header_hash.as_bytes().to_vec();
                    (hash, bytes(&pair["certifying"]))
                })
                .collect(),
        }
    })
}

fn committee() -> Vec<Seat<'static>> {
    let seat = |key: &'static Vec<u8>| Seat {
        stake: 1,
        public_key: Some(key),
    };
    network().keys.iter().map(seat).collect()
}

/// In no state may the decoder of LeiosNotify panic, and what it takes has an encoding that means
/// the same. The header of an announcement goes on to the decoder of headers.
pub fn check_notify(data: &[u8]) -> Reached {
    use LeiosNotifyState::{Busy, Idle, Quit};
    let mut reached = Reached::Refused;
    for state in [Idle, Busy, Quit] {
        let Ok(message) = leios_notify::decode_message(state, data) else {
            continue;
        };
        let again = leios_notify::decode_message(state, &leios_notify::encode_message(&message));
        assert_eq!(again.as_ref(), Ok(&message));
        reached = reached.max(match message {
            LeiosNotifyMessage::Notify(Notification::Announcement(header)) => {
                match decode_wire_wrapped_block_header(&header) {
                    Ok(_) => Reached::Whole,
                    Err(_) => Reached::Decoded,
                }
            }
            _ => Reached::Whole,
        });
    }
    reached
}

/// The same for LeiosFetch.
pub fn check_fetch(data: &[u8]) -> Reached {
    use LeiosFetchState::{Block, Idle, Transactions};
    let mut reached = Reached::Refused;
    for state in [Idle, Block, Transactions] {
        if let Ok(message) = leios_fetch::decode_message(state, data) {
            let again = leios_fetch::decode_message(state, &leios_fetch::encode_message(&message));
            assert_eq!(again.as_ref(), Ok(&message));
            reached = Reached::Whole;
        }
    }
    reached
}

/// One vote: its decoder, and whether a pool of the committee signed it.
pub fn check_vote(data: &[u8]) -> Reached {
    let Ok(vote) = decode_leios_vote(data) else {
        return Reached::Refused;
    };
    assert_eq!(decode_leios_vote(&encode_leios_vote(&vote)).unwrap(), vote);
    match verify_vote(&committee(), &vote) {
        Ok(()) => Reached::Whole,
        Err(_) => Reached::Decoded,
    }
}

/// The certificates of a block: `data` takes the place of both in a block that has a header of
/// cardano-node's and no transactions. The Leios one is verified for that block.
pub fn check_certificate(data: &[u8]) -> Reached {
    let mut reached = Reached::Refused;
    for (announcing, certifying) in &network().certified {
        let inner = &certifying[2..];
        let header = split_block(inner).unwrap().header_span;
        let block = [&inner[..header.end], &[0x83, 0x80], data].concat();
        let Ok(parts) = split_block(&block) else {
            continue;
        };
        reached = reached.max(Reached::Decoded);
        assert!(parts.transactions.is_empty());
        let Some(cert) = &parts.certs.leios else {
            continue;
        };
        let quorum = Rational {
            numerator: 3,
            denominator: 4,
        };
        let seats = committee();
        if verify_certificate(&seats, seats.len() as u128, &quorum, announcing, cert).is_ok() {
            // Three of three have signed, and one key has one signature for a message. The bits
            // past the last seat are not looked at, by cardano-node either.
            let theirs = split_block(inner).unwrap().certs.leios.unwrap();
            assert_eq!(cert.signature, theirs.signature, "a forged certificate");
            assert_eq!(cert.signers.len(), theirs.signers.len());
            assert_eq!(cert.signers[0] & 0xe0, 0xe0, "not all have signed");
            reached = Reached::Whole;
        }
    }
    reached
}

/// The answers of LeiosFetch as the node takes them: a body, or the transactions of one, for which
/// a body is made that names them, since no mutation finds a hash.
pub fn check_endorser_block(data: &[u8]) -> Reached {
    let block = leios_fetch::decode_message(LeiosFetchState::Block, data);
    if let Ok(LeiosFetchMessage::Block(body)) = block {
        let Ok(references) = decode_endorser_block(&body) else {
            return Reached::Decoded;
        };
        let again = decode_endorser_block(&encode_endorser_block(&references));
        assert_eq!(again.unwrap(), references);
        return Reached::Whole;
    }
    let transactions = leios_fetch::decode_message(LeiosFetchState::Transactions, data);
    let Ok(LeiosFetchMessage::Transactions(transactions)) = transactions else {
        return Reached::Refused;
    };
    let names = |tx: &Vec<u8>| EbReference {
        tx_hash: blake2b_256(tx),
        size: tx.len() as u32,
    };
    let references: Vec<_> = transactions.iter().map(names).collect();
    let body = encode_endorser_block(&references);
    let each = || transactions.iter().map(Vec::as_slice);
    let Ok(endorsed) = decode_endorsed(&body, each()) else {
        return Reached::Decoded;
    };
    assert_eq!(endorsed.transactions.len(), transactions.len());
    assert_eq!(endorsed.hash, blake2b_256(&body));
    let certifying = &network().certified[0].1;
    let block = inline_endorsed(certifying, each()).unwrap();
    // What clients get is a block again, with these transactions.
    let block = split_block(&block[2..]).expect("a block for clients");
    assert_eq!(block.transactions.len(), transactions.len());
    Reached::Whole
}
