//! The mempool's capacity is Haskell's (`computeMempoolCapacity`, ouroboros-consensus
//! release-5.4.0.1 `Mempool/Capacity.hs` L64-90, measures in `Shelley/Ledger/Mempool.hs`), and
//! every admission path charges each tx its real measure, through the node's own validator
//! (`LedgerTxValidator::validate_tx_for_mempool`) and admission functions (`admit_n2c_tx`,
//! `admit_n2n_tx`).
//!
//! Every tx here is fully valid (signed, balanced, its Plutus script passing): a refusal is the
//! mempool's, never the ledger's.

use std::rc::Rc;
use std::sync::Arc;

use dugite_mempool::{Mempool, MempoolConfig, TxMeasure};
use dugite_network::{TxAdmission, TxValidationError, TxValidator};
use dugite_primitives::address::{Address, EnterpriseAddress};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224_tagged, Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::transaction::{
    CostModels, ExUnits, OutputDatum, PlutusData, Redeemer, RedeemerTag, ScriptRef, Transaction,
    TransactionBody, TransactionInput, TransactionOutput, TransactionWitnessSet, VKeyWitness,
};
use dugite_primitives::value::{AssetName, Lovelace, Value};
use dugite_uplc::term::{Constant, Term};
use dugite_uplc::Program;
use tokio::sync::RwLock;

use super::serve::{admit_n2c_tx, LedgerTxValidator};
use dugite_ledger::LedgerState;

const KEY_SEED: [u8; 32] = [7u8; 32];
pub(super) const FUND: u64 = 100_000_000;
pub(super) const CONWAY: u16 = 6;

pub(super) fn sk() -> dugite_crypto::keys::PaymentSigningKey {
    dugite_crypto::keys::PaymentSigningKey::from_bytes(&KEY_SEED).unwrap()
}

pub(super) fn key_address() -> Address {
    Address::Enterprise(EnterpriseAddress {
        network: NetworkId::Testnet,
        payment: Credential::VerificationKey(sk().verification_key().hash()),
    })
}

pub(super) fn output(address: Address, value: Value) -> TransactionOutput {
    TransactionOutput {
        address,
        value,
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

pub(super) fn txin(i: u32, tag: u8) -> TransactionInput {
    let mut h = [tag; 32];
    h[..4].copy_from_slice(&i.to_be_bytes());
    TransactionInput {
        transaction_id: Hash32::from_bytes(h),
        index: 0,
    }
}

/// Conway at PV 10 with mainnet's current block and tx limits and its PlutusV3 cost model.
pub(super) fn params() -> ProtocolParameters {
    let mut p = ProtocolParameters::mainnet_defaults();
    p.protocol_version_major = 10;
    p.max_block_body_size = 90_112;
    p.max_tx_size = 16_384;
    p.max_block_ex_units = ExUnits {
        mem: 62_000_000,
        steps: 20_000_000_000,
    };
    p.max_tx_ex_units = ExUnits {
        mem: 16_500_000,
        steps: 10_000_000_000,
    };
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../dugite-uplc/tests/fixtures/mainnet_plutus_v3_costmodel.json"
    );
    let v3: Vec<i64> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    p.cost_models = CostModels {
        plutus_v3: Some(v3),
        ..Default::default()
    };
    p
}

/// PlutusV3 `\ctx -> ()`: passes whatever budget its redeemer declares.
pub(super) fn always_succeeds() -> Vec<u8> {
    Program {
        version: Program::version_triple(1, 1, 0),
        term: Term::Lam(Rc::new(Term::Const(Constant::Unit))),
    }
    .to_cbor()
    .expect("encode script")
}

/// What one test tx does beyond spending its own funding input.
#[derive(Clone, Copy)]
pub(super) struct Shape {
    pub(super) fee: u64,
    /// `Some`: mint one token under [`always_succeeds`] with a redeemer declaring these units.
    pub(super) ex_units: Option<ExUnits>,
    /// Reference inputs (see [`ledger_with_funds`]: `txin(r, 0x30)` carries a reference script).
    pub(super) reference_inputs: u32,
    /// Length of an inline-datum byte string on the output (`0`: no datum). 23 and 24 differ by
    /// two encoded bytes, any other step by one.
    pub(super) datum_len: usize,
}

/// The `i`-th tx of a run: spends `txin(i, 0x10)` (collateral `txin(i, 0x11)`), signed, its
/// script-data hash computed over its own wire bytes. Returns the wire bytes.
pub(super) fn tx_bytes(i: u32, shape: Shape, p: &ProtocolParameters) -> Vec<u8> {
    tx_bytes_with_script(i, shape, p, always_succeeds())
}

/// As [`tx_bytes`], valid only before the slot `ttl`.
pub(super) fn tx_bytes_until(i: u32, shape: Shape, p: &ProtocolParameters, ttl: u64) -> Vec<u8> {
    build_tx_bytes(i, shape, p, always_succeeds(), Some(ttl))
}

/// As [`tx_bytes`], minting under `script`.
pub(super) fn tx_bytes_with_script(
    i: u32,
    shape: Shape,
    p: &ProtocolParameters,
    script: Vec<u8>,
) -> Vec<u8> {
    build_tx_bytes(i, shape, p, script, None)
}

fn build_tx_bytes(
    i: u32,
    shape: Shape,
    p: &ProtocolParameters,
    script: Vec<u8>,
    ttl: Option<u64>,
) -> Vec<u8> {
    let policy = blake2b_224_tagged(3, &script);
    let mut value = Value::lovelace(FUND - shape.fee);
    let mut body = TransactionBody {
        inputs: vec![txin(i, 0x10)],
        fee: Lovelace(shape.fee),
        ttl: ttl.map(dugite_primitives::time::SlotNo),
        reference_inputs: (0..shape.reference_inputs).map(|r| txin(r, 0x30)).collect(),
        ..Default::default()
    };
    let mut witness_set = TransactionWitnessSet {
        vkey_witnesses: vec![],
        native_scripts: vec![],
        bootstrap_witnesses: vec![],
        plutus_v1_scripts: vec![],
        plutus_v2_scripts: vec![],
        plutus_v3_scripts: vec![],
        plutus_v4_scripts: Vec::new(),
        plutus_data: vec![],
        redeemers: vec![],
        raw_redeemers_cbor: None,
        raw_plutus_data_cbor: None,
        original_script_data_hash: None,
    };
    if let Some(ex_units) = shape.ex_units {
        value
            .multi_asset
            .entry(policy)
            .or_default()
            .insert(AssetName(b"T".to_vec()), 1);
        body.mint
            .entry(policy)
            .or_default()
            .insert(AssetName(b"T".to_vec()), 1);
        body.collateral = vec![txin(i, 0x11)];
        witness_set.plutus_v3_scripts = vec![script];
        witness_set.redeemers = vec![Redeemer {
            tag: RedeemerTag::Mint,
            index: 0,
            data: PlutusData::Integer(0.into()),
            ex_units,
        }];
    }
    let mut out = output(
        Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Testnet,
            payment: Credential::VerificationKey(Hash28::from_bytes([0xBB; 28])),
        }),
        value,
    );
    if shape.datum_len > 0 {
        out.datum = OutputDatum::InlineDatum {
            data: PlutusData::Bytes(vec![0xD7; shape.datum_len]),
            raw_cbor: None,
        };
    }
    body.outputs = vec![out];
    let mut tx = Transaction {
        era: Era::Conway,
        hash: Hash32::ZERO,
        body,
        witness_set,
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    };
    if shape.ex_units.is_some() {
        let unsigned = dugite_serialization::encode_transaction(&tx);
        tx.body.script_data_hash = dugite_serialization::compute_script_data_hash_from_cbor(
            &unsigned,
            &p.cost_models,
            false,
            false,
            true,
            true,
        );
        assert!(tx.body.script_data_hash.is_some());
    }
    let id = dugite_serialization::decode_transaction(
        CONWAY,
        &dugite_serialization::encode_transaction(&tx),
    )
    .expect("decode")
    .hash;
    let key = sk();
    tx.witness_set.vkey_witnesses = vec![VKeyWitness {
        vkey: key.verification_key().to_bytes().to_vec(),
        signature: key.sign(id.as_bytes()),
    }];
    let bytes = dugite_serialization::encode_transaction(&tx);
    assert_eq!(
        dugite_serialization::decode_transaction(CONWAY, &bytes)
            .unwrap()
            .hash,
        id
    );
    bytes
}

/// `n` funding inputs (and their collateral), and `refs` reference inputs each carrying a
/// `ref_script_size`-byte PlutusV3 reference script.
pub(super) fn ledger_with_funds(
    n: u32,
    refs: u32,
    ref_script_size: usize,
    p: &ProtocolParameters,
) -> LedgerState {
    let mut ls = LedgerState::new(p.clone());
    ls.epochs.protocol_params = p.clone();
    for i in 0..n {
        ls.utxo
            .utxo_set
            .insert(txin(i, 0x10), output(key_address(), Value::lovelace(FUND)));
        ls.utxo.utxo_set.insert(
            txin(i, 0x11),
            output(key_address(), Value::lovelace(20_000_000)),
        );
    }
    for r in 0..refs {
        let mut script = vec![0x4du8; ref_script_size];
        script[0] = r as u8;
        ls.utxo.utxo_set.insert(
            txin(r, 0x30),
            TransactionOutput {
                script_ref: Some(ScriptRef::PlutusV3(script)),
                ..output(key_address(), Value::lovelace(50_000_000))
            },
        );
    }
    ls
}

fn conway_era_history() -> dugite_consensus::EraHistory {
    let byron = dugite_consensus::EraParams {
        epoch_size: 21600,
        slot_length_ms: 20000,
        safe_zone: 4320,
        genesis_window: 4320,
    };
    let shelley = dugite_consensus::EraParams {
        epoch_size: 432000,
        slot_length_ms: 1000,
        safe_zone: 129600,
        genesis_window: 129600,
    };
    let mut eh = dugite_consensus::EraHistory::from_genesis(byron, shelley, 0);
    eh.record_era_transition(Era::Conway, 1)
        .expect("valid transition");
    eh
}

pub(super) struct Fixture {
    pub(super) mempool: Arc<Mempool>,
    pub(super) validator: LedgerTxValidator,
    pub(super) metrics: Arc<crate::metrics::NodeMetrics>,
}

