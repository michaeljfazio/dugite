//! What a local client gets for a block that certifies an endorser block, on a real connection:
//! the bytes that cardano-node 12.0.1 sent for the first certified block of preview
//! (`dugite-serialization/tests/fixtures/leios/README.md`).

use std::sync::Arc;

use dugite_network::handshake::n2c::{N2C_V23, N2C_V24};
use dugite_primitives::hash::blake2b_256;
use dugite_primitives::leios::LeiosPoint;
use dugite_serialization::leios::decode_endorser_block;
use dugite_serialization::supported::for_tests::support_dijkstra;
use dugite_storage::{ChainDB, EndorserBlocks, ImmutableConfig, SharedChainDb};
use tokio::net::UnixStream;

use super::era_tag_tests::Harness;
use super::handshake_reply_tests::{
    assert_reply, n2c_data, proposal, receive, send, ACCEPT, HANDSHAKE,
};
use super::serve::ChainDBBlockProvider;

const LOCAL_CHAIN_SYNC: u16 = 5;

macro_rules! preview {
    ($file:literal) => {
        include_bytes!(concat!(
            "../../../dugite-serialization/tests/fixtures/leios/preview/",
            $file
        ))
        .as_slice()
    };
}

/// The block that announces the endorser block, and the one that certifies it.
const ANNOUNCING: &[u8] = preview!("132019297.block");
const CERTIFYING: &[u8] = preview!("132019316.block");
const ENDORSER_BLOCK: &[u8] = preview!("132019297.body");
const SENT: &[u8] = preview!("132019316.client");

/// The bytes of the transactions in a Dijkstra block.
fn transactions(block: &[u8]) -> Vec<&[u8]> {
    let mut d = minicbor::Decoder::new(block);
    assert_eq!((d.array().unwrap(), d.u8().unwrap()), (Some(2), 8));
    assert_eq!(d.array().unwrap(), Some(2));
    d.skip().unwrap();
    assert_eq!((d.array().unwrap(), d.array().unwrap()), (Some(3), None));
    let mut transactions = Vec::new();
    while d.datatype().unwrap() != minicbor::data::Type::Break {
        let start = d.position();
        d.skip().unwrap();
        transactions.push(&block[start..d.position()]);
    }
    transactions
}

/// A database with the two blocks, and with the endorser block if `complete`.
fn database(dir: &std::path::Path, complete: bool) -> ChainDB {
    let blocks = [ANNOUNCING, CERTIFYING].map(|b| dugite_serialization::decode_block(b).unwrap());
    let config = ImmutableConfig::default();
    let parents = [*blocks[0].prev_hash()];
    let mut db =
        ChainDB::open_with_genesis_parents(dir, &config, 5, 50, &parents, |_, _| true).unwrap();
    let point = LeiosPoint {
        slot: blocks[0].slot(),
        hash: blake2b_256(ENDORSER_BLOCK),
    };
    let store = db.endorser_blocks().unwrap();
    let _ = store.put_body(point, ENDORSER_BLOCK).unwrap();
    let sent = transactions(SENT);
    assert_eq!(decode_endorser_block(ENDORSER_BLOCK).unwrap().len(), 199);
    assert_eq!(sent.len(), 199);
    for (i, tx) in sent.into_iter().enumerate().skip(usize::from(!complete)) {
        // The store takes a transaction only if the endorser block has it at this place.
        let _ = store.put_transactions(point, &[(i, tx)]).unwrap();
    }
    assert_eq!(store.is_complete(point), complete, "control");
    for (block, cbor) in blocks.iter().zip([ANNOUNCING, CERTIFYING]) {
        let (slot, number) = (block.slot(), block.block_number());
        db.add_block(
            *block.hash(),
            slot,
            number,
            *block.prev_hash(),
            cbor.to_vec(),
        )
        .unwrap();
    }
    db
}

/// The next message, which may come in more than one frame.
async fn message(client: &mut UnixStream) -> Vec<u8> {
    let mut message = Vec::new();
    loop {
        message.extend(receive(client).await.expect("open"));
        let mut d = minicbor::Decoder::new(&message);
        if d.skip().is_ok() && d.position() == message.len() {
            return message;
        }
    }
}

/// `MsgRollForward` with a block, up to the tip.
fn roll_forward(block: &[u8]) -> Vec<u8> {
    let mut e = minicbor::Encoder::new(Vec::new());
    e.array(3).unwrap().u8(2).unwrap();
    e.tag(minicbor::data::Tag::new(24)).unwrap();
    e.bytes(block).unwrap();
    e.into_writer()
}

/// A client of the node's own connection handler that has negotiated `version`.
async fn client(h: &Harness, db: &Arc<SharedChainDb>, version: u16) -> UnixStream {
    let mut client = propose(h, db, &[version]).await;
    assert_reply(receive(&mut client).await, ACCEPT);
    client
}

