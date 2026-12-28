//! A Dijkstra block that dugite cannot judge, on every path that applies blocks: one with a Leios
//! certificate, or with a transaction of a form that has no rule yet.
//!
//! dugite cannot verify the certificate and does not have the transactions it stands for, and it
//! does not know what the transaction does, so the ledger cannot go on. That is no verdict on the block: the node halts and says so, the block
//! stays stored, its hash is not cached as invalid and nobody is reported. A block that breaks a
//! rule dugite does have is refused as any other.
//!
//! The blocks are signed by the harness's pool, on a chain that starts at protocol version 12.

use dugite_primitives::block::{
    Block, BlockHeader, DijkstraBlockCerts, EbReferencesAnnouncement, HeaderProtocol, LeiosCert,
    OperationalCert, Point, ProtocolVersion, VrfOutput,
};
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_256, Hash32};
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::Transaction;
use dugite_primitives::value::Lovelace;
use dugite_serialization::{encode_block, encode_dijkstra_block_body, into_dijkstra_header};

use super::connection_lifecycle::PeerFailureKind;
use super::era_tag_tests::{wire_block_no, Harness};
use crate::config::NodeConfig;

const PV: u64 = 12;
/// The slots from an announcement to its certificate, for the shipped Dijkstra genesis and a slot
/// of one second.
const GAP: u64 = 14;

/// A signature has to be a point of the curve for the block to decode: the generator of G1.
const G1: &str = "97f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac58\
                  6c55e83ff97a1aeffb3af00adb22c6bb";

type At = (u64, Hash32);

/// What a block holds.
#[derive(Clone, Copy, Default)]
struct Content {
    announces: Option<u32>,
    flag: bool,
    cert: bool,
    /// A transaction with direct deposits.
    deposits: bool,
}

const PLAIN: Content = Content {
    announces: None,
    flag: false,
    cert: false,
    deposits: false,
};
const ANNOUNCES: Content = Content {
    announces: Some(1_000),
    ..PLAIN
};
const CERTIFIES: Content = Content {
    flag: true,
    cert: true,
    ..PLAIN
};

const DEPOSITS: Content = Content {
    deposits: true,
    ..PLAIN
};
/// What dugite cannot judge, and the words the halt names it with.
const UNJUDGED: [(Content, &str); 2] = [
    (CERTIFIES, "Leios certificate"),
    (DEPOSITS, "has direct deposits"),
];

fn point(p: At) -> Point {
    Point::Specific(SlotNo(p.0), p.1)
}

async fn harness() -> (Harness, At) {
    let storage = dugite_storage::StorageConfig::default();
    let genesis = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../config/preview/dijkstra-genesis.json");
    let config = |_: &std::path::Path| NodeConfig {
        shelley_genesis_file: Some("shelley-genesis.json".into()),
        dijkstra_genesis_file: Some(genesis.to_str().expect("a UTF-8 path").into()),
        network_magic: Some(42),
        ..NodeConfig::default()
    };
    let mut h = Harness::new_with_config(PV, 40, storage, |g| g, config).await;
    h.node.consensus.set_strict_verification(true);
    h.node.consensus.max_major_prot_ver = PV;
    let ledger = h.node.ledger_state.read().await.dijkstra_genesis.is_some();
    assert!(ledger, "control: the ledger has the genesis");
    let first = h.next(1, 1, Hash32::ZERO, ANNOUNCES).await;
    let first = h.deliver(&first).await;
    let tip = (first.slot().0, *first.hash());
    assert_eq!(h.ledger_tip_point().await, point(tip), "control: applied");
    assert_eq!(h.ledger_era().await, Era::Dijkstra);
    (h, tip)
}

/// The transaction of a real block, with direct deposits in place of its BLS key.
fn with_direct_deposits() -> Transaction {
    let block = dugite_serialization::decode_block(include_bytes!(
        "../../../dugite-serialization/tests/fixtures/dijkstra/dijkstra_131770082.cbor"
    ))
    .expect("a real block");
    let mut tx = block.transactions.into_iter().next().expect("one");
    tx.body.certificates.clear();
    let account = [&[0xe0][..], &[1; 28]].concat();
    tx.body.direct_deposits = [(account, Lovelace(1))].into_iter().collect();
    tx.raw_body_cbor = None;
    tx
}

