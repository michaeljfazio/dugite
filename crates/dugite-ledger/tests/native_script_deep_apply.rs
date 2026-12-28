//! A valid transaction whose native script nests as deep as `maxTxSize` allows must
//! decode, evaluate, pass mempool validation, apply under `ValidateAll`, be stored and
//! dropped, all on a 2 MiB stack.
//!
//! Haskell has no depth limit on the `Timelock` decoder or on `evalTimelock`
//! (`eras/allegra/impl/src/Cardano/Ledger/Allegra/Scripts.hs:235-245` and `:477-496`,
//! cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5): the only bound is the
//! transaction size, about 5,450 levels at 16,384 bytes. The recursive dugite decoder
//! overflowed a 2 MiB tokio worker at about 650 levels, before validation ran, from
//! N2N TxSubmission, N2C submit and BlockFetch alike.
//!
//! Every test builds the transaction as wire CBOR, decodes it with the production
//! decoder, and runs it through the production entry points: the mempool entry point
//! (`validate_transaction_with_context`) and `apply_block(ValidateAll)` with a
//! single-transaction block, on the pattern of `deep_nesting_apply.rs`.

use dugite_ledger::plutus::SlotConfig;
use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_ledger::utxo::UtxoSet;
use dugite_ledger::validation::{
    evaluate_native_script, validate_transaction_with_context, ValidationError,
};
use dugite_primitives::address::{Address, EnterpriseAddress};
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224, Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::{
    NativeScript, OutputDatum, ScriptRef, Transaction, TransactionInput, TransactionOutput,
};
use dugite_primitives::value::Value;
use dugite_serialization::{decode_native_script_cbor, decode_transaction};
use minicbor::Encoder;
use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};

const SCRIPT_INPUT_ID: [u8; 32] = [0x38; 32];
const PLAIN_INPUT_ID: [u8; 32] = [0x77; 32];
/// A distinct input, hence a distinct tx id, for the negative control: the WARN log
/// sink is process-global and keyed by tx id, so sharing an id with a positive test
/// leaks the rejection into it under a single-process runner (`cargo test`).
const NEGATIVE_INPUT_ID: [u8; 32] = [0x39; 32];
const FEE: u64 = 2_000_000;
const INPUT_VALUE: u64 = 10_000_000;
const BIG_INPUT_VALUE: u64 = 400_000_000;
const MAX_TX_SIZE: usize = 16_384;
const BABBAGE_ERA_ID: u16 = 5;
const CONWAY_ERA_ID: u16 = 6;
/// The transaction's `ttl`, hence its `invalid_hereafter` bound.
const TTL: u64 = 1_000;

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

/// Wire bytes of a `depth`-deep script: `all` / `any` / `n of k` wrappers around the
/// leaf `[5, lock]` (`InvalidHereafter(lock)`), satisfied iff the tx `ttl <= lock`.
fn deep_script(depth: usize, lock: u16) -> Vec<u8> {
    let mut v = Vec::with_capacity(depth * 4 + 5);
    for i in 0..depth {
        match i % 3 {
            0 => v.extend_from_slice(&[0x82, 0x01, 0x81]),
            1 => v.extend_from_slice(&[0x82, 0x02, 0x81]),
            _ => v.extend_from_slice(&[0x83, 0x03, 0x01, 0x81]),
        }
    }
    v.extend_from_slice(&[0x82, 0x05, 0x19]);
    v.extend_from_slice(&lock.to_be_bytes());
    v
}