/// The node's validator over `ledger`, with a mempool whose capacity was set from the ledger's
/// parameters the way the node sets it.
pub(super) fn fixture(ledger: LedgerState) -> Fixture {
    let mempool = Arc::new(Mempool::new(MempoolConfig::default()));
    mempool.update_capacity_from_params(
        &ledger.epochs.protocol_params,
        Era::Conway,
        dugite_mempool::TxMeasure::default(),
    );
    let metrics = Arc::new(crate::metrics::NodeMetrics::new());
    let validator = LedgerTxValidator {
        ledger: Arc::new(RwLock::new(ledger)),
        slot_config: dugite_ledger::plutus::SlotConfig {
            zero_time: 0,
            zero_slot: 0,
            slot_length: 1000,
            safe_zone_horizon_slot: None,
        },
        metrics: metrics.clone(),
        mempool: Some(mempool.clone()),
        network: NetworkId::Testnet,
        era_history: Arc::new(RwLock::new(conway_era_history())),
    };
    Fixture {
        mempool,
        validator,
        metrics,
    }
}

impl Fixture {
    /// N2C LocalTxSubmission: `validate_tx_for_mempool`, then `admit_n2c_tx`.
    pub(super) fn submit_n2c(&self, bytes: &[u8]) -> Result<Hash32, Box<TxValidationError>> {
        let charge = self.validator.validate_tx_for_mempool(CONWAY, bytes)?;
        admit_n2c_tx(&self.validator, &self.mempool, CONWAY, bytes, charge)
    }

    /// N2N TxSubmission2. A tx the pool has no room for makes this wait.
    pub(super) async fn submit_n2n(&self, bytes: &[u8]) -> TxAdmission {
        let id = dugite_serialization::decode_transaction(CONWAY, bytes)
            .unwrap()
            .hash;
        super::connection_lifecycle::admit_n2n_tx(
            "127.0.0.1:3001".parse().unwrap(),
            CONWAY as u8,
            *id.as_bytes(),
            bytes,
            &self.mempool,
            &self.metrics,
            &self.validator,
        )
        .await
    }

    /// Does an N2N submission of `bytes` still wait after half a second? The future is dropped
    /// then, as a closed connection drops it, which gives its place in the queue up.
    pub(super) async fn n2n_waits(&self, bytes: &[u8]) -> bool {
        tokio::time::timeout(
            std::time::Duration::from_millis(500),
            self.submit_n2n(bytes),
        )
        .await
        .is_err()
    }
}

/// Haskell's `sizeTxF` of a Conway tx, from its components rather than its wire length:
/// `toCBORForSizeComputation` is `[body, wits, aux]` (cardano-ledger `Alonzo/Tx.hs` L377-385,
/// L492-496), a 1-byte `array(3)` head, the body and witness set as sent, and the auxiliary data
/// (`null`, one byte, here). The `isValid` flag of the wire form is not part of it.
fn size_tx_f_from_components(bytes: &[u8]) -> u64 {
    let tx = dugite_serialization::decode_transaction(CONWAY, bytes).expect("decode");
    assert!(tx.auxiliary_data.is_none());
    let body = tx.raw_body_cbor.as_ref().expect("body bytes").len() as u64;
    let wits = tx.raw_witness_cbor.as_ref().expect("witness bytes").len() as u64;
    1 + body + wits + 1
}

fn is_mempool_full(r: &Result<Hash32, Box<TxValidationError>>) -> bool {
    matches!(r.as_ref().map_err(|e| &**e), Err(TxValidationError::ConwayMempoolFailure { text })
        if text == dugite_network::MEMPOOL_FULL_TEXT)
}

pub(super) const MAX_TX_UNITS: ExUnits = ExUnits {
    mem: 16_500_000,
    steps: 10_000_000_000,
};

/// A pool of transactions each declaring `maxTxExUnits` holds exactly what Haskell's holds:
/// `2 x maxBlockExUnits` = 40e9 steps = 4 of them. N2C refuses the next one with the
/// mempool-full `ConwayMempoolFailure`; N2N does not admit it. Before the charge, N2C and N2N
/// charged 0 ExUnits and admitted every one of them (up to the 16 384-tx count bound).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pool_of_max_ex_units_script_txs_is_refused_at_haskells_capacity() {
    let p = params();
    let f = fixture(ledger_with_funds(8, 0, 0, &p));
    assert_eq!(
        f.mempool.capacity_measure(),
        TxMeasure {
            bytes: 2 * (90_112 - 1024),
            ex_mem: 124_000_000,
            ex_steps: 40_000_000_000,
            ref_scripts_bytes: 2 * 1024 * 1024,
        }
    );
    let shape = Shape {
        fee: 3_000_000,
        ex_units: Some(MAX_TX_UNITS),
        reference_inputs: 0,
        datum_len: 0,
    };
    for i in 0..4 {
        let bytes = tx_bytes(i, shape, &p);
        if i % 2 == 0 {
            f.submit_n2c(&bytes).expect("fits");
        } else {
            assert_eq!(f.submit_n2n(&bytes).await, TxAdmission::Accepted);
        }
    }
    assert_eq!(f.mempool.len(), 4);
    assert_eq!(f.mempool.total_ex_steps(), 40_000_000_000);
    assert_eq!(f.mempool.total_ex_mem(), 4 * 16_500_000);

    let fifth = f.submit_n2c(&tx_bytes(4, shape, &p));
    assert!(is_mempool_full(&fifth), "N2C: {fifth:?}");
    assert!(
        f.n2n_waits(&tx_bytes(5, shape, &p)).await,
        "N2N does not admit it: it waits for room"
    );
    assert_eq!(f.mempool.len(), 4, "the pool stays at Haskell's capacity");
}

/// The byte dimension, through N2C admission: `2 x (maxBlockBodySize - 1024)`, each tx charged
/// `txInBlockSize` = its size + 4, counted once. With room left for exactly one more tx of size
/// `s`, a tx of size `s + 1` is refused and one of size `s` fills the pool to the byte.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn byte_capacity_subtracts_the_block_framing_and_charges_four_bytes_per_tx() {
    let mut p = params();
    let shape = Shape {
        fee: 1_000_000,
        ex_units: None,
        reference_inputs: 0,
        datum_len: 30,
    };
    let bigger = Shape {
        datum_len: 31,
        ..shape
    };
    let size = size_tx_f_from_components(&tx_bytes(0, shape, &p));
    assert_eq!(
        size_tx_f_from_components(&tx_bytes(0, bigger, &p)),
        size + 1
    );
    // Room for exactly two txs of `size`.
    p.max_block_body_size = 1024 + (size + 4);
    let f = fixture(ledger_with_funds(4, 0, 0, &p));
    assert_eq!(f.mempool.capacity_measure().bytes, 2 * (size + 4));

    f.submit_n2c(&tx_bytes(0, shape, &p))
        .expect("the first fits");
    assert_eq!(f.mempool.measured_bytes() as u64, size + 4);
    let one_byte_over = f.submit_n2c(&tx_bytes(1, bigger, &p));
    assert!(is_mempool_full(&one_byte_over), "{one_byte_over:?}");
    assert!(
        f.n2n_waits(&tx_bytes(2, bigger, &p)).await,
        "N2N does not admit it either: it waits for room"
    );
    f.submit_n2c(&tx_bytes(1, shape, &p))
        .expect("a tx of exactly the room left fits");
    assert_eq!(
        f.mempool.measured_bytes() as u64,
        2 * (size + 4),
        "the pool is filled to the byte"
    );
    assert_eq!(f.mempool.len(), 2);
}

/// The reference-script dimension: each tx is charged `txNonDistinctRefScriptsSize` (the
/// scripts its inputs and reference inputs carry), against `2 x 1 MiB`. Ten txs each
/// referencing a 200 KiB script fit (2 048 000 bytes); the eleventh does not. A tx whose own
/// reference scripts exceed the 200 KiB per-tx limit is rejected with that one error,
/// `ConwayTxRefScriptsSizeTooBig`, before the capacity or the ledger is consulted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reference_script_bytes_are_charged_against_the_conway_capacity() {
    let p = params();
    let f = fixture(ledger_with_funds(13, 2, 200 * 1024, &p));
    let shape = Shape {
        fee: 10_000_000,
        ex_units: None,
        reference_inputs: 1,
        datum_len: 0,
    };
    for i in 0..10 {
        f.submit_n2c(&tx_bytes(i, shape, &p)).expect("fits");
    }
    assert_eq!(f.mempool.total_ref_scripts_bytes(), 10 * 200 * 1024);
    let eleventh = f.submit_n2c(&tx_bytes(10, shape, &p));
    assert!(is_mempool_full(&eleventh), "{eleventh:?}");
    assert_eq!(f.mempool.len(), 10);

    let two_refs = Shape {
        reference_inputs: 2,
        ..shape
    };
    match f.submit_n2c(&tx_bytes(11, two_refs, &p)).map_err(|e| *e) {
        Err(TxValidationError::ConwayTxRefScriptsSizeTooBig { actual, maximum }) => {
            assert_eq!((actual, maximum), (2 * 200 * 1024, 200 * 1024));
        }
        other => panic!("expected the per-tx reference-script refusal alone, got {other:?}"),
    }
}

/// The forger's selection stops at the per-block reference-script limit (1 MiB from Conway:
/// `blockCapacityConwayMeasure`, ouroboros-consensus `Shelley/Ledger/Mempool.hs` L739-753). A
/// pool holds two blocks' worth, so ten admitted txs each referencing a 200 KiB script are
/// 2 048 000 bytes: a block of all ten is refused with `BodyRefScriptsSizeTooBig`, and the pool
/// stayed as it was, so every slot this node led was lost while they were pooled (#1889).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pool_past_one_mib_of_reference_scripts_forges_a_block_that_applies() {
    use super::forge_snapshot::tests::{forge_and_apply, with_tip_in_epoch_4};

    let p = params();
    let mut ls = ledger_with_funds(10, 1, 200 * 1024, &p);
    let slot = with_tip_in_epoch_4(&mut ls);
    let f = fixture(ls);
    let shape = Shape {
        fee: 10_000_000,
        ex_units: None,
        reference_inputs: 1,
        datum_len: 0,
    };
    for i in 0..10 {
        f.submit_n2c(&tx_bytes(i, shape, &p)).expect("fits");
    }
    assert_eq!(f.mempool.total_ref_scripts_bytes(), 10 * 200 * 1024);

    let ls = f.validator.ledger.read().await;
    let (forged, verdict) = forge_and_apply(&f.mempool, &ls, slot);
    verdict.expect("the node's own ledger applies the block it forged");
    assert_eq!(
        forged,
        f.mempool.tx_hashes_ordered()[..5],
        "the longest FIFO prefix within 1 MiB: 5 x 200 KiB"
    );
    assert_eq!(f.mempool.len(), 10, "selection does not evict");
}

