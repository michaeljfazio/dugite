//! Dijkstra blocks that the node does not apply, on every path that applies blocks.
//!
//! One with a valid Leios certificate stands for the transactions of an endorser block. Until this
//! node has them the chain ends before the block, and the node goes on. A block that breaks a rule,
//! be it in the certificate or in a transaction with scripts, is refused as any other.
//!
//! The blocks are signed by the harness's pool, on a chain that starts at protocol version 12.

use dugite_crypto::leios;
use dugite_primitives::block::{
    Block, BlockHeader, DijkstraBlockCerts, EbReferencesAnnouncement, HeaderProtocol, LeiosCert,
    OperationalCert, Point, ProtocolVersion, VrfOutput,
};
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224_tagged, blake2b_256, Hash32};
use dugite_primitives::leios::{EbReference, LeiosPoint};
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{
    ExUnits, PlutusData, Redeemer, RedeemerTag, Transaction, TransactionInput,
};
use dugite_primitives::value::AssetName;
use dugite_serialization::{encode_block, encode_dijkstra_block_body, into_dijkstra_header};
use dugite_storage::EndorserBlocks;
use futures::FutureExt;

use super::connection_lifecycle::PeerFailureKind;
use super::era_tag_tests::{wire_block_no, Harness};
use super::startup_replay_tests::{output_to, signed_spend, spender};
use crate::config::NodeConfig;

#[path = "leios/tests.rs"]
mod endorser_block_protocols;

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
    announces: Option<Announced>,
    flag: bool,
    cert: Option<Cert>,
    runs_v4: bool,
}

#[derive(Clone, Copy)]
enum Announced {
    /// [`payments`].
    Payments,
    /// The first of them only.
    Payment,
    /// One with something in it that is no transaction.
    Garbage,
    /// [`runs_v4`], valid before this slot.
    RunsV4(u64),
    OfSize(u32),
}

impl Announced {
    fn announcement(self) -> EbReferencesAnnouncement {
        let (hash, size) = match self {
            Self::OfSize(size) => (Hash32::from_bytes([0xeb; 32]), size),
            _ => {
                let (body, _) = self.endorser_block();
                (blake2b_256(&body), body.len() as u32)
            }
        };
        EbReferencesAnnouncement { hash, size }
    }

    /// The body, and the transactions.
    fn endorser_block(self) -> (Vec<u8>, Vec<Vec<u8>>) {
        let transactions = match self {
            Self::Payments => payments().each_ref().map(in_a_block).to_vec(),
            Self::Payment => vec![in_a_block(&payments()[0])],
            Self::Garbage => vec![vec![0x01]],
            Self::RunsV4(before) => {
                let mut tx = runs_v4();
                tx.body.ttl = Some(SlotNo(before));
                vec![in_a_block(&tx)]
            }
            Self::OfSize(_) => unreachable!("nobody has it"),
        };
        let references = transactions.iter().map(|tx| EbReference {
            tx_hash: blake2b_256(tx),
            size: tx.len() as u32,
        });
        let body = dugite_serialization::encode_endorser_block(&Vec::from_iter(references));
        (body, transactions)
    }
}

/// What the ledger of the harness has for [`payments`].
fn funds() -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([0xf0; 32]),
        index: 0,
    }
}

fn output_of(tx: &Transaction) -> TransactionInput {
    TransactionInput {
        transaction_id: tx.hash,
        index: 0,
    }
}

/// One spends [`funds`], the next one its output, and so on. The first two are in the endorser
/// block.
fn chained<const N: usize>() -> [Transaction; N] {
    let (mut input, mut coin) = (funds(), 10_000_000);
    std::array::from_fn(|_| {
        let mut tx = signed_spend(&spender(), input.clone(), coin);
        tx.era = Era::Dijkstra;
        input = output_of(&tx);
        coin -= 400_000;
        tx
    })
}

fn payments() -> [Transaction; 2] {
    chained()
}

