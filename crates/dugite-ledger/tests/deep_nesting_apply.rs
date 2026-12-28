//! Valid transactions whose metadata, redeemer or inline datum nests thousands of
//! levels deep must decode, validate, apply and be admitted to the mempool.
//!
//! Haskell has no depth limit on any of these (`decodeMetadatum`,
//! `cardano-ledger-core` `Metadata.hs:153`; plutus-core `decodeData`); the only bound
//! is the transaction size (`maxTxSize`, 16,384 bytes). Preview block 4,821,137
//! carries a transaction with metadata about 16,000 arrays deep, and dugite halted on
//! it. Every test here builds the transaction as wire CBOR, decodes it with the
//! production decoder, and runs it through the production validation entry points:
//! the mempool entry point (`validate_transaction_with_context`) and
//! `apply_block(ValidateAll)` with a single-transaction block.
//!
//! The test body runs on a thread with a 2 MiB stack: the size of a cargo test
//! thread and of a tokio worker.

use dugite_ledger::plutus::SlotConfig;
use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_ledger::utxo::UtxoSet;
use dugite_ledger::validation::validate_transaction_with_context;
use dugite_primitives::address::{Address, EnterpriseAddress};
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224, blake2b_256, Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::{
    ExUnits, OutputDatum, PlutusData, Redeemer, RedeemerTag, Transaction, TransactionInput,
    TransactionOutput,
};
use dugite_primitives::value::Value;
use dugite_serialization::{compute_script_data_hash, decode_transaction, encode_plutus_data};
use dugite_uplc::term::{Constant, Term};
use dugite_uplc::Program;
use minicbor::Encoder;
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};

const SCRIPT_INPUT_ID: [u8; 32] = [0x38; 32];
const COLLATERAL_ID: [u8; 32] = [0xC0; 32];
const PLAIN_INPUT_ID: [u8; 32] = [0x77; 32];
const FEE: u64 = 2_000_000;
const INPUT_VALUE: u64 = 10_000_000;
const MAX_TX_SIZE: usize = 16_384;
const BABBAGE_ERA_ID: u16 = 5;
const CONWAY_ERA_ID: u16 = 6;

fn on_small_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(f)
        .expect("spawn")
        .join()
        .expect("test body panicked")
}

// Capture of the WARN lines `apply_block` emits for a failure it tolerates.
#[derive(Clone)]
struct Sink(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Sink {
    type Writer = Sink;
    fn make_writer(&'a self) -> Sink {
        self.clone()
    }
}

fn captured() -> &'static Arc<Mutex<Vec<u8>>> {
    static BUF: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    BUF.get_or_init(|| {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let sub = tracing_subscriber::fmt()
            .with_writer(Sink(buf.clone()))
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish();
        let _ = tracing::subscriber::set_global_default(sub);
        buf
    })
}