/// Everything an observer can read of the pool: its txs in order, byte for byte, and its measure.
pub(super) fn pool_snapshot(mempool: &Mempool) -> (Vec<Option<Vec<u8>>>, TxMeasure, usize) {
    let txs = mempool
        .tx_hashes_ordered()
        .iter()
        .map(|h| mempool.get_tx(h).and_then(|tx| tx.raw_cbor))
        .collect();
    let measure = TxMeasure {
        bytes: mempool.measured_bytes() as u64,
        ex_mem: mempool.total_ex_mem(),
        ex_steps: mempool.total_ex_steps(),
        ref_scripts_bytes: mempool.total_ref_scripts_bytes() as u64,
    };
    (txs, measure, mempool.len())
}

/// Admission never evicts (`pureTryAddTx` has no eviction; the pool changes only when a block
/// is applied, a tx expires or revalidation drops it): a full pool refuses a valid tx paying a
/// far higher fee, from a local client and from a peer, and is left byte for byte as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_pool_refuses_a_higher_fee_tx_and_evicts_nothing() {
    let p = params();
    let f = fixture(ledger_with_funds(6, 0, 0, &p));
    let cheap = Shape {
        fee: 3_000_000,
        ex_units: Some(MAX_TX_UNITS),
        reference_inputs: 0,
        datum_len: 0,
    };
    for i in 0..4 {
        f.submit_n2c(&tx_bytes(i, cheap, &p)).expect("fits");
    }
    let before = pool_snapshot(&f.mempool);
    assert_eq!(before.2, 4);
    assert!(before.0.iter().all(Option::is_some));

    let dear = Shape {
        fee: 10_000_000, // collateral (150%) still covered
        ..cheap
    };
    let n2c = f.submit_n2c(&tx_bytes(4, dear, &p));
    assert!(is_mempool_full(&n2c), "N2C: {n2c:?}");
    assert_eq!(
        pool_snapshot(&f.mempool),
        before,
        "N2C refusal left the pool unchanged"
    );

    let peer_tx = tx_bytes(5, dear, &p);
    assert!(f.n2n_waits(&peer_tx).await);
    assert_eq!(
        pool_snapshot(&f.mempool),
        before,
        "the N2N submission that waits left the pool unchanged"
    );
}

/// The capacity follows the ledger's protocol parameters through the node's own paths: set
/// from the ledger once a block is applied, recomputed when the next block is applied over new
/// parameters (as at an epoch boundary), and restored by a rollback to before the change.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn capacity_follows_the_ledger_parameters_across_apply_and_rollback() {
    use dugite_primitives::block::Point;
    use dugite_primitives::time::SlotNo;

    let mut h =
        super::era_tag_tests::Harness::new_with(10, 40, dugite_storage::StorageConfig::default())
            .await;
    let expected = |pp: &ProtocolParameters| {
        dugite_mempool::capacity::compute_mempool_capacity(
            dugite_mempool::capacity::block_capacity(pp, Era::Conway),
            None,
        )
    };
    let (slot1, hash1) = h.bootstrap(Era::Conway, 10).await;
    let before = h
        .node
        .ledger_state
        .read()
        .await
        .epochs
        .protocol_params
        .clone();
    assert_eq!(h.node.mempool.capacity_measure(), expected(&before));

    // The ledger adopts new block limits.
    let after = {
        let mut ls = h.node.ledger_state.write().await;
        let pp = &mut ls.epochs.protocol_params;
        pp.max_block_body_size += 4096;
        pp.max_block_ex_units.mem += 1_000_000;
        pp.max_block_ex_units.steps += 5_000_000_000;
        pp.clone()
    };
    assert_ne!(expected(&after), expected(&before));
    let (_, cbor) = h
        .honest_leader_block(Era::Conway, 10, slot1 + 1, slot1 + 300, 2, hash1)
        .await;
    h.deliver(&cbor).await;
    assert_eq!(
        h.node.mempool.capacity_measure(),
        expected(&after),
        "the next block applied recomputes the capacity"
    );

    // Back to the first block, whose ledger state has the old limits.
    assert!(
        h.node
            .handle_ledger_rollback(&Point::Specific(SlotNo(slot1), hash1))
            .await
    );
    assert_eq!(
        h.node
            .ledger_state
            .read()
            .await
            .epochs
            .protocol_params
            .max_block_body_size,
        before.max_block_body_size
    );
    assert_eq!(
        h.node.mempool.capacity_measure(),
        expected(&before),
        "a rollback across the change restores the capacity"
    );
}

/// A ledger in epoch 4 with `slots_left` slots of it after its tip. The boundary adopts `next`.
fn ledger_before_a_boundary(
    p: &ProtocolParameters,
    next: &ProtocolParameters,
    slots_left: u64,
) -> LedgerState {
    use dugite_primitives::block::Point;
    use dugite_primitives::time::{EpochNo, SlotNo};
    let mut ls = ledger_with_funds(2, 0, 0, p);
    ls.epoch = EpochNo(4);
    ls.tip.point = Point::Specific(
        SlotNo(ls.first_slot_of_epoch(5) - 1 - slots_left),
        Hash32::from_bytes([0x44; 32]),
    );
    Arc::make_mut(&mut ls.gov.governance).future_pparams =
        dugite_ledger::state::FuturePParams::DefinitePParamsUpdate(Box::new(next.clone()));
    ls
}

/// The capacity is that of the ledger ticked to the slot after the tip's. With the tip in the
/// last slot of an epoch whose boundary changes the block limits, every place that computes it
/// has the new one: the node's refresh, the judgement of a submitted tx and the pass after a
/// rollback. One slot earlier all have the old one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_capacity_is_that_of_the_next_slot() {
    let p = params();
    let mut next = p.clone();
    next.max_block_body_size = 70_000;
    next.max_block_ex_units.mem = 40_000_000;
    let capacity = |pp: &ProtocolParameters| {
        dugite_mempool::capacity::compute_mempool_capacity(
            dugite_mempool::capacity::block_capacity(pp, Era::Conway),
            None,
        )
    };
    assert_ne!(capacity(&p), capacity(&next));
    let mut h =
        super::era_tag_tests::Harness::new_with(10, 40, dugite_storage::StorageConfig::default())
            .await;
    h.bootstrap(Era::Conway, 10).await;
    let shape = Shape {
        fee: 1_000_000,
        ex_units: None,
        reference_inputs: 0,
        datum_len: 0,
    };

    for (slots_left, expected) in [(1, capacity(&p)), (0, capacity(&next))] {
        let ledger = || ledger_before_a_boundary(&p, &next, slots_left);

        let refreshed = {
            let mut ls = h.node.ledger_state.write().await;
            let kept = std::mem::replace(&mut *ls, ledger());
            drop(ls);
            h.node.mempool_follows_the_ledger().await;
            *h.node.ledger_state.write().await = kept;
            h.node.mempool.capacity_measure()
        };
        assert_eq!(refreshed, expected, "refreshed, {slots_left} slots left");

        let f = fixture(ledger());
        let charge = f
            .validator
            .validate_tx_for_mempool(CONWAY, &tx_bytes(0, shape, &p))
            .expect("valid");
        let judged = charge.capacity.expect("the judged capacity");
        assert_eq!(
            (judged.bytes, judged.ex_mem),
            (expected.bytes, expected.ex_mem),
            "judged, {slots_left} slots left"
        );

        let ls = ledger();
        let slot = super::forge_snapshot::mempool_slot(&ls.tip.point).0;
        let window = f.mempool.begin_sync().await;
        super::forge_snapshot::revalidate_pool_after_rollback(
            &f.mempool,
            &window,
            &ls,
            Era::Conway,
            slot,
            &f.validator.slot_config,
            false,
        );
        drop(window);
        assert_eq!(
            f.mempool.capacity_measure(),
            expected,
            "after a rollback, {slots_left} slots left"
        );
    }
}

/// A tx is measured under the parameters that its capacity comes from. In the last slot of an
/// epoch whose boundary lowers both ExUnits limits below what the tx declares, it is refused
/// for its own size. Measured under the old limit it would find a pool that can never hold it,
/// and wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tx_is_measured_under_the_parameters_of_the_next_slot() {
    let p = params();
    let mut next = p.clone();
    next.max_tx_ex_units.mem = 1_000_000;
    next.max_block_ex_units.mem = 2_000_000;
    let bytes = tx_bytes(
        0,
        Shape {
            fee: 3_000_000,
            ex_units: Some(MAX_TX_UNITS),
            reference_inputs: 0,
            datum_len: 0,
        },
        &p,
    );
    let one_earlier = fixture(ledger_before_a_boundary(&p, &next, 1));
    one_earlier.submit_n2c(&bytes).expect("the old limits hold");

    let f = fixture(ledger_before_a_boundary(&p, &next, 0));
    let refused = f.validator.validate_tx_for_mempool(CONWAY, &bytes);
    assert!(
        matches!(&refused, Err(TxValidationError::ExUnitsExceeded { .. })),
        "{refused:?}"
    );
}

/// The byte measure is `sizeTxF`, not the wire length: a tx whose `sizeTxF` is exactly
/// `maxTxSize` is admitted (`MaxTxSizeUTxO` is `sizeTxF > maxTxSize`), and it is charged
/// `sizeTxF + 4` (`txInBlockSize`). Measuring the wire length refused it as one byte too large
/// and charged every Alonzo+ tx one byte too many.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tx_of_exactly_max_tx_size_is_admitted_and_charged_size_tx_f_plus_four() {
    let mut p = params();
    let shape = Shape {
        fee: 1_000_000,
        ex_units: Some(ExUnits {
            mem: 1_000_000,
            steps: 1_000_000_000,
        }),
        reference_inputs: 0,
        datum_len: 0,
    };
    let bytes = tx_bytes(0, shape, &p);
    let size_tx_f = size_tx_f_from_components(&bytes);
    p.max_tx_size = size_tx_f;
    let f = fixture(ledger_with_funds(1, 0, 0, &p));

    let charge = f.validator.validate_tx_for_mempool(CONWAY, &bytes);
    assert!(
        charge.is_ok(),
        "sizeTxF == maxTxSize is admitted: {charge:?}"
    );
    f.submit_n2c(&bytes).expect("admitted");
    assert_eq!(f.mempool.measured_bytes() as u64, size_tx_f + 4);
}

