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
const FUND: u64 = 100_000_000;
const CONWAY: u16 = 6;

fn sk() -> dugite_crypto::keys::PaymentSigningKey {
    dugite_crypto::keys::PaymentSigningKey::from_bytes(&KEY_SEED).unwrap()
}

fn key_address() -> Address {
    Address::Enterprise(EnterpriseAddress {
        network: NetworkId::Testnet,
        payment: Credential::VerificationKey(sk().verification_key().hash()),
    })
}

fn output(address: Address, value: Value) -> TransactionOutput {
    TransactionOutput {
        address,
        value,
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

fn txin(i: u32, tag: u8) -> TransactionInput {
    let mut h = [tag; 32];
    h[..4].copy_from_slice(&i.to_be_bytes());
    TransactionInput {
        transaction_id: Hash32::from_bytes(h),
        index: 0,
    }
}

/// Conway at PV 10 with mainnet's current block and tx limits and its PlutusV3 cost model.
fn params() -> ProtocolParameters {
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
fn always_succeeds() -> Vec<u8> {
    Program {
        version: Program::version_triple(1, 1, 0),
        term: Term::Lam(Rc::new(Term::Const(Constant::Unit))),
    }
    .to_cbor()
    .expect("encode script")
}

/// What one test tx does beyond spending its own funding input.
#[derive(Clone, Copy)]
struct Shape {
    fee: u64,
    /// `Some`: mint one token under [`always_succeeds`] with a redeemer declaring these units.
    ex_units: Option<ExUnits>,
    /// Reference inputs (see [`ledger_with_funds`]: `txin(r, 0x30)` carries a reference script).
    reference_inputs: u32,
}

/// The `i`-th tx of a run: spends `txin(i, 0x10)` (collateral `txin(i, 0x11)`), signed, its
/// script-data hash computed over its own wire bytes. Returns the wire bytes.
fn tx_bytes(i: u32, shape: Shape, p: &ProtocolParameters) -> Vec<u8> {
    let script = always_succeeds();
    let policy = blake2b_224_tagged(3, &script);
    let mut value = Value::lovelace(FUND - shape.fee);
    let mut body = TransactionBody {
        inputs: vec![txin(i, 0x10)],
        fee: Lovelace(shape.fee),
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
    body.outputs = vec![output(
        Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Testnet,
            payment: Credential::VerificationKey(Hash28::from_bytes([0xBB; 28])),
        }),
        value,
    )];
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
fn ledger_with_funds(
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

struct Fixture {
    mempool: Arc<Mempool>,
    validator: LedgerTxValidator,
    metrics: Arc<crate::metrics::NodeMetrics>,
}

/// The node's validator over `ledger`, with a mempool whose capacity was set from the ledger's
/// parameters the way the node sets it.
fn fixture(ledger: LedgerState) -> Fixture {
    let mempool = Arc::new(Mempool::new(MempoolConfig::default()));
    mempool.update_capacity_from_params(&ledger.epochs.protocol_params, Era::Conway);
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
    fn submit_n2c(&self, bytes: &[u8]) -> Result<Hash32, TxValidationError> {
        let charge = self.validator.validate_tx_for_mempool(CONWAY, bytes)?;
        admit_n2c_tx(&self.validator, &self.mempool, CONWAY, bytes, charge)
    }

    /// N2N TxSubmission2.
    fn submit_n2n(&self, bytes: &[u8]) -> TxAdmission {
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
    }
}

fn is_mempool_full(r: &Result<Hash32, TxValidationError>) -> bool {
    matches!(r, Err(TxValidationError::ConwayMempoolFailure { text })
        if text == dugite_network::MEMPOOL_FULL_TEXT)
}

const MAX_TX_UNITS: ExUnits = ExUnits {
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
    };
    for i in 0..4 {
        let bytes = tx_bytes(i, shape, &p);
        if i % 2 == 0 {
            f.submit_n2c(&bytes).expect("fits");
        } else {
            assert_eq!(f.submit_n2n(&bytes), TxAdmission::Accepted);
        }
    }
    assert_eq!(f.mempool.len(), 4);
    assert_eq!(f.mempool.total_ex_steps(), 40_000_000_000);
    assert_eq!(f.mempool.total_ex_mem(), 4 * 16_500_000);

    let fifth = f.submit_n2c(&tx_bytes(4, shape, &p));
    assert!(is_mempool_full(&fifth), "N2C: {fifth:?}");
    assert_eq!(
        f.submit_n2n(&tx_bytes(5, shape, &p)),
        TxAdmission::Rejected,
        "N2N does not admit it"
    );
    assert_eq!(f.mempool.len(), 4, "the pool stays at Haskell's capacity");
}

/// The byte dimension: `2 x (maxBlockBodySize - 1024)`, each tx charged its size + 4. With room
/// for two txs and the overhead, but for a third without it, the third is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn byte_capacity_subtracts_the_block_framing_and_charges_four_bytes_per_tx() {
    let mut p = params();
    let shape = Shape {
        fee: 1_000_000,
        ex_units: None,
        reference_inputs: 0,
    };
    let size = tx_bytes(0, shape, &p).len() as u64;
    // Capacity 3 * size + 10 (even): 3 txs fit without the overhead, 2 with it (3 * 4 > 10).
    let capacity = 3 * size + 10 + (3 * size + 10) % 2;
    assert!(capacity < 3 * (size + 4));
    p.max_block_body_size = 1024 + capacity / 2;
    let f = fixture(ledger_with_funds(4, 0, 0, &p));
    assert_eq!(f.mempool.capacity_measure().bytes, capacity);

    f.submit_n2c(&tx_bytes(0, shape, &p)).expect("first fits");
    f.submit_n2c(&tx_bytes(1, shape, &p)).expect("second fits");
    assert_eq!(f.mempool.measured_bytes() as u64, 2 * (size + 4));
    let third = f.submit_n2c(&tx_bytes(2, shape, &p));
    assert!(is_mempool_full(&third), "{third:?}");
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
    match f.submit_n2c(&tx_bytes(11, two_refs, &p)) {
        Err(TxValidationError::ConwayTxRefScriptsSizeTooBig { actual, maximum }) => {
            assert_eq!((actual, maximum), (2 * 200 * 1024, 200 * 1024));
        }
        other => panic!("expected the per-tx reference-script refusal alone, got {other:?}"),
    }
}

/// Fee-density eviction runs on the real fee: a full pool admits a tx paying more per byte by
/// evicting the lowest-density tx, and refuses one paying no more. With the fee charged as 0
/// every density was 0, and a full pool refused everyone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_higher_fee_density_tx_evicts_from_a_full_pool() {
    let p = params();
    let f = fixture(ledger_with_funds(6, 0, 0, &p));
    let cheap = Shape {
        fee: 3_000_000,
        ex_units: Some(MAX_TX_UNITS),
        reference_inputs: 0,
    };
    let mut pooled = Vec::new();
    for i in 0..4 {
        pooled.push(f.submit_n2c(&tx_bytes(i, cheap, &p)).expect("fits"));
    }
    let same = f.submit_n2c(&tx_bytes(4, cheap, &p));
    assert!(
        is_mempool_full(&same),
        "an equal density does not evict: {same:?}"
    );

    let dear = Shape {
        fee: 5_000_000,
        ..cheap
    };
    let bytes = tx_bytes(5, dear, &p);
    assert_eq!(
        bytes.len(),
        tx_bytes(0, cheap, &p).len(),
        "same size, higher fee"
    );
    let hash = f.submit_n2c(&bytes).expect("a higher density evicts");
    assert!(f.mempool.contains(&hash));
    assert_eq!(f.mempool.len(), 4);
    assert_eq!(
        pooled.iter().filter(|h| f.mempool.contains(h)).count(),
        3,
        "exactly one lower-density tx was evicted"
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