impl Harness {
    /// A Dijkstra block of the harness's pool at `slot`, or `None` if the slot is lost.
    async fn dijkstra_block(
        &self,
        slot: u64,
        block_no: u64,
        prev_hash: Hash32,
        content: Content,
    ) -> Option<Vec<u8>> {
        let nonce = self
            .node
            .ledger_state
            .read()
            .await
            .epoch_nonce_for_slot(slot);
        let seed = dugite_consensus::slot_leader::vrf_input(&nonce, SlotNo(slot));
        let (proof, output) =
            dugite_crypto::vrf::generate_vrf_proof(&self.creds.vrf_skey, &seed).expect("vrf");
        let certs = DijkstraBlockCerts {
            leios: content.cert.then(|| LeiosCert {
                signers: vec![0x80],
                signature: hex::decode(G1).expect("hex"),
            }),
            peras: None,
        };
        let txs: Vec<Transaction> = content
            .deposits
            .then(with_direct_deposits)
            .into_iter()
            .collect();
        let body = encode_dijkstra_block_body(&txs, &certs);
        let header = BlockHeader {
            header_hash: Hash32::ZERO,
            prev_hash,
            issuer_vkey: self.creds.cold_vkey.clone(),
            vrf_vkey: self.creds.vrf_vkey.to_vec(),
            vrf_result: VrfOutput {
                output: output.to_vec(),
                proof: proof.to_vec(),
            },
            block_number: wire_block_no(block_no),
            slot: SlotNo(slot),
            epoch_nonce: nonce,
            body_size: body.len() as u64,
            body_hash: blake2b_256(&body),
            operational_cert: OperationalCert {
                hot_vkey: self.creds.kes_vkey.clone(),
                sequence_number: self.creds.opcert_sequence,
                kes_period: self.creds.opcert_kes_period,
                sigma: self.creds.opcert_sigma.clone(),
            },
            protocol_version: ProtocolVersion {
                major: PV,
                minor: 0,
            },
            kes_signature: vec![],
            nonce_vrf_output: vec![],
            nonce_vrf_proof: vec![],
            header_protocol: HeaderProtocol::Praos,
            leios: None,
        };
        if !super::header_check_tests::wins(&header) {
            return None;
        }
        let announcement = content.announces.map(|size| EbReferencesAnnouncement {
            hash: Hash32::from_bytes([0xeb; 32]),
            size,
        });
        let header = into_dijkstra_header(header, content.flag, announcement);
        let signed = dugite_serialization::encode_header_body_for_kes(&header);
        // The harness slots are all in KES period 0.
        let signature = self.creds.kes_skey.sign(0, &signed).expect("kes");
        let mut block = dugite_serialization::decode_block(include_bytes!(
            "../../../dugite-serialization/tests/fixtures/dijkstra/dijkstra_131760054.cbor"
        ))
        .expect("a real empty block");
        assert!(block.transactions.is_empty(), "control");
        block.header = header;
        block.dijkstra = Some(Box::new(certs));
        block.transactions = txs;
        Some(encode_block(&block, &signature))
    }

    /// The same at the first slot from `from` on that the pool wins.
    async fn next(&self, from: u64, block_no: u64, prev: Hash32, content: Content) -> Vec<u8> {
        for slot in from.. {
            if let Some(cbor) = self.dijkstra_block(slot, block_no, prev, content).await {
                return cbor;
            }
        }
        unreachable!()
    }

    async fn store(&self, cbor: &[u8]) -> Block {
        let block = self.decode(cbor).expect("decodes");
        let peer: std::net::SocketAddr = "127.0.0.1:3778".parse().unwrap();
        let peers = &self.node.stored_block_peers;
        peers.lock().record(block.hash(), cbor, peer);
        let mut db = self.node.chain_db.write().await;
        let (hash, prev) = (*block.hash(), *block.prev_hash());
        db.add_block(
            hash,
            block.slot(),
            block.block_number(),
            prev,
            cbor.to_vec(),
        )
        .expect("stored");
        block
    }