fn native_script_hash(script: &[u8]) -> Hash28 {
    let mut tagged = vec![0x00u8];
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

fn native_locked_out(script: &[u8]) -> TransactionOutput {
    TransactionOutput {
        address: Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Mainnet,
            payment: Credential::Script(native_script_hash(script)),
        }),
        value: Value::lovelace(INPUT_VALUE),
        datum: OutputDatum::None,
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

fn tx_in_cbor(enc: &mut Encoder<&mut Vec<u8>>, id: &[u8; 32]) {
    enc.array(2).unwrap();
    enc.bytes(id).unwrap();
    enc.u8(0).unwrap();
}

fn recipient_output(enc: &mut Encoder<&mut Vec<u8>>, lovelace: u64, ref_script: Option<&[u8]>) {
    enc.map(if ref_script.is_some() { 3 } else { 2 }).unwrap();
    enc.u8(0).unwrap();
    let mut recipient = vec![0x61u8];
    recipient.extend_from_slice(&[0xBB; 28]);
    enc.bytes(&recipient).unwrap();
    enc.u8(1).unwrap();
    enc.u64(lovelace).unwrap();
    if let Some(script) = ref_script {
        // `3: #6.24(bytes .cbor [0, native_script])`
        let mut inner = vec![0x82, 0x00];
        inner.extend_from_slice(script);
        enc.u8(3).unwrap();
        enc.tag(minicbor::data::Tag::new(24)).unwrap();
        enc.bytes(&inner).unwrap();
    }
}

/// Wire CBOR of a transaction spending `input` and carrying `witness_script` in its
/// witness set (if any), with `ttl = TTL`, and an output that carries `ref_script`.
fn tx_cbor(
    input: &[u8; 32],
    in_value: u64,
    witness_script: Option<&[u8]>,
    ref_script: Option<&[u8]>,
) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    enc.array(4).unwrap();
    enc.map(4).unwrap();
    enc.u8(0).unwrap();
    enc.array(1).unwrap();
    tx_in_cbor(&mut enc, input);
    enc.u8(1).unwrap();
    enc.array(1).unwrap();
    recipient_output(&mut enc, in_value - FEE, ref_script);
    enc.u8(2).unwrap();
    enc.u64(FEE).unwrap();
    enc.u8(3).unwrap();
    enc.u64(TTL).unwrap();
    match witness_script {
        Some(s) => {
            enc.map(1).unwrap();
            enc.u8(1).unwrap();
            enc.array(1).unwrap();
            enc.writer_mut().extend_from_slice(s);
        }
        None => {
            enc.map(0).unwrap();
        }
    }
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

fn mempool_errors(
    tx: &Transaction,
    utxo: &UtxoSet,
    ledger: &LedgerState,
    size: u64,
) -> Vec<ValidationError> {
    validate_transaction_with_context(
        tx,
        utxo,
        &ledger.epochs.protocol_params,
        100,
        size,
        Some(&SlotConfig::preview()),
        ledger.mempool_validation_context(),
    )
    .err()
    .unwrap_or_default()
}

/// Decode, validate through the mempool entry point, apply as a one-tx block under
/// `ValidateAll`, and require both to accept with no WARN naming the tx. Returns the
/// ledger after the apply and the decoded tx hash.
fn admit_and_apply(
    cbor: Vec<u8>,
    era_id: u16,
    era: Era,
    pv: u64,
    utxos: Vec<(TransactionInput, TransactionOutput)>,
    label: &str,
) -> (LedgerState, Hash32) {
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
    let errors = mempool_errors(&tx, &utxo, &ledger, size);
    assert!(errors.is_empty(), "{label}: mempool validation: {errors:?}");

    // Block apply under ValidateAll.
    ledger
        .apply_block(&block_of(tx, era, pv), BlockValidationMode::ValidateAll)
        .unwrap_or_else(|e| panic!("{label}: apply_block: {e}"));
    let warns = log_lines_for(&hash);
    assert!(warns.is_empty(), "{label}: apply_block warned: {warns:?}");
    (ledger, hash)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// A script-locked input is spent by a tx whose witness set carries a maxTxSize-deep
/// script: decode, mempool, apply, and the output exists afterwards.
#[test]
fn deep_native_script_witness_is_admitted_and_applied() {
    on_small_stack(|| {
        for (era_id, era, pv) in [
            (BABBAGE_ERA_ID, Era::Babbage, 8u64),
            (CONWAY_ERA_ID, Era::Conway, 10u64),
        ] {
            let build = |d: usize| {
                let s = deep_script(d, 2_000);
                tx_cbor(&SCRIPT_INPUT_ID, INPUT_VALUE, Some(&s), None)
            };
            let fit = max_fitting_depth(build);
            assert!(fit >= 4_500, "max script depth within maxTxSize: {fit}");
            for depth in [1_000usize, fit] {
                let script = deep_script(depth, 2_000);
                let (ledger, hash) = admit_and_apply(
                    tx_cbor(&SCRIPT_INPUT_ID, INPUT_VALUE, Some(&script), None),
                    era_id,
                    era,
                    pv,
                    vec![(txin(SCRIPT_INPUT_ID), native_locked_out(&script))],
                    &format!("era {era_id} depth {depth}"),
                );
                assert!(
                    !ledger.utxo.utxo_set.contains(&txin(SCRIPT_INPUT_ID)),
                    "era {era_id} depth {depth}: the script-locked input is spent"
                );
                assert!(
                    ledger.utxo.utxo_set.contains(&TransactionInput {
                        transaction_id: hash,
                        index: 0
                    }),
                    "era {era_id} depth {depth}: the output exists"
                );
            }
        }
    });
}

/// Negative control: the same deep script with a lock the tx's `ttl` does not meet is
/// REJECTED by the evaluator, so the passing case above really evaluated all levels.
#[test]
fn deep_native_script_that_fails_is_rejected() {
    on_small_stack(|| {
        let build = |d: usize| {
            let s = deep_script(d, 500);
            tx_cbor(&NEGATIVE_INPUT_ID, INPUT_VALUE, Some(&s), None)
        };
        let depth = max_fitting_depth(build);
        let script = deep_script(depth, 500); // `ttl 1000 <= lock 500` is false
        let cbor = tx_cbor(&NEGATIVE_INPUT_ID, INPUT_VALUE, Some(&script), None);
        let tx = decode_transaction(CONWAY_ERA_ID, &cbor).expect("decode");
        let (ledger, utxo) = ledger_at(
            10,
            vec![(txin(NEGATIVE_INPUT_ID), native_locked_out(&script))],
        );
        let errors = mempool_errors(&tx, &utxo, &ledger, cbor.len() as u64);
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::NativeScriptFailed { .. })),
            "expected NativeScriptFailed, got {errors:?}"
        );
    });
}