/// A tx over both `maxTxSize` and `maxTxExUnits` gets both failures, size first, as
/// `txMeasureAlonzo`'s applicative `Validation` reports them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tx_over_size_and_ex_units_reports_both() {
    let mut p = params();
    let shape = Shape {
        fee: 1_000_000,
        ex_units: Some(ExUnits {
            mem: MAX_TX_UNITS.mem + 1,
            steps: MAX_TX_UNITS.steps,
        }),
        reference_inputs: 0,
        datum_len: 0,
    };
    let bytes = tx_bytes(0, shape, &p);
    p.max_tx_size = size_tx_f_from_components(&bytes) - 1;
    let f = fixture(ledger_with_funds(1, 0, 0, &p));
    let verdict = f.validator.validate_tx_for_mempool(CONWAY, &bytes);
    let leaves = match &verdict {
        Err(TxValidationError::Multiple(v)) => v.clone(),
        other => panic!("expected both failures, got {other:?}"),
    };
    assert!(
        matches!(
            leaves.as_slice(),
            [
                TxValidationError::TxTooLarge { .. },
                TxValidationError::ExUnitsExceeded { .. }
            ]
        ),
        "{leaves:?}"
    );
    assert!(f.mempool.is_empty());
}

/// UTxO-RPC `SubmitTx` charges the same measure as N2C: the redeemers' ExUnits and the
/// reference-script bytes the tx's inputs carry, against the same capacity.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rpc_submission_charges_the_full_measure() {
    use dugite_rpc::{LedgerContext, SubmitOutcome};

    let p = params();
    let f = fixture(ledger_with_funds(6, 1, 100 * 1024, &p));
    let h =
        super::era_tag_tests::Harness::new_with(10, 40, dugite_storage::StorageConfig::default())
            .await;
    let adapter = crate::rpc_adapter::NodeRpcAdapter::new(
        h.node.chain_db.clone(),
        super::local_state::SettledLedger::alone(f.validator.ledger.clone()),
        f.mempool.clone(),
        Arc::new(LedgerTxValidator {
            ledger: f.validator.ledger.clone(),
            slot_config: f.validator.slot_config,
            metrics: f.metrics.clone(),
            mempool: Some(f.mempool.clone()),
            network: NetworkId::Testnet,
            era_history: f.validator.era_history.clone(),
        }),
        f.validator.slot_config,
        None,
        f.validator.era_history.clone(),
    );
    let shape = Shape {
        fee: 10_000_000,
        ex_units: Some(MAX_TX_UNITS),
        reference_inputs: 1,
        datum_len: 0,
    };
    for i in 0..4 {
        match adapter.submit_tx(CONWAY, &tx_bytes(i, shape, &p)).await {
            SubmitOutcome::Accepted { .. } => {}
            other => panic!("tx {i}: {other:?}"),
        }
    }
    assert_eq!(f.mempool.total_ex_steps(), 4 * MAX_TX_UNITS.steps);
    assert_eq!(f.mempool.total_ex_mem(), 4 * MAX_TX_UNITS.mem);
    assert_eq!(f.mempool.total_ref_scripts_bytes(), 4 * 100 * 1024);
    let fifth = tx_bytes(4, shape, &p);
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(500),
            adapter.submit_tx(CONWAY, &fifth)
        )
        .await
        .is_err(),
        "the fifth does not fit: the submission waits for room"
    );
    assert_eq!(f.mempool.len(), 4);
}

/// At startup the node sets the mempool's capacity from the ledger it starts from, before any
/// submission can arrive (`Node::start_tx_admission`, which `run` calls before it starts the
/// N2C, N2N and RPC servers).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn startup_sets_the_capacity_from_the_ledger_before_admitting() {
    let h =
        super::era_tag_tests::Harness::new_with(10, 40, dugite_storage::StorageConfig::default())
            .await;
    let expected = {
        let ls = h.node.ledger_state.read().await;
        let era = h.node.era_history.read().await.current_era();
        dugite_mempool::capacity::compute_mempool_capacity(
            dugite_mempool::capacity::block_capacity(&ls.epochs.protocol_params, era),
            None,
        )
    };
    assert_ne!(
        h.node.mempool.capacity_measure(),
        expected,
        "the configured default is not yet the ledger's capacity"
    );
    let _ = h.node.start_tx_admission().await;
    assert_eq!(h.node.mempool.capacity_measure(), expected);
}

/// The node's slow-path rollback (`handle_ledger_rollback`, the `pending_count > 0` branch) with a
/// NON-empty pool, through the real path: a tx the rolled-back ledger does not support leaves
/// the pool, the eviction is counted from the pass's own result, the mempool gauges are
/// refreshed at once and the capacity is the rolled-back ledger's.
/// (The seq is made unable to serve the rollback, so the eviction is this branch's; the
/// LedgerSeq fast path has its own test below.)
///
/// The pass holds the pool's admission locks for its whole length, so it must run on the
/// blocking pool, never on the thread that drives the rollback (a runtime thread). The pass's
/// own log line records the thread it ran on, which must differ from the caller's. (Run inline
/// it would be the same thread.)
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_slow_path_rollback_with_a_pooled_tx_revalidates_it_off_the_runtime() {
    // The pass logs from a thread of the blocking pool, which a thread-scoped subscriber would
    // not see, so the capture is the process-wide one the harness installs (idempotently, so
    // this holds under plain `cargo test` where every test shares one process). Events are
    // keyed on this test's tx hash.
    super::era_tag_tests::install_test_subscriber();

    let mut h =
        super::era_tag_tests::Harness::new_with(10, 40, dugite_storage::StorageConfig::default())
            .await;
    let a = h.bootstrap(Era::Conway, 10).await;
    h.node.save_ledger_snapshot().await;
    let x1 = super::startup_replay_tests::extend(&mut h, a.0 + 1, 2, a.1).await;
    let _x2 = super::startup_replay_tests::extend(&mut h, x1.0 + 1, 3, x1.1).await;
    // Anchor the seq on a point of no chain here, so the LedgerSeq fast path cannot serve the
    // rollback and the snapshot slow path (the one that revalidates the pool) runs.
    {
        let mut anchor = h.node.ledger_state.read().await.clone_without_utxos();
        anchor.tip.point = super::body_binding_tests::point((
            a.0 + 500,
            dugite_primitives::hash::Hash32::from_bytes([0x77; 32]),
        ));
        h.node.ledger_seq.write().await.reset_anchor(anchor);
    }

    // A pooled tx whose input no ledger of the harness holds: invalid on the rolled-back one.
    // No other test drops a tx of this shape: the drops are counted by hash below, and under
    // plain `cargo test` every test of the process adds to them.
    let p = params();
    let shape = Shape {
        fee: 1_000_000,
        ex_units: None,
        reference_inputs: 0,
        datum_len: 37,
    };
    let bytes = tx_bytes(0, shape, &p);
    let tx = dugite_serialization::decode_transaction(CONWAY, &bytes).unwrap();
    let hash = tx.hash;
    h.node
        .mempool
        .add_tx_measured(hash, tx, bytes.len(), 0, dugite_mempool::TxOrigin::Local)
        .expect("fits");
    h.node
        .metrics
        .set_mempool_count(h.node.mempool.len() as u64);
    assert_eq!(h.node.mempool.len(), 1);
    // The thread this future runs on, which the awaits below do not leave.
    let caller = std::thread::current().id();

    assert!(
        h.node
            .handle_ledger_rollback(&super::body_binding_tests::point(x1))
            .await
    );

    assert!(h.node.mempool.is_empty(), "the unsupported tx was evicted");
    assert!(!h.node.mempool.contains(&hash));
    assert_eq!(
        h.node
            .metrics
            .mempool_tx_count
            .load(std::sync::atomic::Ordering::Relaxed),
        0,
        "the gauges are refreshed after the pass"
    );
    let ls = h.node.ledger_state.read().await;
    assert_eq!(
        h.node.mempool.capacity_measure(),
        dugite_mempool::capacity::compute_mempool_capacity(
            dugite_mempool::capacity::block_capacity(&ls.epochs.protocol_params, Era::Conway),
            None,
        )
    );
    // A copy: a failed assertion under the lock would poison it for every later test.
    let seen = super::era_tag_tests::DROPPED_TX_EVENTS
        .lock()
        .unwrap()
        .clone();
    let hex = hash.to_hex();
    let dropped: Vec<_> = seen.iter().filter(|(_, h)| *h == hex).collect();
    assert_eq!(dropped.len(), 1, "the pass judged and dropped it: {seen:?}");
    assert_ne!(
        dropped[0].0, caller,
        "the revalidation pass ran on the thread that drives the rollback"
    );
}

