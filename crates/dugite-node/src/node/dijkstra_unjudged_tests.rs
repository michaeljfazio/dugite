//! Dijkstra blocks that dugite cannot apply though they may be valid, on every path that applies
//! blocks: nobody is to blame, the block stays stored, and its hash is not held to be invalid.
//!
//! One with a transaction that dugite has no rule for halts the node. One with a valid Leios
//! certificate stands for the transactions of an endorser block, which this node does not have: the
//! chain ends before it, and the node goes on. A block that breaks a rule, and be it that the
//! certificate is not valid, is refused as any other.
//!
//! The blocks are signed by the harness's pool, on a chain that starts at protocol version 12.

use dugite_crypto::leios;
use dugite_primitives::block::{
    Block, BlockHeader, DijkstraBlockCerts, EbReferencesAnnouncement, HeaderProtocol, LeiosCert,
    OperationalCert, Point, ProtocolVersion, VrfOutput,
};
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224_tagged, blake2b_256, Hash32};
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{
    ExUnits, PlutusData, Redeemer, RedeemerTag, Transaction, TransactionInput,
};
use dugite_primitives::value::AssetName;
use dugite_serialization::{encode_block, encode_dijkstra_block_body, into_dijkstra_header};

use super::connection_lifecycle::PeerFailureKind;
use super::era_tag_tests::{wire_block_no, Harness};
use crate::config::NodeConfig;

const PV: u64 = 12;
/// The slots from an announcement to its certificate, for the shipped Dijkstra genesis and a slot
/// of one second.
const GAP: u64 = 14;

/// The seed of the key that the harness's pool votes with. It has the only seat.
const VOTER: [u8; 32] = [0xb1; 32];

type At = (u64, Hash32);

/// What a block holds.
#[derive(Clone, Copy, Default)]
struct Content {
    announces: Option<u32>,
    flag: bool,
    cert: Option<Cert>,
    runs_v4: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Cert {
    Valid,
    /// The seat's vote on another block.
    Bad,
}

const PLAIN: Content = Content {
    announces: None,
    flag: false,
    cert: None,
    runs_v4: false,
};
const ANNOUNCES: Content = Content {
    announces: Some(1_000),
    ..PLAIN
};
const CERTIFIES: Content = Content {
    flag: true,
    cert: Some(Cert::Valid),
    ..PLAIN
};
const CERTIFIES_BADLY: Content = Content {
    cert: Some(Cert::Bad),
    ..CERTIFIES
};

/// A transaction that dugite cannot judge.
const RUNS_V4: Content = Content {
    runs_v4: true,
    ..PLAIN
};

/// It mints with a PlutusV4 script. Nothing else about it is valid: it is not looked at.
fn runs_v4() -> Transaction {
    let script = vec![0x46, 1, 0, 0, 0x22, 0x20, 1];
    let mut tx = Transaction::empty_with_hash(Hash32::ZERO);
    tx.era = Era::Dijkstra;
    tx.body.inputs = vec![TransactionInput {
        transaction_id: Hash32::from_bytes([0x5a; 32]),
        index: 0,
    }];
    let policy = blake2b_224_tagged(4, &script);
    let asset = [(AssetName(b"T".to_vec()), 1)].into();
    tx.body.mint.insert(policy, asset);
    tx.witness_set.plutus_v4_scripts = vec![script];
    tx.witness_set.redeemers = vec![Redeemer {
        tag: RedeemerTag::Mint,
        index: 0,
        data: PlutusData::Integer(0.into()),
        ex_units: ExUnits { mem: 1, steps: 1 },
    }];
    tx
}

fn point(p: At) -> Point {
    Point::Specific(SlotNo(p.0), p.1)
}

fn config(_: &std::path::Path) -> NodeConfig {
    let genesis = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../config/preview/dijkstra-genesis.json");
    NodeConfig {
        shelley_genesis_file: Some("shelley-genesis.json".into()),
        dijkstra_genesis_file: Some(genesis.to_str().expect("a UTF-8 path").into()),
        network_magic: Some(42),
        ..NodeConfig::default()
    }
}

async fn harness() -> (Harness, At) {
    harness_with(40).await
}

async fn harness_with(k: u64) -> (Harness, At) {
    let storage = dugite_storage::StorageConfig::default();
    let mut h = Harness::new_with_config(PV, k, storage, |g| g, config).await;
    seat_the_committee(&mut h).await;
    let first = h.next(1, 1, Hash32::ZERO, ANNOUNCES).await;
    let first = h.deliver(&first).await;
    let tip = (first.slot().0, *first.hash());
    assert_eq!(h.ledger_tip_point().await, point(tip), "control: applied");
    assert_eq!(h.ledger_era().await, Era::Dijkstra);
    (h, tip)
}

async fn seat_the_committee(h: &mut Harness) {
    {
        let mut ls = h.node.ledger_state.write().await;
        let snapshots = &mut ls.epochs.snapshots;
        for snapshot in [&mut snapshots.set, &mut snapshots.mark] {
            let snapshot = snapshot.as_mut().expect("a snapshot");
            snapshot.leios_committee_size = 600;
            snapshot.leios_max_key_age = 95;
            let pools = std::sync::Arc::make_mut(&mut snapshot.pool_params);
            let pool = pools.get_mut(&h.creds.pool_id).expect("the pool");
            pool.bls_key = Some(dugite_ledger::state::RegisteredBlsKey::Active {
                public_key: leios::key_with_proof(&VOTER).0,
                registered_in: dugite_primitives::time::EpochNo(0),
            });
        }
    }
    h.node
        .reanchor_ledger_seq("the state with the committee")
        .await;
    h.node.consensus.set_strict_verification(true);
    h.node.consensus.max_major_prot_ver = PV;
    let ledger = h.node.ledger_state.read().await.dijkstra_genesis.is_some();
    assert!(ledger, "control: the ledger has the genesis");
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
            leios: content.cert.map(|cert| {
                let signed = match cert {
                    Cert::Valid => prev_hash,
                    Cert::Bad => Hash32::from_bytes([0xeb; 32]),
                };
                let secret = leios::secret_of_seed(&VOTER);
                LeiosCert {
                    signers: vec![0x80],
                    signature: leios::sign(&secret, signed.as_ref()).expect("signs").into(),
                }
            }),
            peras: None,
        };
        let transactions = Vec::from_iter(content.runs_v4.then(runs_v4));
        let body = encode_dijkstra_block_body(&transactions, &certs);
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
        block.transactions = transactions;
        block.dijkstra = Some(Box::new(certs));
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
    async fn assert_halted_at(&mut self, block: &Block, tip: At) {
        let halted = self.node.ledger_halted().expect("the node halts");
        let slot = block.slot().0.to_string();
        for words in ["a PlutusV4 script", slot.as_str(), "Upgrade the node"] {
            assert!(halted.contains(words), "`{words}` in: {halted}");
        }
        assert_eq!(self.ledger_tip_point().await, point(tip));
        assert!(!self.is_marked_invalid(block.hash()).await);
        assert!(self.node.chain_db.read().await.has_block(block.hash()));
        assert!(self.peer_rx.try_recv().is_err(), "nobody is reported");
    }