fn log_lines_for(tx_hash: &Hash32) -> Vec<String> {
    let text = String::from_utf8_lossy(&captured().lock().unwrap()).into_owned();
    let needle = tx_hash.to_hex();
    text.lines()
        .filter(|l| l.contains(&needle))
        .map(str::to_owned)
        .collect()
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn always_succeeds_v2() -> Vec<u8> {
    let term = Term::Lam(Rc::new(Term::Lam(Rc::new(Term::Lam(Rc::new(
        Term::Const(Constant::Unit),
    ))))));
    Program {
        version: Program::version_triple(1, 0, 0),
        term,
    }
    .to_cbor()
    .expect("encode script")
}

fn script_hash(script: &[u8]) -> Hash28 {
    let mut tagged = vec![0x02u8];
    tagged.extend_from_slice(script);
    blake2b_224(&tagged)
}

fn byron_out(lovelace: u64) -> TransactionOutput {
    TransactionOutput {
        // Payload with no extractable root: no bootstrap witness is required.
        address: dugite_ledger::byron_fixture::address(),
        value: Value::lovelace(lovelace),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

fn script_out(hash: Hash28, datum: PlutusData) -> TransactionOutput {
    let raw = encode_plutus_data(&datum);
    TransactionOutput {
        address: Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Mainnet,
            payment: Credential::Script(hash),
        }),
        value: Value::lovelace(INPUT_VALUE),
        datum: OutputDatum::InlineDatum {
            data: datum,
            raw_cbor: Some(raw),
        },
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

fn txin(id: [u8; 32]) -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes(id),
        index: 0,
    }
}

fn params_at(pv: u64) -> ProtocolParameters {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = pv;
    params.cost_models.plutus_v2 = Some(vec![100; 175]);
    params
}

fn ledger_at(pv: u64, utxos: Vec<(TransactionInput, TransactionOutput)>) -> (LedgerState, UtxoSet) {
    let params = params_at(pv);
    let mut ledger = LedgerState::new(params.clone());
    ledger.epochs.protocol_params = params;
    ledger.epoch_length = 100;
    let mut utxo_set = UtxoSet::new();
    for (input, output) in utxos {
        ledger.utxo.utxo_set.insert(input.clone(), output.clone());
        utxo_set.insert(input, output);
    }
    (ledger, utxo_set)
}

fn nested_list(depth: usize) -> PlutusData {
    let mut d = PlutusData::Integer(0.into());
    for _ in 0..depth {
        d = PlutusData::List(vec![d]);
    }
    d
}

fn tx_in_cbor(enc: &mut Encoder<&mut Vec<u8>>, id: &[u8; 32]) {
    enc.array(2).unwrap();
    enc.bytes(id).unwrap();
    enc.u8(0).unwrap();
}

fn recipient_output(enc: &mut Encoder<&mut Vec<u8>>, lovelace: u64) {
    enc.map(2).unwrap();
    enc.u8(0).unwrap();
    let mut recipient = vec![0x61u8];
    recipient.extend_from_slice(&[0xBB; 28]);
    enc.bytes(&recipient).unwrap();
    enc.u8(1).unwrap();
    enc.u64(lovelace).unwrap();
}

/// Wire CBOR of a transaction whose only payload is `depth`-deep metadata
/// (`[[[...0...]]]` under label 1). The aux-data hash is over the wire bytes.
fn metadata_tx_cbor(depth: usize) -> Vec<u8> {
    let mut aux = Vec::new();
    {
        let mut e = Encoder::new(&mut aux);
        e.map(1).unwrap();
        e.u8(1).unwrap();
    }
    aux.extend(std::iter::repeat_n(0x81u8, depth));
    aux.push(0x00);
    let aux_hash = blake2b_256(&aux);

    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    enc.array(4).unwrap();
    enc.map(4).unwrap();
    enc.u8(0).unwrap();
    enc.array(1).unwrap();
    tx_in_cbor(&mut enc, &PLAIN_INPUT_ID);
    enc.u8(1).unwrap();
    enc.array(1).unwrap();
    recipient_output(&mut enc, INPUT_VALUE - FEE);
    enc.u8(2).unwrap();
    enc.u64(FEE).unwrap();
    enc.u8(7).unwrap();
    enc.bytes(aux_hash.as_bytes()).unwrap();
    enc.map(0).unwrap();
    enc.bool(true).unwrap();
    enc.writer_mut().extend_from_slice(&aux);
    buf
}

/// Wire CBOR of a script-spending transaction with a `depth`-deep redeemer.
/// `conway` selects the map-form redeemers of Conway; otherwise the Babbage list.
fn redeemer_tx_cbor(pv: u64, script: &[u8], conway: bool, depth: usize, salt: u64) -> Vec<u8> {
    let params = params_at(pv);
    let ex = (100_000u64, 10_000_000u64);
    let data = nested_list(depth);
    let data_cbor = encode_plutus_data(&data);

    let mut redeemers = Vec::new();
    {
        let mut e = Encoder::new(&mut redeemers);
        if conway {
            e.map(1).unwrap();
            e.array(2).unwrap();
            e.u8(0).unwrap();
            e.u8(0).unwrap();
            e.array(2).unwrap();
        } else {
            e.array(1).unwrap();
            e.array(4).unwrap();
            e.u8(0).unwrap();
            e.u8(0).unwrap();
        }
    }
    redeemers.extend_from_slice(&data_cbor);
    {
        let mut e = Encoder::new(&mut redeemers);
        if !conway {
            // ex units follow the data in the list form
        }
        e.array(2).unwrap();
        e.u64(ex.0).unwrap();
        e.u64(ex.1).unwrap();
    }
    let redeemer = Redeemer {
        tag: RedeemerTag::Spend,
        index: 0,
        data,
        ex_units: ExUnits {
            mem: ex.0,
            steps: ex.1,
        },
    };
    let sdh = compute_script_data_hash(
        &[redeemer],
        &[],
        &params.cost_models,
        false,
        true,
        false,
        Some(&redeemers),
        None,
        conway,
    );

    let fee = FEE + salt;
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    enc.array(4).unwrap();
    enc.map(5).unwrap();
    enc.u8(0).unwrap();
    enc.array(1).unwrap();
    tx_in_cbor(&mut enc, &SCRIPT_INPUT_ID);
    enc.u8(1).unwrap();
    enc.array(1).unwrap();
    recipient_output(&mut enc, INPUT_VALUE - fee);
    enc.u8(2).unwrap();
    enc.u64(fee).unwrap();
    enc.u8(11).unwrap();
    enc.bytes(sdh.as_bytes()).unwrap();
    enc.u8(13).unwrap();
    enc.array(1).unwrap();
    tx_in_cbor(&mut enc, &COLLATERAL_ID);
    enc.map(2).unwrap();
    enc.u8(5).unwrap();
    enc.writer_mut().extend_from_slice(&redeemers);
    enc.u8(6).unwrap();
    enc.array(1).unwrap();
    enc.bytes(script).unwrap();
    enc.bool(true).unwrap();
    enc.null().unwrap();
    buf
}

fn block_of(tx: Transaction, era: Era, pv: u64) -> Block {
    Block {
        header: BlockHeader {
            header_hash: Hash32::from_bytes([1u8; 32]),
            prev_hash: Hash32::ZERO,
            issuer_vkey: vec![],
            vrf_vkey: vec![],
            vrf_result: VrfOutput {
                output: vec![],
                proof: vec![],
            },
            nonce_vrf_output: vec![],
            nonce_vrf_proof: vec![],
            header_protocol: dugite_primitives::block::HeaderProtocol::Praos,
            leios: None,
            block_number: BlockNo(1),
            slot: SlotNo(1),
            epoch_nonce: Hash32::ZERO,
            body_size: 0,
            body_hash: Hash32::ZERO,
            operational_cert: OperationalCert {
                hot_vkey: vec![],
                sequence_number: 0,
                kes_period: 0,
                sigma: vec![],
            },
            protocol_version: ProtocolVersion {
                major: pv,
                minor: 0,
            },
            kes_signature: vec![],
        },
        transactions: vec![tx],
        era,
        raw_cbor: None,
        byron: None,
        dijkstra: None,
    }
}

/// Largest `depth` for which `build(depth)` is still a valid-size transaction.
fn max_fitting_depth(build: impl Fn(usize) -> Vec<u8>) -> usize {
    let (mut lo, mut hi) = (1usize, MAX_TX_SIZE);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if build(mid).len() <= MAX_TX_SIZE {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

/// Decode, validate through the mempool entry point, apply as a one-tx block under
/// `ValidateAll`, and require both to accept with no WARN naming the tx.
fn admit_and_apply(
    cbor: Vec<u8>,
    era_id: u16,
    era: Era,
    pv: u64,
    utxos: Vec<(TransactionInput, TransactionOutput)>,
    label: &str,
) {
    let _ = captured();
    let mut tx =
        decode_transaction(era_id, &cbor).unwrap_or_else(|e| panic!("{label}: decode: {e}"));
    // The spent input is at the fixture Byron address: it needs its witness.
    tx.witness_set
        .vkey_witnesses
        .push(dugite_ledger::byron_fixture::witness(&tx.hash));
    let hash = tx.hash;
    let (mut ledger, utxo) = ledger_at(pv, utxos);

    // Mempool admission (the TxSubmission2 / LocalTxSubmission validation entry).
    let size = tx
        .raw_cbor
        .as_ref()
        .map_or(cbor.len() as u64, |c| c.len() as u64);
    let errors = validate_transaction_with_context(
        &tx,
        &utxo,
        &ledger.epochs.protocol_params,
        100,
        size,
        Some(&SlotConfig::preview()),
        ledger.mempool_validation_context(),
    )
    .err()
    .unwrap_or_default();
    assert!(errors.is_empty(), "{label}: mempool validation: {errors:?}");

    // Block apply under ValidateAll.
    ledger
        .apply_block(&block_of(tx, era, pv), BlockValidationMode::ValidateAll)
        .unwrap_or_else(|e| panic!("{label}: apply_block: {e}"));
    let warns = log_lines_for(&hash);
    assert!(warns.is_empty(), "{label}: apply_block warned: {warns:?}");
}

// ---------------------------------------------------------------------------
// Metadata
// ---------------------------------------------------------------------------

#[test]
fn deep_metadata_is_admitted_and_applied() {
    on_small_stack(|| {
        let fit = max_fitting_depth(metadata_tx_cbor);
        assert!(fit >= 16_000, "max depth within maxTxSize: {fit}");
        for depth in [16_057usize.min(fit), fit] {
            admit_and_apply(
                metadata_tx_cbor(depth),
                CONWAY_ERA_ID,
                Era::Conway,
                10,
                vec![(txin(PLAIN_INPUT_ID), byron_out(INPUT_VALUE))],
                &format!("metadata depth {depth}"),
            );
        }
    });
}

// ---------------------------------------------------------------------------
// Plutus: a deep redeemer and a deep inline datum, evaluated by phase 2
// ---------------------------------------------------------------------------

fn script_utxos(script: &[u8], datum_depth: usize) -> Vec<(TransactionInput, TransactionOutput)> {
    vec![
        (
            txin(SCRIPT_INPUT_ID),
            script_out(script_hash(script), nested_list(datum_depth)),
        ),
        (txin(COLLATERAL_ID), byron_out(5_000_000 + FEE)),
    ]
}

#[test]
fn deep_redeemer_and_inline_datum_are_admitted_and_applied() {
    on_small_stack(|| {
        let script = always_succeeds_v2();
        for (conway, era_id, era, pv) in [
            (false, BABBAGE_ERA_ID, Era::Babbage, 8u64),
            (true, CONWAY_ERA_ID, Era::Conway, 10u64),
        ] {
            let build = |d: usize| redeemer_tx_cbor(pv, &script, conway, d, 0);
            let fit = max_fitting_depth(build);
            assert!(fit >= 16_000, "max redeemer depth within maxTxSize: {fit}");
            for depth in [16_057usize.min(fit), fit] {
                // The datum sits in the UTxO, not the tx, so it can be deeper than
                // maxTxSize allows a tx to carry (a prior tx created it).
                for datum_depth in [depth, 100_000] {
                    admit_and_apply(
                        redeemer_tx_cbor(pv, &script, conway, depth, 1),
                        era_id,
                        era,
                        pv,
                        script_utxos(&script, datum_depth),
                        &format!("conway={conway} redeemer {depth} datum {datum_depth}"),
                    );
                }
            }
        }
    });
}

/// The UTxO store keeps outputs as bincode: a deep inline datum must round-trip.
#[test]
fn deep_inline_datum_output_round_trips_through_bincode() {
    on_small_stack(|| {
        let script = always_succeeds_v2();
        let out = script_out(script_hash(&script), nested_list(100_000));
        let bytes = bincode::serialize(&out).expect("serialize");
        let back: TransactionOutput = bincode::deserialize(&bytes).expect("deserialize");
        assert!(back == out);
    });
}