/// A rollback inside the LedgerSeq window (the fast path), outside a fork switch, judges the
/// pool as the slow path does: Haskell's mempool syncs with every ledger state that becomes the
/// tip (`forkSyncStateOnTipPointChange`, ouroboros-consensus 5.5.0.0 `Mempool/Init.hs`
/// L54-64). The fast path used to return without a pass: a tx that the rolled-back ledger does
/// not support stayed pooled, and announced, until the next block's sweep. During a fork
/// switch no rollback judges the pool, on either path: the switch syncs once at its end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fast_path_rollback_judges_the_pool_outside_a_fork_switch_only() {
    for switching in [false, true] {
        let mut h = super::era_tag_tests::Harness::new_with(
            10,
            40,
            dugite_storage::StorageConfig::default(),
        )
        .await;
        let a = h.bootstrap(Era::Conway, 10).await;
        let x1 = super::startup_replay_tests::extend(&mut h, a.0 + 1, 2, a.1).await;
        let _x2 = super::startup_replay_tests::extend(&mut h, x1.0 + 1, 3, x1.1).await;
        let target = super::body_binding_tests::point(x1);
        assert!(
            h.node
                .ledger_seq
                .read()
                .await
                .find_rollback_n(&target)
                .is_some(),
            "control: the seq serves the rollback, so the fast path runs"
        );

        // A pooled tx whose input no ledger of the harness holds.
        let p = params();
        let shape = Shape {
            fee: 1_000_000,
            ex_units: None,
            reference_inputs: 0,
            datum_len: 30,
        };
        let bytes = tx_bytes(0, shape, &p);
        let tx = dugite_serialization::decode_transaction(CONWAY, &bytes).unwrap();
        let hash = tx.hash;
        h.node
            .mempool
            .add_tx_measured(hash, tx, bytes.len(), 0, dugite_mempool::TxOrigin::Local)
            .expect("fits");
        h.node
            .metrics
            .set_mempool_count(h.node.mempool.len() as u64);
        if switching {
            h.node.switching_fork.begin();
        }
        let generation = h.node.mempool.phase2_generation();

        assert!(h.node.handle_ledger_rollback(&target).await);

        assert_eq!(
            h.node.ledger_state.read().await.tip.point,
            target,
            "control: the ledger is at the target"
        );
        assert_eq!(
            h.node.mempool.contains(&hash),
            switching,
            "switching fork: {switching}"
        );
        assert_eq!(
            h.node
                .metrics
                .mempool_tx_count
                .load(std::sync::atomic::Ordering::Relaxed),
            u64::from(switching),
            "the gauges follow the pass"
        );
        // One event for a submitter, whether the pass advanced the generation or the wrapper.
        assert_eq!(h.node.mempool.phase2_generation(), generation + 1);
    }
}

/// A chain of pooled txs survives a rollback that keeps its root's input unspent: the pool is
/// revalidated in order, each tx against the ledger plus the txs kept before it
/// (`revalidateTxsFor`, ouroboros-consensus `Mempool/Impl/Common.hs`), not each on its own
/// against the ledger's UTxO, which holds none of the chain's intermediate outputs (#1725).
/// Through the node's own slow-path rollback; a tx no ledger supports is pooled with the chain,
/// and its eviction shows that the revalidation ran.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chain_of_three_pooled_txs_survives_a_rollback() {
    use super::startup_replay_tests::{extend, output_to, signed_spend, spender};

    let mut h =
        super::era_tag_tests::Harness::new_with(10, 40, dugite_storage::StorageConfig::default())
            .await;
    let a = h.bootstrap(Era::Conway, 10).await;
    let sk = spender();
    let root_input = txin(1, 0x51);
    h.node
        .ledger_state
        .write()
        .await
        .utxo
        .utxo_set
        .insert(root_input.clone(), output_to(&sk, 10_000_000));
    h.node.save_ledger_snapshot().await;
    let x1 = extend(&mut h, a.0 + 1, 2, a.1).await;
    let _x2 = extend(&mut h, x1.0 + 1, 3, x1.1).await;
    // As in `a_slow_path_rollback_with_a_pooled_tx_revalidates_it_off_the_runtime`: the seq
    // cannot serve the rollback, so the snapshot slow path runs, which revalidates the pool.
    {
        let mut anchor = h.node.ledger_state.read().await.clone_without_utxos();
        anchor.tip.point =
            super::body_binding_tests::point((a.0 + 500, Hash32::from_bytes([0x77; 32])));
        h.node.ledger_seq.write().await.reset_anchor(anchor);
    }

    let first_output = |tx: &Transaction| TransactionInput {
        transaction_id: tx.hash,
        index: 0,
    };
    let root = signed_spend(&sk, root_input.clone(), 10_000_000);
    let child = signed_spend(&sk, first_output(&root), 9_600_000);
    let grandchild = signed_spend(&sk, first_output(&child), 9_200_000);
    let unsupported = signed_spend(&sk, txin(2, 0x51), 10_000_000);
    let chain = vec![root.hash, child.hash, grandchild.hash];
    let gone = unsupported.hash;
    for tx in [root, child, unsupported, grandchild] {
        h.node.mempool.add_tx(tx.hash, tx, 300).expect("pooled");
    }

    let to = super::body_binding_tests::point(x1);
    assert!(h.node.handle_ledger_rollback(&to).await);
    let ls = h.node.ledger_state.read().await;
    assert_eq!(ls.tip.point, to);
    assert!(ls.utxo.utxo_set.contains(&root_input), "still unspent");
    assert!(!h.node.mempool.contains(&gone), "the pass ran");
    assert_eq!(h.node.mempool.tx_hashes_ordered(), chain);
}

/// N2N admits a tx whose `sizeTxF` is exactly `maxTxSize` (its wire length is one more) and
/// refuses one over it: the bound is the mempool measure's `MaxTxSizeUTxO` on `sizeTxF`, not a
/// wire length. Mainnet's `maxTxSize` (16 384), so the tx is a real full-size one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n2n_admits_a_tx_of_exactly_max_tx_size_and_refuses_one_over() {
    let mut p = params();
    let shape = |datum_len| Shape {
        fee: 2_000_000,
        ex_units: None,
        reference_inputs: 0,
        datum_len,
    };
    // The smallest padding whose `sizeTxF` reaches mainnet's `maxTxSize` (a long datum is
    // chunked, so not every size is reachable), and the next larger size after it.
    let sizes: Vec<(usize, u64)> = (15_800..16_500)
        .map(|d| (d, size_tx_f_from_components(&tx_bytes(0, shape(d), &p))))
        .collect();
    let (at, at_size) = *sizes
        .iter()
        .find(|(_, s)| *s >= 16_384)
        .expect("a padding reaches 16 384");
    let (over, over_size) = *sizes
        .iter()
        .find(|(_, s)| *s > at_size)
        .expect("a larger padding");
    p.max_tx_size = at_size;
    let f = fixture(ledger_with_funds(2, 0, 0, &p));

    let exact = tx_bytes(0, shape(at), &p);
    assert_eq!(
        exact.len() as u64,
        at_size + 1,
        "the wire length is sizeTxF + 1"
    );
    assert!(exact.len() > 16_384);
    assert_eq!(f.submit_n2n(&exact).await, TxAdmission::Accepted);
    assert_eq!(
        f.submit_n2n(&tx_bytes(1, shape(over), &p)).await,
        TxAdmission::Rejected,
        "sizeTxF {over_size} > maxTxSize {at_size}"
    );
    assert_eq!(f.mempool.len(), 1);
}

/// A peer announces, over the real N2N TxSubmission2 server, a txid the FULL pool already
/// holds. Haskell's inbound side (`Inbound/V1.hs` `acknowledgeTxIds`) acknowledges it without
/// requesting it, so the tx is never fetched and never judged: nothing is received, and no
/// admission work is started that could hold the admission turn on a full pool. A local
/// submission of a tx that is too big, made meanwhile, is refused at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_announcing_a_pooled_txid_on_a_full_pool_starts_no_admission() {
    use dugite_network::protocol::txsubmission::{
        decode_message, encode_message, TxIdAndSize, TxSubmissionMessage,
    };
    use tokio_util::bytes::Bytes;

    let mut p = params();
    let shape = Shape {
        fee: 1_000_000,
        ex_units: None,
        reference_inputs: 0,
        datum_len: 30,
    };
    let size = size_tx_f_from_components(&tx_bytes(0, shape, &p));
    p.max_block_body_size = 1024 + (size + 4); // room for exactly two
    let f = fixture(ledger_with_funds(4, 0, 0, &p));
    let pooled = f.submit_n2c(&tx_bytes(0, shape, &p)).expect("first fits");
    f.submit_n2c(&tx_bytes(1, shape, &p)).expect("second fits");
    assert!(is_mempool_full(&f.submit_n2c(&tx_bytes(2, shape, &p))));

    let (egress_tx, mut egress_rx) = tokio::sync::mpsc::channel(64);
    let (ingress_tx, ingress_rx) = tokio::sync::mpsc::channel(64);
    let mut channel = dugite_network::MuxChannel::new(
        4,
        dugite_network::Direction::ResponderDir,
        egress_tx,
        ingress_rx,
        8 * 1024 * 1024,
        Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    );
    let validator: Arc<dyn TxValidator> = Arc::new(LedgerTxValidator {
        ledger: f.validator.ledger.clone(),
        slot_config: f.validator.slot_config,
        metrics: f.metrics.clone(),
        mempool: Some(f.mempool.clone()),
        network: NetworkId::Testnet,
        era_history: f.validator.era_history.clone(),
    });
    let (mempool, metrics) = (f.mempool.clone(), f.metrics.clone());
    let server = tokio::spawn(async move {
        super::connection_lifecycle::run_n2n_txsubmission_server(
            "127.0.0.1:3001".parse().unwrap(),
            &mut channel,
            mempool,
            metrics,
            validator,
            // `NoTxSubmissionInitDelay`: these tests are not about the wait.
            std::time::Duration::ZERO,
        )
        .await
    });

    ingress_tx
        .send(Bytes::from(encode_message(&TxSubmissionMessage::MsgInit)))
        .await
        .unwrap();
    let _ = egress_rx.recv().await.unwrap();
    let reply = encode_message(&TxSubmissionMessage::MsgReplyTxIds(vec![TxIdAndSize {
        era_id: CONWAY as u8,
        tx_id: *pooled.as_bytes(),
        size_in_bytes: 300,
    }]));
    ingress_tx.send(Bytes::from(reply)).await.unwrap();

    // Meanwhile a local tx over `maxTxSize` is refused at once, never parked behind the peer.
    let too_big = tx_bytes(
        3,
        Shape {
            datum_len: 17_000,
            ..shape
        },
        &p,
    );
    let started = std::time::Instant::now();
    match f.validator.validate_tx_for_mempool(CONWAY, &too_big) {
        Err(TxValidationError::TxTooLarge { .. }) => {}
        other => panic!("expected MaxTxSizeUTxO, got {other:?}"),
    }
    assert!(started.elapsed() < std::time::Duration::from_secs(5));

    let (_, _, next) = tokio::time::timeout(std::time::Duration::from_secs(10), egress_rx.recv())
        .await
        .expect("the server answers")
        .unwrap();
    match decode_message(&next).unwrap() {
        TxSubmissionMessage::MsgRequestTxIds { ack_count, .. } => assert_eq!(ack_count, 1),
        other => panic!("the pooled txid is acknowledged, not requested: {other:?}"),
    }
    assert_eq!(
        f.metrics
            .transactions_received
            .load(std::sync::atomic::Ordering::Relaxed),
        0,
        "no tx was received, so none was judged"
    );
    assert_eq!(f.mempool.len(), 2);
    drop(ingress_tx);
    let _ = server.await;
}