/// A client of the node's own connection handler that has proposed `versions`.
async fn propose(h: &Harness, db: &Arc<SharedChainDb>, versions: &[u16]) -> UnixStream {
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    let (magic, states) = (h.node.network_magic, h.node.local_states.clone());
    let provider = Arc::new(ChainDBBlockProvider {
        chain_db: db.clone(),
    });
    let validator = Arc::new(h.node.ledger_tx_validator());
    let (mempool, metrics) = (h.node.mempool.clone(), h.node.metrics.clone());
    tokio::spawn(async move {
        let (_blocks, blocks) = tokio::sync::broadcast::channel(1);
        let (_rollbacks, rollbacks) = tokio::sync::broadcast::channel(1);
        super::Node::handle_n2c_connection(
            ours, magic, states, provider, mempool, validator, blocks, rollbacks, metrics,
        )
        .await
    });
    let magic = u32::try_from(magic).unwrap();
    let versions = versions.iter();
    let versions: Vec<_> = versions
        .map(|version| (version | 0x8000, n2c_data(magic, false)))
        .collect();
    send(&mut theirs, HANDSHAKE, &proposal(&versions)).await;
    theirs
}

const REQUEST_NEXT: &[u8] = &[0x81, 0x00];

#[tokio::test(flavor = "multi_thread")]
async fn a_client_gets_the_first_certified_block_of_preview_as_from_cardano_node() {
    let _support = support_dijkstra();
    let h = Harness::new(10).await;
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(SharedChainDb::new(database(dir.path(), true)));
    let tip = dugite_serialization::decode_block(CERTIFYING).unwrap();
    for version in [N2C_V23, N2C_V24] {
        let mut client = client(&h, &db, version).await;
        // After the rollback to the origin, the two blocks.
        for expected in [None, Some(ANNOUNCING), Some(SENT)] {
            send(&mut client, LOCAL_CHAIN_SYNC, REQUEST_NEXT).await;
            let reply = message(&mut client).await;
            let Some(block) = expected else {
                assert!(reply.starts_with(&[0x83, 0x03, 0x80]), "{reply:02x?}");
                continue;
            };
            let expected = roll_forward(block);
            assert!(reply.starts_with(&expected), "version {version}");
            let mut d = minicbor::Decoder::new(&reply[expected.len()..]);
            assert_eq!(d.array().unwrap(), Some(2));
            assert_eq!(d.array().unwrap(), Some(2));
            assert_eq!(d.u64().unwrap(), tip.slot().0);
            assert_eq!(d.bytes().unwrap(), tip.hash().as_bytes());
            assert_eq!(d.u64().unwrap(), tip.block_number().0);
        }
    }
}

/// A client waits before a certified block whose endorser block is not complete, as the node does
/// (`isParkedCertRB`, ouroboros-consensus 12.0.1 `ChainDB/Impl/Leios.hs`). It is not sent without
/// its transactions.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_waits_for_the_endorser_block_of_a_certified_block() {
    let _support = support_dijkstra();
    let h = Harness::new(10).await;
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(SharedChainDb::new(database(dir.path(), false)));
    let tip = dugite_serialization::decode_block(ANNOUNCING).unwrap();
    let mut client = client(&h, &db, N2C_V24).await;
    let mut replies = Vec::new();
    for _ in 0..3 {
        send(&mut client, LOCAL_CHAIN_SYNC, REQUEST_NEXT).await;
        replies.push(message(&mut client).await);
    }
    let announcing = roll_forward(ANNOUNCING);
    assert!(replies[1].starts_with(&announcing));
    // The certified block is not the tip either: a client never hears of a tip that it cannot get.
    let mut e = minicbor::Encoder::new(Vec::new());
    e.array(2).unwrap().array(2).unwrap();
    e.u64(tip.slot().0).unwrap();
    e.bytes(tip.hash().as_bytes()).unwrap();
    e.u64(tip.block_number().0).unwrap();
    assert_eq!(replies[1][announcing.len()..], e.into_writer());
    assert_eq!(replies[2], [0x81, 0x01], "MsgAwaitReply");
}

/// An old client gets no block of any era: the handshake refuses it and names 23 and 24, in the
/// bytes that a cardano-node 12.0.1 on preview sent for the same proposal.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_up_to_version_22_is_refused_in_the_handshake() {
    let h = Harness::new(10).await;
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(SharedChainDb::new(database(dir.path(), true)));
    let mut client = propose(&h, &db, &[16, 17, 18, 19, 20, 21, 22]).await;
    let refusal = hex::decode("8202820082198017198018").unwrap();
    assert_eq!(receive(&mut client).await.unwrap(), refusal);
    assert!(receive(&mut client).await.is_err(), "closed");
}