/// Its bytes in a block.
fn in_a_block(tx: &Transaction) -> Vec<u8> {
    let certs = DijkstraBlockCerts {
        leios: None,
        peras: None,
    };
    let body = encode_dijkstra_block_body(std::slice::from_ref(tx), &certs);
    body[2..body.len() - 2].to_vec()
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
    announces: Some(Announced::Payments),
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

/// A transaction that runs a script and spends what is not there.
const RUNS_V4: Content = Content {
    runs_v4: true,
    ..PLAIN
};

/// It mints with a PlutusV4 script. Its input does not exist.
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
    harness_that_starts_with(k, ANNOUNCES).await
}

async fn harness_that_starts_with(k: u64, content: Content) -> (Harness, At) {
    let storage = dugite_storage::StorageConfig::default();
    let mut h = Harness::new_with_config(PV, k, storage, |g| g, config).await;
    seat_the_committee(&mut h).await;
    let first = h.next(1, 1, Hash32::ZERO, content).await;
    let first = h.deliver(&first).await;
    let tip = (first.slot().0, *first.hash());
    assert_eq!(h.ledger_tip_point().await, point(tip), "control: applied");
    assert_eq!(h.ledger_era().await, Era::Dijkstra);
    (h, tip)
}

async fn seat_the_committee(h: &mut Harness) {
    {
        let mut ls = h.node.ledger_state.write().await;
        let output = output_to(&spender(), 10_000_000);
        ls.utxo.utxo_set.insert(funds(), output);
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
        let announcement = content.announces.map(Announced::announcement);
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

    async fn is_waiting(&self, block: &Block) -> bool {
        let db = self.node.chain_db.read().await;
        db.parked().contains(block.hash())
    }

    /// The endorser block that the block at `slot` announces arrives, and the run loop is told.
    async fn endorser_block_arrives(&mut self, slot: u64, of: Announced) {
        let store = self.node.endorser_blocks.clone().expect("a store");
        let mut completions = store.completions();
        let (body, transactions) = of.endorser_block();
        let hash = of.announcement().hash;
        let slot = SlotNo(slot);
        let point = LeiosPoint { slot, hash };
        let _ = store.put_body(point, &body).expect("stored");
        // One that the start asked for.
        self.node.reselect.take();
        self.node.release_waiting_blocks().await;
        assert!(!self.node.reselect.take(), "not without the transactions");
        assert!(!completions.has_changed().unwrap());
        for (index, tx) in transactions.iter().enumerate() {
            let _ = store.put_transactions(point, &[(index, tx)]).unwrap();
        }
        assert!(completions.changed().now_or_never().is_some());
        self.node.release_waiting_blocks().await;
        if self.node.reselect.take() {
            self.node.reprocess_stored_blocks().await;
        }
    }

    /// Both tips are `at`, and the ledger has what `payments` leave if they are `applied`.
    async fn assert_at(&self, at: At, applied: bool, what: &str) {
        let tips = (
            self.ledger_tip_point().await,
            self.chain_db_tip_point().await,
        );
        assert_eq!(tips, (point(at), point(at)), "{what}");
        let ledger = self.node.ledger_state.read().await;
        let has = |output| ledger.utxo.utxo_set.lookup(&output).is_some();
        let [first, second] = payments();
        let left = [
            has(funds()),
            has(output_of(&first)),
            has(output_of(&second)),
        ];
        assert_eq!(left, [!applied, false, applied], "{what}");
        assert!(self.node.ledger_halted().is_none(), "{what}");
    }

    /// `block` comes to the node, whose tip is its parent.
    async fn meet(&mut self, cbor: &[u8], path: &str) -> Block {
        if path == "delivered" {
            return self.deliver(cbor).await;
        }
        let parent = self.ledger_tip_point().await;
        let block = self.store(cbor).await;
        let at = point((block.slot().0, *block.hash()));
        match path {
            "gap bridge" => {
                self.node.handle_ledger_rollback(&at).await;
            }
            "startup replay" => {
                let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
                if !self.node.replay_ledger_from_storage(shutdown_rx).await {
                    self.node.reanchor_ledger_seq("startup replay").await;
                }
            }
            "fork" => {
                let mut db = self.node.chain_db.write().await;
                db.rollback_to_point(&parent).expect("cut");
                drop(db);
                self.node.reprocess_stored_blocks().await;
            }
            _ => unreachable!(),
        }
        block
    }

    /// The block is invalid, the ledger is at `tip`, and the node goes on.
    async fn assert_refused(&mut self, block: &Block, tip: At) {
        assert!(self.node.ledger_halted().is_none());
        assert_eq!(self.ledger_tip_point().await, point(tip));
        let handle = self.node.chain_sel_handle.as_ref().expect("chain sel");
        let cache = handle.invalid_cache.read().await;
        assert!(cache.refuted(block.hash()).is_some(), "invalid");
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
        assert!(self.is_waiting(block).await, "{path}: kept out");
        assert!(!self.is_marked_invalid(block.hash()).await, "{path}");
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
async fn a_delivered_block_with_an_invalid_script_transaction_is_refused() {
    let (mut h, tip) = harness().await;
    let cbor = h.next(tip.0 + 1, 2, tip.1, RUNS_V4).await;
    let block = h.deliver(&cbor).await;
    h.assert_refused(&block, tip).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_gap_bridge_refuses_an_invalid_script_transaction() {
    let (mut h, tip) = harness().await;
    let cbor = h.next(tip.0 + 1, 2, tip.1, RUNS_V4).await;
    let block = h.store(&cbor).await;
    let at = (block.slot().0, *block.hash());
    assert!(!h.node.handle_ledger_rollback(&point(at)).await);
    h.assert_refused(&block, tip).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_startup_replay_refuses_an_invalid_script_transaction() {
    let (mut h, tip) = harness().await;
    let cbor = h.next(tip.0 + 1, 2, tip.1, RUNS_V4).await;
    let block = h.store(&cbor).await;
    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    h.node.replay_ledger_from_storage(shutdown_rx).await;
    h.assert_refused(&block, tip).await;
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

const PATHS: [&str; 4] = ["delivered", "gap bridge", "startup replay", "fork"];

/// The endorser block comes after the block that certifies it, or before.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_is_applied_as_soon_as_its_endorser_block_is_there() {
    for path in PATHS {
        for late in [true, false] {
            let what = format!("{path}, late: {late}");
            let (mut h, tip) = harness().await;
            if !late {
                h.endorser_block_arrives(tip.0, Announced::Payments).await;
            }
            h.assert_at(tip, false, &what).await;
            let cbor = h.next(tip.0 + GAP, 2, tip.1, CERTIFIES).await;
            let block = h.meet(&cbor, path).await;
            assert_eq!(h.is_waiting(&block).await, late, "{what}");
            if late {
                h.assert_at(tip, false, &what).await;
                let hash = Announced::Payments.announcement().hash;
                let slot = SlotNo(tip.0);
                let store = h.node.endorser_blocks.as_ref().unwrap();
                // On arrival the certificate is verified. A stored block only claims it.
                let certified = store.is_certified(LeiosPoint { slot, hash });
                assert_eq!(certified, path == "delivered", "{what}");
                // Another one does not help.
                h.endorser_block_arrives(tip.0 + 1, Announced::Payments)
                    .await;
                h.assert_at(tip, false, &what).await;
                h.endorser_block_arrives(tip.0, Announced::Payments).await;
            }
            let at = (block.slot().0, *block.hash());
            h.assert_at(at, true, &what).await;
            assert!(!h.is_waiting(&block).await, "{what}");
            let hash = Announced::Payments.announcement().hash;
            let slot = SlotNo(tip.0);
            let store = h.node.endorser_blocks.as_ref().unwrap();
            assert!(store.is_certified(LeiosPoint { slot, hash }), "{what}");
            assert!(h.peer_rx.try_recv().is_err(), "{what}: nobody is reported");
        }
    }
}

/// The running node notices by itself that an endorser block is complete, before its run loop
/// starts and later.
#[test]
fn the_running_node_applies_a_block_when_its_endorser_block_arrives() {
    super::empty_topology_tests::with_hang_guard("endorser_block_arrives", || async {
        for wait in [0, 5] {
            let (mut h, tip) = harness().await;
            let block = h.next(tip.0 + GAP, 2, tip.1, CERTIFIES).await;
            let block = h.deliver(&block).await;
            assert!(h.is_waiting(&block).await);
            let (store, ledger) = (h.node.endorser_blocks.clone(), h.node.ledger_state.clone());
            let applied = async {
                tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
                put(&store.unwrap(), tip.0, Announced::Payments);
                let at = point((block.slot().0, *block.hash()));
                while ledger.read().await.tip.point != at {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            };
            tokio::select! {
                r = h.node.run() => panic!("Node::run returned: {r:?}"),
                () = applied => {}
                () = tokio::time::sleep(std::time::Duration::from_secs(30)) => {
                    panic!("the block still waits, put after {wait} s")
                }
            }
        }
    });
}

fn put(store: &dugite_storage::LeiosDb, slot: u64, of: Announced) {
    let (body, transactions) = of.endorser_block();
    let hash = of.announcement().hash;
    let slot = SlotNo(slot);
    let point = LeiosPoint { slot, hash };
    let _ = store.put_body(point, &body).expect("stored");
    for (index, tx) in transactions.iter().enumerate() {
        let _ = store.put_transactions(point, &[(index, tx)]).unwrap();
    }
}

/// The node goes on with another chain while a block waits, and takes the one with that block when
/// it can, if it is the better one by then. A switch away from it undoes the endorser block.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_switches_to_the_chain_with_the_endorser_block_and_away_from_it() {
    let (mut h, tip) = harness().await;
    let certifying = h.next(tip.0 + GAP, 2, tip.1, CERTIFIES).await;
    let certifying = h.deliver(&certifying).await;
    let certifying = (certifying.slot().0, *certifying.hash());
    let after = h.next(certifying.0 + 1, 3, certifying.1, PLAIN).await;
    let after = h.deliver(&after).await;
    h.assert_at(tip, false, "waits").await;
    let other = h.next(certifying.0 + 1, 2, tip.1, PLAIN).await;
    let other = h.deliver(&other).await;
    let other = (other.slot().0, *other.hash());
    h.assert_at(other, false, "goes on").await;

    h.endorser_block_arrives(tip.0, Announced::Payments).await;
    let after = (after.slot().0, *after.hash());
    h.assert_at(after, true, "the longer chain").await;

    let mut prev = other;
    for block_no in 3..=4 {
        let block = h.next(prev.0 + 1, block_no, prev.1, PLAIN).await;
        let block = h.deliver(&block).await;
        prev = (block.slot().0, *block.hash());
    }
    h.assert_at(prev, false, "the other one is longer").await;
    for block_no in 4..=5 {
        let parent = if block_no == 4 { after } else { prev };
        let block = h.next(prev.0 + 1, block_no, parent.1, PLAIN).await;
        let block = h.deliver(&block).await;
        prev = (block.slot().0, *block.hash());
    }
    h.assert_at(prev, true, "and back").await;
}

/// A longer chain that contains a block which waits does not take the node off its own chain, not
/// for a moment either: nobody is served a block that the node cannot apply.
#[tokio::test(flavor = "multi_thread")]
async fn a_longer_chain_with_a_block_that_waits_is_not_selected() {
    let (mut h, tip) = harness().await;
    let good = h.next(tip.0 + 1, 2, tip.1, PLAIN).await;
    let good = h.deliver(&good).await;
    let good = (good.slot().0, *good.hash());
    h.assert_at(good, false, "control").await;
    let certifying = h.next(tip.0 + GAP, 2, tip.1, CERTIFIES).await;
    let certifying = h.store(&certifying).await;
    let after = h
        .next(certifying.slot().0 + 1, 3, *certifying.hash(), PLAIN)
        .await;
    let after = h.store(&after).await;
    let handle = h.node.chain_sel_handle.clone().expect("chain sel");
    let selected = handle.reprocess_loe().await.expect("runs");
    assert!(
        matches!(selected, dugite_storage::AddBlockResult::StoredAsFork),
        "{selected:?}"
    );
    h.assert_at(good, false, "stays").await;
    h.endorser_block_arrives(tip.0, Announced::Payments).await;
    let after = (after.slot().0, *after.hash());
    h.assert_at(after, true, "the longer chain").await;
}

/// Without the endorser block, on arrival. The peer that sent it is held to it as if the block had
/// been applied.
#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_block_that_is_invalid_is_refused_when_it_arrives() {
    for (slot, content) in [(GAP, CERTIFIES_BADLY), (1, CERTIFIES)] {
        let (mut h, tip) = harness().await;
        let cbor = h.next(tip.0 + slot, 2, tip.1, content).await;
        let block = h.deliver(&cbor).await;
        assert!(h.is_waiting(&block).await, "control");
        assert!(h.is_marked_invalid(block.hash()).await);
        assert_eq!(h.ledger_tip_point().await, point(tip));
        if slot == GAP {
            let hash = Announced::Payments.announcement().hash;
            let slot = SlotNo(tip.0);
            let store = h.node.endorser_blocks.as_ref().unwrap();
            assert!(!store.is_certified(LeiosPoint { slot, hash }));
        }
    }
}

/// A shorter chain is not taken because its endorser block arrives.
#[tokio::test(flavor = "multi_thread")]
async fn an_endorser_block_for_a_shorter_chain_changes_nothing() {
    let (mut h, tip) = harness().await;
    let certifying = h.next(tip.0 + GAP, 2, tip.1, CERTIFIES).await;
    let certifying = h.deliver(&certifying).await;
    let mut prev = tip;
    for block_no in 2..=3 {
        let from = certifying.slot().0 + 1;
        let block = h.next(from.max(prev.0 + 1), block_no, prev.1, PLAIN).await;
        let block = h.deliver(&block).await;
        prev = (block.slot().0, *block.hash());
    }
    h.assert_at(prev, false, "control").await;
    h.endorser_block_arrives(tip.0, Announced::Payments).await;
    h.assert_at(prev, false, "stays").await;
}

/// The transactions of the endorser block leave the mempool as those of the block do. One that
/// spends an output of theirs stays.
#[tokio::test(flavor = "multi_thread")]
async fn the_mempool_loses_what_the_endorser_block_has() {
    for path in ["delivered", "fork"] {
        let (mut h, tip) = harness().await;
        let pool = h.node.mempool.clone();
        let pooled = chained::<3>();
        for tx in &pooled {
            pool.add_tx(tx.hash, tx.clone(), 300).expect("pooled");
        }
        h.endorser_block_arrives(tip.0, Announced::Payments).await;
        let cbor = h.next(tip.0 + GAP, 2, tip.1, CERTIFIES).await;
        h.meet(&cbor, path).await;
        let left = pooled.each_ref().map(|tx| pool.contains(&tx.hash));
        assert_eq!(left, [false, false, true], "{path}");
    }
}

/// What a quorum certified has to apply. If it does not, something is wrong with this node: it
/// stops and says at which block, and holds it against nobody.
#[tokio::test(flavor = "multi_thread")]
async fn a_certified_endorser_block_that_does_not_decode_halts_the_node() {
    let garbage = Content {
        announces: Some(Announced::Garbage),
        ..PLAIN
    };
    for path in PATHS {
        let (mut h, tip) = harness_that_starts_with(40, garbage).await;
        h.endorser_block_arrives(tip.0, Announced::Garbage).await;
        let cbor = h.next(tip.0 + GAP, 2, tip.1, CERTIFIES).await;
        let block = h.meet(&cbor, path).await;
        let halted = h.node.ledger_halted().expect("the node halts");
        let hash = block.hash().to_hex();
        for words in ["cannot be applied", &hash, "A restart does not help"] {
            assert!(halted.contains(words), "{path}: `{words}` in: {halted}");
        }
        assert_eq!(h.ledger_tip_point().await, point(tip), "{path}");
        assert!(!h.is_marked_invalid(block.hash()).await, "{path}");
        assert!(!h.is_waiting(&block).await, "{path}");
        assert!(h.node.chain_db.read().await.has_block(block.hash()));
        assert!(h.peer_rx.try_recv().is_err(), "{path}: nobody");
    }
}

/// The chunk files hold the one final chain, so the node cannot go on without a block of it. They
/// are replayed without the witnesses, and a new import of the database would not help.
#[tokio::test(flavor = "multi_thread")]
async fn a_certificate_in_a_chunk_file_asks_for_the_endorser_block() {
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
    assert!(h.node.halt_without_a_verdict(&error));
    let halted = h.node.ledger_halted().expect("halted");
    let folder = "the `leios` folder of the database does not have the endorser block";
    assert!(halted.contains(folder), "{halted}");
    assert!(halt(error).remedy().contains(folder));
    let other = dugite_ledger::state::LedgerError::BlockBodyUnmeasurable;
    assert!(halt(other).remedy().contains("mithril-import"), "control");
}

/// The chain goes on after `tip` with a block that announces an endorser block and one with
/// `content`, which are stored and not selected. Returns the two.
async fn store_a_fork_that_ends_in(h: &mut Harness, tip: At, content: Content) -> (At, Block) {
    let first = h.next(tip.0 + 1, 2, tip.1, ANNOUNCES).await;
    let first = h.store(&first).await;
    let first_at = (first.slot().0, *first.hash());
    let second = h.next(first_at.0 + GAP, 3, first_at.1, content).await;
    let second = h.store(&second).await;
    let mut db = h.node.chain_db.write().await;
    db.rollback_to_point(&point(tip)).expect("cut");
    drop(db);
    (first_at, second)
}

/// [`store_a_fork_that_ends_in`], and the node switches to it.
async fn switch_to_a_fork_that_ends_in(h: &mut Harness, tip: At, content: Content) -> (At, Block) {
    let (first, second) = store_a_fork_that_ends_in(h, tip, content).await;
    let blocks = vec![first.1, *second.hash()];
    h.node
        .apply_fork_switch_plan(None, tip.1, SlotNo(tip.0), Vec::new(), blocks)
        .await;
    (first, second)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fork_with_an_invalid_script_transaction_is_refused() {
    let (mut h, tip) = harness().await;
    let (first, second) = switch_to_a_fork_that_ends_in(&mut h, tip, RUNS_V4).await;
    h.assert_refused(&second, first).await;
}

/// The part of the fork before the certificate is better than what the node had.
#[tokio::test(flavor = "multi_thread")]
async fn a_switch_to_a_fork_waits_before_a_valid_certificate() {
    let (mut h, tip) = harness().await;
    let (first, second) = store_a_fork_that_ends_in(&mut h, tip, CERTIFIES).await;
    h.node.reprocess_stored_blocks().await;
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
        h.endorser_block_arrives(tip.0, Announced::Payments).await;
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
        announces: Some(Announced::OfSize(40_001)),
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
    assert_eq!(
        start,
        point(chain[2]),
        "the snapshot k blocks below the tip"
    );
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