/// Re-frame an array(4) Conway tx (`0x84 body wits isValid aux`) with another outer array
/// head: the inner items are unchanged, so the tx's `sizeTxF` is too.
fn reframe(exact: &[u8], head: &[u8], tail: &[u8]) -> Vec<u8> {
    assert_eq!(exact[0], 0x84, "a definite array(4) outer head");
    let mut out = head.to_vec();
    out.extend_from_slice(&exact[1..]);
    out.extend_from_slice(tail);
    out
}

/// The fixture for the exact-`maxTxSize` framing tests: a ledger whose `maxTxSize` is the
/// `sizeTxF` of the returned tx, and that tx as the definite-length `0x84 ..` form.
fn exact_max_size_tx() -> (Fixture, Vec<u8>, u64) {
    let mut p = params();
    let shape = |datum_len| Shape {
        fee: 2_000_000,
        ex_units: None,
        reference_inputs: 0,
        datum_len,
    };
    let (at, at_size) = (15_800..16_500)
        .map(|d| (d, size_tx_f_from_components(&tx_bytes(0, shape(d), &p))))
        .find(|(_, s)| *s >= 16_384)
        .expect("a padding reaches 16 384");
    p.max_tx_size = at_size;
    let f = fixture(ledger_with_funds(2, 0, 0, &p));
    let exact = tx_bytes(0, shape(at), &p);
    assert_eq!(exact.len() as u64, at_size + 1);
    (f, exact, at_size)
}

/// The ledger decodes the outer tx array with `decodeListLenOrIndef` (cardano-ledger
/// `Decoder.hs` L689-697, L1495-1496), so an indefinite-length `0x9f .. 0xff` framing of a tx
/// whose `sizeTxF` is exactly `maxTxSize` is admitted by Haskell: `sizeTxF` does not see the
/// outer framing. N2N has no wire-length bound ahead of the mempool measure, so it admits it
/// too, as N2C does, and charges `sizeTxF + 4` against the capacity.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n2n_admits_an_indefinite_length_tx_whose_size_tx_f_is_exactly_max_tx_size() {
    let (f, exact, max) = exact_max_size_tx();
    let indefinite = reframe(&exact, &[0x9f], &[0xff]);
    assert_eq!(
        indefinite.len() as u64,
        max + 2,
        "one byte more on the wire"
    );
    assert_eq!(f.submit_n2n(&indefinite).await, TxAdmission::Accepted);
    assert_eq!(f.mempool.len(), 1);
    assert_eq!(
        f.mempool.measured_bytes() as u64,
        max + 4,
        "the capacity charge is sizeTxF + 4, whatever the framing"
    );
    assert_eq!(
        f.mempool.total_bytes() as u64,
        max + 2,
        "the wire sum is the wire length of the tx"
    );
}

/// Every outer-array head the ledger's decoder takes for the same tx (`decodeListLenOrIndef`
/// takes any head width) is admitted over N2N when its `sizeTxF` is exactly `maxTxSize`;
/// dugite's decoder takes every one of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n2n_admits_a_non_minimal_outer_head_whose_size_tx_f_is_exactly_max_tx_size() {
    let (f, exact, max) = exact_max_size_tx();
    let forms: [(&str, Vec<u8>, usize); 4] = [
        ("98 04", vec![0x98, 0x04], 2),
        ("99 00 04", vec![0x99, 0x00, 0x04], 3),
        ("9a 00 00 00 04", vec![0x9a, 0x00, 0x00, 0x00, 0x04], 5),
        ("9b 00..04", vec![0x9b, 0, 0, 0, 0, 0, 0, 0, 0x04], 9),
    ];
    for (name, head, head_len) in forms {
        let tx = reframe(&exact, &head, &[]);
        assert!(
            dugite_serialization::decode_transaction(CONWAY, &tx).is_ok(),
            "outer head {name}: Haskell's decodeListLenOrIndef accepts it, so dugite's decoder must"
        );
        let f2 = {
            let (f2, _, _) = exact_max_size_tx();
            f2
        };
        assert_eq!(
            f2.submit_n2n(&tx).await,
            TxAdmission::Accepted,
            "outer head {name}"
        );
        assert_eq!(
            f2.mempool.measured_bytes() as u64,
            max + 4,
            "outer head {name}: the capacity charge is sizeTxF + 4, whatever the framing"
        );
        assert_eq!(
            f2.mempool.total_bytes() as u64,
            max + head_len as u64,
            "outer head {name}: the wire sum"
        );
    }
    drop(f);
}

/// A tx whose `sizeTxF` is `maxTxSize + 1` is refused by the mempool measure, in every
/// framing: `MaxTxSizeUTxO` (`TxTooLarge`), with no wire-length gate ahead of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n2n_refuses_a_tx_one_over_max_tx_size_by_the_measure_in_any_framing() {
    let (f, exact, max) = exact_max_size_tx();
    // The same ledger, one byte smaller `maxTxSize`: the exact tx now has sizeTxF = max + 1.
    let mut p = params();
    p.max_tx_size = max - 1;
    let f_small = fixture(ledger_with_funds(2, 0, 0, &p));
    drop(f);
    for tx in [exact.clone(), reframe(&exact, &[0x9f], &[0xff])] {
        match f_small.validator.validate_tx_for_mempool(CONWAY, &tx) {
            Err(TxValidationError::TxTooLarge { .. }) => {}
            other => panic!("expected MaxTxSizeUTxO, got {other:?}"),
        }
        assert_eq!(f_small.submit_n2n(&tx).await, TxAdmission::Rejected);
    }
    assert!(f_small.mempool.is_empty());
}

// ── Per-block revalidation cost of a full pool ──────────────────────────────

/// PlutusV3 `\ctx -> (\f -> f f n) (\f k -> if k <= 0 then () else f f (k - 1))`.
fn looping_script(n: i64) -> Vec<u8> {
    use dugite_uplc::term::BuiltinId;
    let app = |f: Term, a: Term| Term::App(Rc::new(f), Rc::new(a));
    let int = |k: i64| Term::Const(Constant::Integer(k.into()));
    let ite = |c: Term, t: Term, e: Term| {
        app(
            app(
                app(
                    Term::Force(Rc::new(Term::Builtin(BuiltinId::IfThenElse))),
                    c,
                ),
                t,
            ),
            e,
        )
    };
    let recurse = app(
        app(Term::Var(2), Term::Var(2)),
        app(
            app(Term::Builtin(BuiltinId::SubtractInteger), Term::Var(1)),
            int(1),
        ),
    );
    let body = Term::Force(Rc::new(ite(
        app(
            app(
                Term::Builtin(BuiltinId::LessThanEqualsInteger),
                Term::Var(1),
            ),
            int(0),
        ),
        Term::Delay(Rc::new(Term::Const(Constant::Unit))),
        Term::Delay(Rc::new(recurse)),
    )));
    let lp = Term::Lam(Rc::new(Term::Lam(Rc::new(body))));
    let main = app(
        Term::Lam(Rc::new(app(app(Term::Var(1), Term::Var(1)), int(n)))),
        lp,
    );
    Program {
        version: Program::version_triple(1, 1, 0),
        term: Term::Lam(Rc::new(main)),
    }
    .to_cbor()
    .expect("encode script")
}

/// The node's per-block revalidation pass (`post_block_apply_updates`: `revalidate_all` over
/// `reapply_tx_for_mempool_with_phase2`) over `mempool`; returns `(seconds, txs kept)`.
fn revalidate_pass(mempool: &Mempool, ls: &LedgerState, rerun_phase2: bool) -> (f64, usize) {
    let slot_config = dugite_ledger::plutus::SlotConfig {
        zero_time: 0,
        zero_slot: 0,
        slot_length: 1000,
        safe_zone_horizon_slot: None,
    };
    let ctx = ls.mempool_validation_context();
    let start = std::time::Instant::now();
    let evicted = mempool.revalidate_all(|tx| {
        let tx_size = tx.raw_cbor.as_ref().map(|b| b.len() as u64).unwrap_or(0);
        dugite_ledger::validation::reapply_tx_for_mempool_with_phase2(
            tx,
            &ls.utxo.utxo_set,
            &ls.epochs.protocol_params,
            0,
            tx_size,
            Some(&slot_config),
            ctx.clone(),
            rerun_phase2,
        )
        .is_ok()
    });
    assert!(evicted.is_empty(), "every pooled tx stays valid");
    (start.elapsed().as_secs_f64(), mempool.len())
}