    /// The node halted at `block`, the ledger is at `tip`, and nothing is held against anybody.
    async fn assert_halted_at(&mut self, block: &Block, tip: At, why: &str) {
        let halted = self.node.ledger_halted().expect("the node halts");
        let slot = block.slot().0.to_string();
        for words in [why, slot.as_str(), "Upgrade the node"] {
            assert!(halted.contains(words), "`{words}` in: {halted}");
        }
        assert_eq!(self.ledger_tip_point().await, point(tip));
        assert!(!self.is_marked_invalid(block.hash()).await);
        assert!(self.node.chain_db.read().await.has_block(block.hash()));
        assert!(self.peer_rx.try_recv().is_err(), "nobody is reported");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delivered_block_without_a_rule_halts_the_node() {
    for (content, why) in UNJUDGED {
        let (mut h, tip) = harness().await;
        let cbor = h.next(tip.0 + GAP, 2, tip.1, content).await;
        let block = h.deliver(&cbor).await;
        h.assert_halted_at(&block, tip, why).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stored_block_without_a_rule_halts_the_gap_bridge() {
    for (content, why) in UNJUDGED {
        let (mut h, tip) = harness().await;
        let cbor = h.next(tip.0 + GAP, 2, tip.1, content).await;
        let block = h.store(&cbor).await;
        let at = (block.slot().0, *block.hash());
        assert!(!h.node.handle_ledger_rollback(&point(at)).await);
        h.assert_halted_at(&block, tip, why).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stored_block_without_a_rule_halts_the_startup_replay() {
    for (content, why) in UNJUDGED {
        let (mut h, tip) = harness().await;
        let cbor = h.next(tip.0 + GAP, 2, tip.1, content).await;
        let block = h.store(&cbor).await;
        let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        h.node.replay_ledger_from_storage(shutdown_rx).await;
        h.assert_halted_at(&block, tip, why).await;
    }
}

/// The replay of the chunk files reads blocks without their witnesses and only applies them. Such a
/// block must stop it all the same, and a new import of the database would not help.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_without_a_rule_in_a_chunk_file_asks_for_an_upgrade() {
    for (content, _) in UNJUDGED {
        let (h, tip) = harness().await;
        let cbor = h.next(tip.0 + GAP, 2, tip.1, content).await;
        let block = dugite_serialization::decode_block_minimal_with_byron_epoch_length(&cbor, 0)
            .expect("decodes");
        let mut ledger = h.node.ledger_state.read().await.clone();
        let mode = dugite_ledger::state::BlockValidationMode::ApplyOnly;
        let error = ledger.apply_block(&block, mode).expect_err("stops");
        let halt = |error| super::sync::ChunkReplayHalt::ApplyFailed {
            slot: block.slot().0,
            hash: block.hash().to_hex(),
            block_no: 2,
            ledger_tip: String::new(),
            error: Box::new(error),
        };
        assert!(halt(error).remedy().starts_with("Upgrade the node"));
        let other = dugite_ledger::state::LedgerError::BlockBodyUnmeasurable;
        assert!(halt(other).remedy().contains("mithril-import"), "control");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fork_without_a_rule_halts_the_switch_to_it() {
    for (content, why) in UNJUDGED {
        let (mut h, tip) = harness().await;
        let first = h.next(tip.0 + 1, 2, tip.1, ANNOUNCES).await;
        let first = h.store(&first).await;
        let first_at = (first.slot().0, *first.hash());
        let second = h.next(first_at.0 + GAP, 3, first_at.1, content).await;
        let second = h.store(&second).await;
        {
            let mut db = h.node.chain_db.write().await;
            db.rollback_to_point(&point(tip)).expect("cut");
        }
        let blocks = vec![first_at.1, *second.hash()];
        h.node
            .apply_fork_switch_plan(None, tip.1, SlotNo(tip.0), Vec::new(), blocks)
            .await;
        h.assert_halted_at(&second, first_at, why).await;
    }
}

/// The header breaks a Leios rule: refused before the ledger sees it, and the peer is reported.
#[tokio::test(flavor = "multi_thread")]
async fn a_header_that_breaks_a_leios_rule_is_invalid() {
    let too_big = Content {
        announces: Some(40_001),
        ..PLAIN
    };
    for (what, content) in [("too young", CERTIFIES), ("too big", too_big)] {
        let (mut h, tip) = harness().await;
        let cbor = h.next(tip.0 + 1, 2, tip.1, content).await;
        let block = h.decode(&cbor).unwrap();
        assert!(
            content.announces.is_some() || block.slot().0 < tip.0 + GAP,
            "control: {what}"
        );
        assert_invalid(&mut h, &cbor, tip, what).await;
    }
    // The predecessor announces nothing.
    let (mut h, tip) = harness().await;
    let plain = h.next(tip.0 + 1, 2, tip.1, PLAIN).await;
    let plain = h.deliver(&plain).await;
    let tip = (plain.slot().0, *plain.hash());
    assert_eq!(h.ledger_tip_point().await, point(tip), "control: applied");
    let cbor = h.next(tip.0 + GAP, 3, tip.1, CERTIFIES).await;
    assert_invalid(&mut h, &cbor, tip, "not announced").await;
}

async fn assert_invalid(h: &mut Harness, cbor: &[u8], tip: At, what: &str) {
    let block = h.deliver(cbor).await;
    assert_eq!(h.ledger_tip_point().await, point(tip), "{what}");
    assert!(h.is_marked_invalid(block.hash()).await, "{what}");
    assert!(h.node.ledger_halted().is_none(), "{what}");
    let (_, kind) = h.peer_rx.try_recv().expect("the peer is reported");
    assert!(matches!(kind, PeerFailureKind::ProtocolFault(_)), "{what}");
}

/// The header and the body disagree about the certificate: the peer is reported, and the hash can
/// still be adopted from another.
#[tokio::test(flavor = "multi_thread")]
async fn a_body_that_does_not_match_the_flag_is_not_stored() {
    for flag in [true, false] {
        let (mut h, tip) = harness().await;
        let content = Content {
            flag,
            cert: !flag,
            ..PLAIN
        };
        let cbor = h.next(tip.0 + GAP, 2, tip.1, content).await;
        let block = h.deliver(&cbor).await;
        assert_eq!(h.ledger_tip_point().await, point(tip));
        assert!(!h.is_marked_invalid(block.hash()).await);
        assert!(!h.node.chain_db.read().await.has_block(block.hash()));
        assert!(h.node.ledger_halted().is_none());
        assert!(h.peer_rx.try_recv().is_ok(), "the peer is reported");
    }
}