/// The evaluator on a decoded maxTxSize-deep script, and on a far deeper one, plus
/// clone, compare and drop of the result.
#[test]
fn deep_native_script_evaluates_clones_compares_and_drops() {
    on_small_stack(|| {
        for depth in [5_450usize, 100_000] {
            let ok = decode_native_script_cbor(&deep_script(depth, 2_000)).expect("decode");
            let bad = decode_native_script_cbor(&deep_script(depth, 500)).expect("decode");
            let signers = HashSet::new();
            let check =
                |s: &NativeScript| evaluate_native_script(s, &signers, None, Some(SlotNo(TTL)));
            assert!(check(&ok), "depth {depth}: lock 2000 >= ttl 1000");
            assert!(!check(&bad), "depth {depth}: lock 500 < ttl 1000");
            // No upper bound at all: `invalid_hereafter = None` never satisfies the leaf.
            assert!(!evaluate_native_script(&ok, &signers, None, None));
            let copy = ok.clone();
            assert!(copy == ok);
            assert!(copy != bad);
            drop(copy);
            drop(bad);
            drop(ok);
        }
    });
}

/// A maxTxSize-deep script as a REFERENCE script of an output: decode, mempool, apply,
/// and the stored UTxO round-trips through bincode (the UTxO store's format).
#[test]
fn deep_native_reference_script_is_admitted_applied_and_stored() {
    on_small_stack(|| {
        let build = |d: usize| {
            let s = deep_script(d, 2_000);
            tx_cbor(&PLAIN_INPUT_ID, BIG_INPUT_VALUE, None, Some(&s))
        };
        let fit = max_fitting_depth(build);
        assert!(
            fit >= 4_000,
            "max reference-script depth within maxTxSize: {fit}"
        );
        let script = deep_script(fit, 2_000);
        let (ledger, hash) = admit_and_apply(
            tx_cbor(&PLAIN_INPUT_ID, BIG_INPUT_VALUE, None, Some(&script)),
            CONWAY_ERA_ID,
            Era::Conway,
            10,
            vec![(txin(PLAIN_INPUT_ID), byron_out(BIG_INPUT_VALUE))],
            "reference script",
        );
        let stored = ledger
            .utxo
            .utxo_set
            .lookup(&TransactionInput {
                transaction_id: hash,
                index: 0,
            })
            .expect("the output was created");
        let Some(ScriptRef::NativeScript { script: ns, .. }) = &stored.script_ref else {
            panic!("the reference script must be a native script");
        };
        let expected = decode_native_script_cbor(&script).expect("decode");
        assert!(
            *ns == expected,
            "the stored script is the decoded reference script"
        );
        // The UTxO store keeps outputs as bincode: the deep script must round-trip.
        let bytes = bincode::serialize(&stored).expect("serialize");
        let back: TransactionOutput = bincode::deserialize(&bytes).expect("deserialize");
        // (`raw_cbor` is not serialised; everything that is must match.)
        assert!(back.script_ref == stored.script_ref);
        assert!(back.address == stored.address && back.value == stored.value);
        let copy = stored.clone();
        assert!(copy.script_ref == back.script_ref);
    });
}