/// Before/after: one block's revalidation of a FULL pool of transactions that each declare
/// `maxTxExUnits` and run a script that spends almost all of it. Before, admission charged no
/// ExUnits, so such a pool filled to the 16 384-tx count bound; now it holds Haskell's
/// capacity. Run in release:
///
/// `cargo test --release -p dugite-node mempool_capacity_tests::per_block_revalidation -- --ignored --nocapture`
///
/// `DUGITE_BENCH_UNBOUNDED_TXS` overrides the before pool size (default 16 384).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "benchmark: run in release with --ignored --nocapture"]
async fn per_block_revalidation_of_a_full_pool_of_max_ex_units_txs() {
    let p = params();
    let shape = Shape {
        fee: 3_000_000,
        ex_units: Some(MAX_TX_UNITS),
        reference_inputs: 0,
        datum_len: 0,
    };
    // The longest loop whose tx is still admitted within maxTxExUnits.
    let probe = fixture(ledger_with_funds(1, 0, 0, &p));
    let admitted = |n: i64| {
        probe
            .validator
            .validate_tx_for_mempool(
                CONWAY,
                &tx_bytes_with_script(0, shape, &p, looping_script(n)),
            )
            .is_ok()
    };
    assert!(admitted(1), "the base case is admitted");
    let (mut lo, mut hi) = (1i64, 2i64);
    while admitted(hi) {
        lo = hi;
        hi *= 2;
    }
    while hi - lo > 1 {
        let mid = (lo + hi) / 2;
        if admitted(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let script = looping_script(lo);
    println!("loop iterations within maxTxExUnits: {lo}");

    // After: fill through the real N2C admission path until the pool refuses.
    let after = fixture(ledger_with_funds(16, 0, 0, &p));
    let mut i = 0;
    loop {
        match after.submit_n2c(&tx_bytes_with_script(i, shape, &p, script.clone())) {
            Ok(_) => i += 1,
            Err(e) => {
                assert!(is_mempool_full(&Err(e.clone())), "{e:?}");
                break;
            }
        }
    }
    let after_ledger = after.validator.ledger.read().await;

    // Before: the same txs, as many as the count bound held when they were charged no ExUnits.
    let before_txs: u32 = std::env::var("DUGITE_BENCH_UNBOUNDED_TXS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(16_384);
    let before_ledger = ledger_with_funds(before_txs, 0, 0, &p);
    let before = Mempool::new(MempoolConfig {
        max_transactions: before_txs as usize,
        max_bytes: usize::MAX,
        max_ex_mem: u64::MAX,
        max_ex_steps: u64::MAX,
        max_ref_scripts_bytes: usize::MAX,
    });
    for i in 0..before_txs {
        let bytes = tx_bytes_with_script(i, shape, &p, script.clone());
        let tx = dugite_serialization::decode_transaction(CONWAY, &bytes).unwrap();
        before
            .add_tx_measured(tx.hash, tx, bytes.len(), 0, dugite_mempool::TxOrigin::Local)
            .expect("the unbounded pool takes it");
    }
    assert_eq!(before.len(), before_txs as usize);

    for rerun in [false, true] {
        let (a, a_n) = revalidate_pass(&after.mempool, &after_ledger, rerun);
        let (b, b_n) = revalidate_pass(&before, &before_ledger, rerun);
        println!(
            "rerun_phase2={rerun}: before {b_n} txs {b:.3} s ({:.3} ms/tx) | after {a_n} txs \
             {a:.4} s ({:.3} ms/tx)",
            b * 1e3 / b_n as f64,
            a * 1e3 / a_n as f64
        );
    }
}

// ─── One table over EVERY admission entry point ──────────────────────────────────────────────

/// Every way a tx reaches the mempool, as one table. Each row submits a fully valid tx through
/// ONE entry point and reports whether it was admitted. The same assertions run on every row, so
/// a path that stops charging the full measure, stops refusing at capacity or stops taking the
/// admission locks is caught by name, instead of by the one per-path test that happened to
/// exist. Merging the stale-basis stamp with the capacity charge once lost the charge on the N2N
/// path; this table is what pins it.
///
/// Entry points found with
/// `grep -rn 'add_tx\|admit_validated\|validate_then_admit\|admit_n2c_tx\|admit_n2n_tx' crates/*/src`
/// outside tests: every insert in the node goes through `serve::admit_validated`, reached from
/// `admit_n2c_tx_stamped` (N2C, via `n2c_on_accepted`), `validate_then_admit` (N2N, via
/// `admit_n2n_tx`) and `NodeRpcAdapter::submit_tx`. The forge and rollback paths remove or
/// revalidate pooled txs and never insert.
pub(super) struct Env {
    pub(super) f: Fixture,
    pub(super) adapter: crate::rpc_adapter::NodeRpcAdapter,
    rt: tokio::runtime::Handle,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Lock {
    /// The remote fairness lock, then the global one (`remote_fifo`, `all_fifo`).
    RemoteAndAll,
    /// The global lock only (`all_fifo`).
    AllOnly,
}

struct Row {
    name: &'static str,
    locks: Lock,
    /// Does a tx the pool has no room for make this entry point wait (as `addTx` blocks its
    /// submitter), rather than be refused? Every submission path does; the two rows that are
    /// the bare insert, with no queue and no wait, refuse.
    waits: bool,
    /// Admit the tx and report whether it was: blocks until the submission is decided.
    admit: fn(&Env, &[u8]) -> bool,
}

fn the_shared_step(env: &Env, bytes: &[u8], origin: dugite_mempool::TxOrigin) -> bool {
    let tx = dugite_serialization::decode_transaction(CONWAY, bytes).unwrap();
    matches!(
        env.rt.block_on(super::serve::validate_then_admit(
            &env.f.validator,
            &env.f.mempool,
            CONWAY,
            bytes,
            tx,
            bytes.len(),
            origin
        )),
        Ok(Ok(_))
    )
}

fn the_insert(env: &Env, bytes: &[u8], origin: dugite_mempool::TxOrigin) -> bool {
    let Ok(charge) = env.f.validator.validate_tx_for_mempool(CONWAY, bytes) else {
        return false;
    };
    let tx = dugite_serialization::decode_transaction(CONWAY, bytes).unwrap();
    super::serve::admit_validated(
        &env.f.mempool,
        tx.hash,
        tx,
        bytes.len(),
        charge,
        origin,
        env.f.validator.admission_stamp(),
    )
    .is_ok()
}

const ROWS: &[Row] = &[
    Row {
        name: "N2C LocalTxSubmission (admit_when_room, n2c_on_accepted)",
        locks: Lock::AllOnly,
        waits: true,
        admit: |env, bytes| {
            let mut on_accepted =
                super::serve::n2c_on_accepted(&env.f.validator, &env.f.mempool, &env.f.metrics);
            matches!(
                env.rt.block_on(dugite_network::admit_when_room(
                    "n2c",
                    &env.f.validator,
                    false,
                    CONWAY,
                    bytes,
                    |charge, stamp| on_accepted(CONWAY, bytes.to_vec(), charge, stamp),
                )),
                Ok(Ok(()))
            )
        },
    },
    Row {
        name: "N2N TxSubmission2 (admit_n2n_tx)",
        locks: Lock::RemoteAndAll,
        waits: true,
        admit: |env, bytes| {
            let id = dugite_serialization::decode_transaction(CONWAY, bytes)
                .unwrap()
                .hash;
            env.rt.block_on(super::connection_lifecycle::admit_n2n_tx(
                "127.0.0.1:3001".parse().unwrap(),
                CONWAY as u8,
                *id.as_bytes(),
                bytes,
                &env.f.mempool,
                &env.f.metrics,
                &env.f.validator,
            )) == TxAdmission::Accepted
        },
    },
    Row {
        name: "UTxO-RPC submit_tx",
        locks: Lock::AllOnly,
        waits: true,
        admit: |env, bytes| {
            use dugite_rpc::{LedgerContext, SubmitOutcome};
            matches!(
                env.rt.block_on(env.adapter.submit_tx(CONWAY, bytes)),
                SubmitOutcome::Accepted { .. }
            )
        },
    },
    Row {
        name: "shared validate_then_admit, Remote",
        locks: Lock::RemoteAndAll,
        waits: true,
        admit: |env, bytes| the_shared_step(env, bytes, dugite_mempool::TxOrigin::Remote),
    },
    Row {
        name: "shared validate_then_admit, Local",
        locks: Lock::AllOnly,
        waits: true,
        admit: |env, bytes| the_shared_step(env, bytes, dugite_mempool::TxOrigin::Local),
    },
    Row {
        name: "shared insert admit_validated, Remote",
        locks: Lock::RemoteAndAll,
        waits: false,
        admit: |env, bytes| the_insert(env, bytes, dugite_mempool::TxOrigin::Remote),
    },
    Row {
        name: "shared insert admit_validated, Local",
        locks: Lock::AllOnly,
        waits: false,
        admit: |env, bytes| the_insert(env, bytes, dugite_mempool::TxOrigin::Local),
    },
];

pub(super) async fn env_over(ledger: LedgerState) -> Arc<Env> {
    let f = fixture(ledger);
    let h =
        super::era_tag_tests::Harness::new_with(10, 40, dugite_storage::StorageConfig::default())
            .await;
    let adapter = crate::rpc_adapter::NodeRpcAdapter::new(
        h.node.chain_db.clone(),
        super::local_state::SettledLedger::alone(f.validator.ledger.clone()),
        f.mempool.clone(),
        Arc::new(LedgerTxValidator {
            ledger: f.validator.ledger.clone(),
            slot_config: f.validator.slot_config,
            metrics: f.metrics.clone(),
            mempool: Some(f.mempool.clone()),
            network: NetworkId::Testnet,
            era_history: f.validator.era_history.clone(),
        }),
        f.validator.slot_config,
        None,
        f.validator.era_history.clone(),
    );
    Arc::new(Env {
        f,
        adapter,
        rt: tokio::runtime::Handle::current(),
    })
}

async fn admit_off_runtime(env: &Arc<Env>, row: &Row, bytes: Vec<u8>) -> bool {
    let (e, admit) = (env.clone(), row.admit);
    tokio::task::spawn_blocking(move || admit(&e, &bytes))
        .await
        .unwrap()
}

/// (a) Every entry point charges a tx with a reference script and redeemers its FULL measure:
/// `txInBlockSize`, its ExUnits and the reference-script bytes its inputs carry.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_admission_entry_point_charges_the_full_measure() {
    let p = params();
    let shape = Shape {
        fee: 10_000_000,
        ex_units: Some(MAX_TX_UNITS),
        reference_inputs: 1,
        datum_len: 0,
    };
    // Every row runs (a panic is caught per row), so a failure names ALL the paths at fault.
    let mut failed = vec![];
    for row in ROWS {
        let name = row.name;
        let p = p.clone();
        if tokio::spawn(charge_row(row, p, shape)).await.is_err() {
            failed.push(name);
        }
    }
    assert!(failed.is_empty(), "entry points that fail: {failed:#?}");
}

/// A submission that is refused is one rejection, whichever path it came by and whichever check
/// refused it, and one that is admitted is none. An evaluation is no submission.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_submission_is_counted_once_on_every_path() {
    let p = params();
    let valid = Shape {
        fee: 10_000_000,
        ex_units: None,
        reference_inputs: 0,
        datum_len: 0,
    };
    let refused_by_the_ledger = Shape { fee: 1, ..valid };
    let refused_by_its_measure = Shape {
        reference_inputs: 2,
        ..valid
    };
    let mut counted = vec![];
    let mut expected = vec![];
    for row in ROWS.iter().filter(|row| row.waits) {
        let env = env_over(ledger_with_funds(3, 2, 200 * 1024, &p)).await;
        let mut seen = vec![];
        for (i, shape) in [valid, refused_by_the_ledger, refused_by_its_measure]
            .into_iter()
            .enumerate()
        {
            let admitted = admit_off_runtime(&env, row, tx_bytes(i as u32, shape, &p)).await;
            assert_eq!(admitted, i == 0, "{}: tx {i}", row.name);
            seen.push(rejections(&env.f));
        }
        let evaluated = dugite_rpc::LedgerContext::eval_tx(
            &env.adapter,
            CONWAY,
            &tx_bytes(1, refused_by_the_ledger, &p),
        )
        .await
        .unwrap();
        assert!(evaluated.error.is_some());
        seen.push(rejections(&env.f));
        counted.push((row.name, seen));
        expected.push((row.name, vec![0, 1, 2, 2]));
    }
    assert_eq!(counted, expected);
}

fn rejections(f: &Fixture) -> u64 {
    f.metrics
        .transactions_rejected
        .load(std::sync::atomic::Ordering::Relaxed)
}

async fn charge_row(row: &'static Row, p: ProtocolParameters, shape: Shape) {
    {
        let env = env_over(ledger_with_funds(6, 1, 100 * 1024, &p)).await;
        let bytes = tx_bytes(0, shape, &p);
        assert!(
            admit_off_runtime(&env, row, bytes.clone()).await,
            "{}: a valid tx is admitted",
            row.name
        );
        let pool = &env.f.mempool;
        assert_eq!(pool.len(), 1, "{}", row.name);
        assert_eq!(
            pool.total_ref_scripts_bytes(),
            100 * 1024,
            "{}: the reference-script bytes are charged",
            row.name
        );
        assert_eq!(pool.total_ex_mem(), MAX_TX_UNITS.mem, "{}", row.name);
        assert_eq!(pool.total_ex_steps(), MAX_TX_UNITS.steps, "{}", row.name);
        assert_eq!(
            pool.measured_bytes() as u64,
            size_tx_f_from_components(&bytes) + 4,
            "{}: sizeTxF + 4",
            row.name
        );
    }
}

/// (b) A tx that does not fit evicts nothing, whatever it pays. Every submission path makes its
/// submitter WAIT for room (the bare insert refuses it), and admits it once a tx leaves the pool,
/// with no resubmission, leaving every other tx where it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_admission_entry_point_waits_when_full_and_evicts_nothing() {
    use std::time::Duration;
    let p = params();
    let cheap = Shape {
        fee: 3_000_000,
        ex_units: Some(MAX_TX_UNITS),
        reference_inputs: 0,
        datum_len: 0,
    };
    let dear = Shape {
        fee: 10_000_000,
        ..cheap
    };
    for row in ROWS {
        let env = env_over(ledger_with_funds(6, 0, 0, &p)).await;
        for i in 0..4 {
            env.f
                .submit_n2c(&tx_bytes(i, cheap, &p))
                .expect("fills the pool");
        }
        let before = pool_snapshot(&env.f.mempool);
        let (tx, rx) = std::sync::mpsc::channel();
        let (e, b, admit) = (env.clone(), tx_bytes(4, dear, &p), row.admit);
        let worker = std::thread::spawn(move || {
            let _ = tx.send(admit(&e, &b));
        });
        // A row that must refuse answers at once: its bound is generous, it only has to be
        // finite (an entry point that waits instead never answers and fails it). A row that must
        // wait is a NEGATIVE check, "nothing arrives within 1.5 s": a slow host makes it weaker,
        // never red.
        let early = rx.recv_timeout(if row.waits {
            Duration::from_millis(1500)
        } else {
            Duration::from_secs(10)
        });
        if !row.waits {
            assert_eq!(early, Ok(false), "{}: refused, not waiting", row.name);
            assert_eq!(pool_snapshot(&env.f.mempool), before, "{}", row.name);
            worker.join().unwrap();
            continue;
        }
        assert!(
            early.is_err(),
            "{}: a tx that does not fit waits for room",
            row.name
        );
        assert_eq!(
            pool_snapshot(&env.f.mempool),
            before,
            "{}: waiting evicted nothing",
            row.name
        );
        // A block takes the oldest tx: room appears, and the waiting tx is admitted.
        let first = env.f.mempool.tx_hashes_ordered()[0];
        env.f.mempool.remove_tx(&first);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(30)),
            Ok(true),
            "{}: admitted once there is room, without being submitted again",
            row.name
        );
        assert_eq!(env.f.mempool.len(), 4, "{}", row.name);
        worker.join().unwrap();
    }
}