    /// The chain and the ledger end at `tip`, before `block`. That is held against nobody, the
    /// block stays stored, and the node goes on: with a block of another chain, if there is one.
    async fn assert_waits_before(&mut self, block: &Block, tip: At, path: &str) {
        let tips = (
            self.ledger_tip_point().await,
            self.chain_db_tip_point().await,
        );
        assert_eq!(tips, (point(tip), point(tip)), "{path}");
        assert!(self.node.ledger_halted().is_none(), "{path}");
        assert!(
            self.node.chain_db.read().await.has_block(block.hash()),
            "{path}"
        );
        assert!(
            self.is_marked_invalid(block.hash()).await,
            "{path}: kept out"
        );
        {
            let handle = self.node.chain_sel_handle.as_ref().expect("chain sel");
            let cache = handle.invalid_cache.read().await;
            assert_eq!(cache.refuted(block.hash()), None, "{path}: not invalid");
        }
        // The chain after it ends no session either, and is not selected.
        // `next` counts from 1.
        let block_no = block.block_number().0 + 1;
        let at = (block.slot().0, *block.hash());
        let after = self.next(at.0 + 1, block_no + 1, at.1, PLAIN).await;
        self.deliver(&after).await;
        assert_eq!(self.ledger_tip_point().await, point(tip), "{path}");
        let other = self.next(at.0 + 1, block_no, tip.1, PLAIN).await;
        let other = self.deliver(&other).await;
        let other = point((other.slot().0, *other.hash()));
        let tips = (
            self.ledger_tip_point().await,
            self.chain_db_tip_point().await,
        );
        assert_eq!(tips, (other.clone(), other), "{path}");
        assert!(self.peer_rx.try_recv().is_err(), "{path}: nobody");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delivered_block_without_a_rule_halts_the_node() {
    let (mut h, tip) = harness().await;
    let cbor = h.next(tip.0 + 1, 2, tip.1, RUNS_V4).await;
    let block = h.deliver(&cbor).await;
    h.assert_halted_at(&block, tip).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stored_block_without_a_rule_halts_the_gap_bridge() {
    let (mut h, tip) = harness().await;
    let cbor = h.next(tip.0 + 1, 2, tip.1, RUNS_V4).await;
    let block = h.store(&cbor).await;
    let at = (block.slot().0, *block.hash());
    assert!(!h.node.handle_ledger_rollback(&point(at)).await);
    h.assert_halted_at(&block, tip).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stored_block_without_a_rule_halts_the_startup_replay() {
    let (mut h, tip) = harness().await;
    let cbor = h.next(tip.0 + 1, 2, tip.1, RUNS_V4).await;
    let block = h.store(&cbor).await;
    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    h.node.replay_ledger_from_storage(shutdown_rx).await;
    h.assert_halted_at(&block, tip).await;
}

/// Whichever path meets the block first. A start is the replay of the stored blocks.
#[tokio::test(flavor = "multi_thread")]
async fn a_chain_waits_before_a_valid_certificate_without_its_endorser_block() {
    let (mut h, tip) = harness().await;
    let cbor = h.next(tip.0 + GAP, 2, tip.1, CERTIFIES).await;
    let block = h.deliver(&cbor).await;
    h.assert_waits_before(&block, tip, "delivered").await;

    let (mut h, tip) = harness().await;
    let cbor = h.next(tip.0 + GAP, 2, tip.1, CERTIFIES).await;
    let block = h.store(&cbor).await;
    let at = point((block.slot().0, *block.hash()));
    assert!(!h.node.handle_ledger_rollback(&at).await);
    h.assert_waits_before(&block, tip, "gap bridge").await;

    let (mut h, tip) = harness().await;
    let cbor = h.next(tip.0 + GAP, 2, tip.1, CERTIFIES).await;
    let block = h.store(&cbor).await;
    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    h.node.replay_ledger_from_storage(shutdown_rx).await;
    h.assert_waits_before(&block, tip, "startup replay").await;
}

/// The chunk files hold the one final chain, so the node cannot go on without a block of it. They
/// are replayed without the witnesses, and a new import of the database would not help.
#[tokio::test(flavor = "multi_thread")]
async fn a_certificate_in_a_chunk_file_asks_for_an_upgrade() {
    let (h, tip) = harness().await;
    let cbor = h.next(tip.0 + GAP, 2, tip.1, CERTIFIES).await;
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
    assert!(h.node.halt_for_an_upgrade(&error));
    let halted = h.node.ledger_halted().expect("halted");
    assert!(halted.contains("Upgrade the node"), "{halted}");
    assert!(halt(error).remedy().starts_with("Upgrade the node"));
    let other = dugite_ledger::state::LedgerError::BlockBodyUnmeasurable;
    assert!(halt(other).remedy().contains("mithril-import"), "control");
}

/// The chain goes on after `tip` with a block that announces an endorser block and one with
/// `content`, and the node switches to it. Returns the two.
async fn switch_to_a_fork_that_ends_in(h: &mut Harness, tip: At, content: Content) -> (At, Block) {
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
    (first_at, second)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fork_without_a_rule_halts_the_switch_to_it() {
    let (mut h, tip) = harness().await;
    let (first, second) = switch_to_a_fork_that_ends_in(&mut h, tip, RUNS_V4).await;
    h.assert_halted_at(&second, first).await;
}

/// The part of the fork before the certificate is better than what the node had.
#[tokio::test(flavor = "multi_thread")]
async fn a_switch_to_a_fork_waits_before_a_valid_certificate() {
    let (mut h, tip) = harness().await;
    let (first, second) = switch_to_a_fork_that_ends_in(&mut h, tip, CERTIFIES).await;
    h.assert_waits_before(&second, first, "fork").await;
}

/// A slot leader can put any certificate into its block. One that is not valid makes the block
/// invalid, whichever path meets it: the node goes on at the parent, and whoever delivered the block
/// is held to it.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_with_a_bad_certificate_is_invalid() {
    let (mut h, tip) = harness().await;
    let bad = h.next(tip.0 + GAP, 2, tip.1, CERTIFIES_BADLY).await;
    let bad = h.deliver(&bad).await;
    assert_eq!(h.ledger_tip_point().await, point(tip));
    assert!(h.is_marked_invalid(bad.hash()).await);
    assert!(h.node.ledger_halted().is_none());
    // The next block of the chain finds the node as it was.
    let next = h.next(tip.0 + GAP, 2, tip.1, PLAIN).await;
    let next = h.deliver(&next).await;
    let next = (next.slot().0, *next.hash());
    assert_eq!(h.ledger_tip_point().await, point(next));
    let server = "127.0.0.1:3001".parse().unwrap();
    // With diffusion pipelining a relay may pass on one such block, and only one.
    super::deferred_phase2_tests::assert_forgiven_once(&mut h, server, &bad).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stored_block_with_a_bad_certificate_is_invalid() {
    for path in ["gap bridge", "startup replay"] {
        let (mut h, tip) = harness().await;
        let bad = h.next(tip.0 + GAP, 2, tip.1, CERTIFIES_BADLY).await;
        let bad = h.store(&bad).await;
        if path == "gap bridge" {
            let at = point((bad.slot().0, *bad.hash()));
            assert!(!h.node.handle_ledger_rollback(&at).await);
        } else {
            let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
            h.node.replay_ledger_from_storage(shutdown_rx).await;
        }
        assert_eq!(h.ledger_tip_point().await, point(tip), "{path}");
        assert!(h.is_marked_invalid(bad.hash()).await, "{path}");
        assert!(h.node.ledger_halted().is_none(), "{path}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fork_with_a_bad_certificate_is_invalid() {
    let (mut h, tip) = harness().await;
    let (first, second) = switch_to_a_fork_that_ends_in(&mut h, tip, CERTIFIES_BADLY).await;
    let ledger = h.ledger_tip_point().await;
    assert!([point(tip), point(first)].contains(&ledger), "{ledger}");
    assert!(h.is_marked_invalid(second.hash()).await);
    assert!(h.node.ledger_halted().is_none());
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
            cert: (!flag).then_some(Cert::Valid),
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

/// The blocks after a certificate are stored and count as the selected chain when a node starts,
/// though it never applied them. So a node that stopped while it waited starts again at its tip,
/// with nothing in memory to roll back. A switch to a chain that branches off up to k blocks
/// before goes on from the snapshot that is kept for that ([`super::start_point::Keep::older`]).
#[tokio::test(flavor = "multi_thread")]
async fn a_node_restarted_before_a_certificate_can_still_switch_to_an_older_fork() {
    const K: u64 = 3;
    let (mut h, first) = harness_with(K).await;
    let mut chain = vec![first];
    for block_no in 2..=6 {
        let prev = *chain.last().unwrap();
        let content = if block_no == 6 { ANNOUNCES } else { PLAIN };
        let block = h.next(prev.0 + 1, block_no, prev.1, content).await;
        let block = h.deliver(&block).await;
        chain.push((block.slot().0, *block.hash()));
        h.node.run_background_maintenance().await;
        if block_no == 3 {
            h.node.save_ledger_snapshot().await;
        }
    }
    let tip = chain[5];
    assert_eq!(h.ledger_tip_point().await, point(tip), "control");
    // The certificate, and more than k blocks after it.
    let mut prev = tip;
    for block_no in 7..=7 + K {
        let (from, content) = match block_no {
            7 => (prev.0 + GAP, CERTIFIES),
            _ => (prev.0 + 1, PLAIN),
        };
        let block = h.next(from, block_no, prev.1, content).await;
        let block = h.store(&block).await;
        prev = (block.slot().0, *block.hash());
    }
    super::restart_rollback_tests::graceful_stop(&h).await;
    let image = tempfile::tempdir().expect("tempdir");
    super::startup_replay_tests::copy_crash_image(h.dir.path(), image.path());
    drop(h);

    let _supported = dugite_serialization::supported::for_tests::support_dijkstra();
    let node = super::era_tag_tests::try_build_node_with_config(
        image.path(),
        dugite_storage::StorageConfig::default(),
        config(image.path()),
    )
    .expect("starts");
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    let (peer_tx, peer_rx) = tokio::sync::mpsc::channel(16);
    let creds = super::era_tag_tests::pool_credentials().0;
    let mut h = Harness {
        node,
        creds,
        tx,
        peer_rx,
        dir: image,
    };
    h.node.fetched_blocks_rx = Some(rx);
    h.node.peer_failure_tx = Some(peer_tx);
    h.node.consensus.set_strict_verification(true);
    h.node.consensus.max_major_prot_ver = PV;
    let start = h.ledger_tip_point().await;
    assert_eq!(start, point(tip), "control: nothing below it is in memory");
    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    if !h.node.replay_ledger_from_storage(shutdown_rx).await {
        h.node.reanchor_ledger_seq("startup replay complete").await;
    }
    let tips = (h.ledger_tip_point().await, h.chain_db_tip_point().await);
    assert_eq!(tips, (point(tip), point(tip)), "it waits again");

    // k blocks go, k + 1 come.
    let mut prev = chain[2];
    for (i, block_no) in (4..=4 + K).enumerate() {
        let from = if i == 0 { tip.0 + 1 } else { prev.0 + 1 };
        let block = h.next(from, block_no, prev.1, PLAIN).await;
        let block = h.deliver(&block).await;
        prev = (block.slot().0, *block.hash());
    }
    let tips = (h.ledger_tip_point().await, h.chain_db_tip_point().await);
    assert_eq!(tips, (point(prev), point(prev)), "the longer chain");
    assert!(h.node.ledger_halted().is_none());
}