/// (c) The insert runs under the admission locks: the remote fairness lock and the global one
/// for a peer's tx, the global one for a local client's. Observed from outside: hold a lock, and
/// the submission waits for it (or, for the remote lock and a local path, does not).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_admission_entry_point_inserts_under_its_admission_locks() {
    let p = params();
    let shape = Shape {
        fee: 10_000_000,
        ex_units: None,
        reference_inputs: 0,
        datum_len: 0,
    };
    let mut failed = vec![];
    for row in ROWS {
        let name = row.name;
        let p = p.clone();
        if tokio::spawn(lock_row(row, p, shape)).await.is_err() {
            failed.push(name);
        }
    }
    assert!(failed.is_empty(), "entry points that fail: {failed:#?}");
}

async fn lock_row(row: &'static Row, p: ProtocolParameters, shape: Shape) {
    use std::time::Duration;
    {
        for (held_remote, must_wait) in [(false, true), (true, row.locks == Lock::RemoteAndAll)] {
            let env = env_over(ledger_with_funds(6, 0, 0, &p)).await;
            let guard = env.f.mempool.hold_admission_lock_for_test(held_remote);
            let (tx, rx) = std::sync::mpsc::channel();
            let (e, b, admit) = (env.clone(), tx_bytes(0, shape, &p), row.admit);
            let worker = std::thread::spawn(move || {
                let _ = tx.send(admit(&e, &b));
            });
            // A path that takes no such lock answers at once (positive, generous bound); one that
            // must wait for it is a negative check, "nothing within 1.5 s".
            let early = rx.recv_timeout(if must_wait {
                Duration::from_millis(1500)
            } else {
                Duration::from_secs(10)
            });
            let what = format!(
                "{}: holding the {} lock",
                row.name,
                if held_remote { "remote" } else { "global" }
            );
            if must_wait {
                assert!(early.is_err(), "{what}: the insert must wait for it");
            } else {
                assert_eq!(early, Ok(true), "{what}: this path does not take it");
            }
            drop(guard);
            if must_wait {
                assert_eq!(
                    rx.recv_timeout(Duration::from_secs(30)),
                    Ok(true),
                    "{what}: admitted once it is released"
                );
            }
            worker.join().unwrap();
        }
    }
}

/// PlutusV3 `\ctx -> error`: fails whatever it is given.
fn always_fails() -> Vec<u8> {
    Program {
        version: Program::version_triple(1, 1, 0),
        term: Term::Lam(Rc::new(Term::Error)),
    }
    .to_cbor()
    .expect("encode script")
}

/// The slow path on a real node: a rollback BELOW the in-memory window, with a pooled Plutus tx
/// whose script fails. The restarted node has no recorded Phase-2 basis (`record_phase2_basis`
/// fails closed on `None`, which is what a basis change across the rollback looks like to the
/// pass), so the pass re-runs Phase-2 and evicts the tx; a tx whose script passes stays.
/// Forcing `rerun_phase2 = false` (the reapply that never runs a script) keeps the failing one,
/// which is what this test pins.
///
/// The harness cannot drive a protocol-version boundary through a real governance enactment or
/// hard fork; a fresh process's unrecorded basis is the same input to the same decision.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_path_rollback_reruns_phase2_and_evicts_a_tx_whose_script_now_fails() {
    use super::startup_replay_tests::{extend, lsm_storage};
    use dugite_primitives::block::Point;
    use dugite_primitives::time::SlotNo;

    crate::node::era_tag_tests::retain_volatile_blocks(2);
    let storage = lsm_storage();
    let p = params();
    let mut h = super::era_tag_tests::Harness::new_with(10, 2, storage.clone()).await;
    let mut tip = h.bootstrap(Era::Conway, 10).await;
    let mut block_no = 1;
    while h
        .node
        .chain_db
        .read()
        .await
        .get_immutable_tip_point()
        .is_none()
    {
        block_no += 1;
        tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
        h.node.run_background_maintenance().await;
    }
    {
        // The ledger the snapshot is taken of: funded, on the parameters the txs were built for.
        let mut ls = h.node.ledger_state.write().await;
        ls.epochs.protocol_params = p.clone();
        for i in 0..2 {
            ls.utxo
                .utxo_set
                .insert(txin(i, 0x10), output(key_address(), Value::lovelace(FUND)));
            ls.utxo.utxo_set.insert(
                txin(i, 0x11),
                output(key_address(), Value::lovelace(20_000_000)),
            );
        }
    }
    h.node.save_ledger_snapshot().await;
    let saved = Point::Specific(SlotNo(tip.0), tip.1);
    for _ in 0..4 {
        block_no += 1;
        tip = extend(&mut h, tip.0 + 1, block_no, tip.1).await;
    }
    let (h, _) = super::rollback_window_tests::restart(h, &storage).await;
    assert!(
        h.node.mempool_phase2_basis.lock().unwrap().is_none(),
        "a fresh process has recorded no basis"
    );

    let shape = Shape {
        fee: 10_000_000,
        ex_units: Some(MAX_TX_UNITS),
        reference_inputs: 0,
        datum_len: 0,
    };
    let pool = |i: u32, script: Vec<u8>| {
        let bytes = tx_bytes_with_script(i, shape, &p, script);
        let tx = dugite_serialization::decode_transaction(CONWAY, &bytes).expect("decodes");
        let hash = tx.hash;
        let stamp = h.node.mempool.phase2_generation();
        h.node
            .mempool
            .add_tx_at_generation(hash, tx, bytes.len(), stamp)
            .expect("pooled");
        hash
    };
    let good = pool(0, always_succeeds());
    let bad = pool(1, always_fails());
    assert_eq!(h.node.mempool.len(), 2);

    assert!(h.node.handle_ledger_rollback(&saved).await);
    assert_eq!(h.ledger_tip_point().await, saved, "the slow path ran");
    let kept: Vec<_> = h.node.mempool.tx_hashes_ordered();
    assert!(
        kept.contains(&good),
        "a tx whose script passes survives the pass: {kept:?}"
    );
    assert!(
        !kept.contains(&bad),
        "a tx whose script fails is evicted by the pass: Phase-2 was re-run"
    );
}
