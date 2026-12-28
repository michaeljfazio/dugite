//! A block whose transaction carries the `RecD` aux-data form `9f ff a0 80` must decode, and the
//! transaction must apply under `ValidateAll` with the aux-data hash matching.
//!
//! In Haskell (`cardano-ledger` `f649f975`, `Coders.hs:482` + `Decoder.hs:700-708`) below decoder
//! version 12 a `RecD` record is read as the head, an immediate break, then its fields as siblings:
//! the aux data `9f ff a0 80` is `[metadata = {}, scripts = []]` and its hash preimage is all four
//! bytes. The block envelope used to measure the inner block structurally, which took `9f ff` for a
//! complete empty array, ended the aux-data entry there and truncated the block, so a block the
//! network accepts was refused (issue #1221).
//!
//! The block is built as wire bytes and put through `decode_block` and `decode_block_minimal`; its
//! transaction is then applied with `apply_block(ValidateAll)`, exactly as the sync pipeline does
//! after decoding (`apply_block` logs a transaction's validation failure instead of returning it, so
//! the WARN lines are captured, and the mempool entry point is asked too). A control with the same
//! block and a WRONG aux hash must still fail, which shows the hash is really compared against the
//! span the decoder kept.

use dugite_ledger::plutus::SlotConfig;
use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_ledger::utxo::UtxoSet;
use dugite_ledger::validation::validate_transaction_with_context;
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_256, Hash32};
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::{
    OutputDatum, Transaction, TransactionInput, TransactionOutput,
};
use dugite_primitives::value::Value;
use dugite_serialization::{decode_block, decode_block_minimal};
use std::sync::{Arc, Mutex, OnceLock};

// Capture of the WARN lines `apply_block` emits for a failure it tolerates: `apply_block` does not
// return a transaction's validation failure, it logs it.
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

const INPUT_ID: [u8; 32] = [0x77; 32];
const FEE: u64 = 2_000_000;
const INPUT_VALUE: u64 = 10_000_000;
const AUX: [u8; 4] = [0x9f, 0xff, 0xa0, 0x80];

fn conway_fixture_header() -> Vec<u8> {
    let path = format!(
        "{}/../dugite-serialization/tests/test_vectors/conway.hex",
        env!("CARGO_MANIFEST_DIR")
    );
    let full = hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap();
    let mut d = minicbor::Decoder::new(&full);
    d.array().unwrap();
    d.u64().unwrap();
    d.array().unwrap();
    let hs = d.position();
    d.skip().unwrap();
    full[hs..d.position()].to_vec()
}

fn bstr32(b: &[u8; 32]) -> Vec<u8> {
    let mut v = vec![0x58, 0x20];
    v.extend_from_slice(b);
    v
}

/// The wire bytes of a Conway block with one tx whose body names `aux_hash`.
fn block_bytes(aux_hash: &[u8; 32]) -> Vec<u8> {
    let mut body = vec![0xa4];
    // inputs: [[txid, 0]]
    body.extend([0x00, 0x81, 0x82]);
    body.extend(bstr32(&INPUT_ID));
    body.push(0x00);
    // outputs: [{0: addr, 1: coin}]
    body.extend([0x01, 0x81, 0xa2, 0x00, 0x58, 0x1d, 0x61]);
    body.extend([0xbb; 28]);
    body.push(0x01);
    body.push(0x1a);
    body.extend(((INPUT_VALUE - FEE) as u32).to_be_bytes());
    // fee, aux hash
    body.extend([0x02, 0x1a]);
    body.extend((FEE as u32).to_be_bytes());
    body.push(0x07);
    body.extend(bstr32(aux_hash));

    let mut b = vec![0x82, 0x07, 0x85];
    b.extend(conway_fixture_header());
    b.push(0x81);
    b.extend(body);
    b.extend([0x81, 0xa0]); // one empty witness set
    b.extend([0xa1, 0x00]); // aux data map {0: ..}
    b.extend(AUX);
    b.push(0x80); // no invalid transactions
    b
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

fn block_of(tx: Transaction) -> Block {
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
                major: 10,
                minor: 0,
            },
            kes_signature: vec![],
        },
        transactions: vec![tx],
        era: Era::Conway,
        raw_cbor: None,
        byron: None,
        dijkstra: None,
    }
}

fn ledger() -> LedgerState {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 10;
    let mut ledger = LedgerState::new(params.clone());
    ledger.epochs.protocol_params = params;
    ledger.epoch_length = 100;
    ledger.utxo.utxo_set.insert(
        TransactionInput {
            transaction_id: Hash32::from_bytes(INPUT_ID),
            index: 0,
        },
        byron_out(INPUT_VALUE),
    );
    ledger
}

/// The mempool entry point's verdict on `tx` against the test ledger.
fn mempool_errors(tx: &Transaction, ledger: &LedgerState) -> Vec<String> {
    let mut utxo = UtxoSet::new();
    utxo.insert(
        TransactionInput {
            transaction_id: Hash32::from_bytes(INPUT_ID),
            index: 0,
        },
        byron_out(INPUT_VALUE),
    );
    let size = tx.raw_cbor.as_ref().map_or(0, |c| c.len() as u64);
    validate_transaction_with_context(
        tx,
        &utxo,
        &ledger.epochs.protocol_params,
        100,
        size,
        Some(&SlotConfig::preview()),
        ledger.mempool_validation_context(),
    )
    .err()
    .unwrap_or_default()
    .iter()
    .map(|e| e.to_string())
    .collect()
}

#[test]
fn block_with_break_first_aux_data_decodes_and_applies_with_the_hash_matching() {
    let _ = captured();
    let hash = *blake2b_256(&AUX).as_bytes();
    let bytes = block_bytes(&hash);
    for (mode, decoded) in [
        ("decode_block", decode_block(&bytes)),
        ("decode_block_minimal", decode_block_minimal(&bytes)),
    ] {
        let block = decoded.unwrap_or_else(|e| panic!("{mode}: {e}"));
        assert_eq!(
            block.transactions.len(),
            1,
            "{mode}: the block was truncated"
        );
        let mut tx = block.transactions[0].clone();
        // The spent input is at the fixture Byron address: it needs its witness.
        tx.witness_set
            .vkey_witnesses
            .push(dugite_ledger::byron_fixture::witness(&tx.hash));
        let aux = tx.auxiliary_data.as_ref().expect("aux data");
        assert_eq!(aux.raw_cbor.as_deref(), Some(&AUX[..]), "{mode}: preimage");
        assert_eq!(
            tx.body.auxiliary_data_hash.map(|h| *h.as_bytes()),
            Some(hash),
            "{mode}: body hash"
        );

        let mut ledger = ledger();
        assert_eq!(
            mempool_errors(&tx, &ledger),
            Vec::<String>::new(),
            "{mode}: the mempool validation entry point"
        );
        let tx_hash = tx.hash;
        ledger
            .apply_block(&block_of(tx), BlockValidationMode::ValidateAll)
            .unwrap_or_else(|e| panic!("{mode}: apply_block: {e}"));
        let warns = log_lines_for(&tx_hash);
        assert!(warns.is_empty(), "{mode}: apply_block warned: {warns:?}");
    }
}

/// The control: the same block naming a different aux hash is refused, so the acceptance above
/// is the hash check passing against the whole `9f ff a0 80` span, not the check being skipped.
#[test]
fn the_aux_hash_is_compared_against_the_whole_span() {
    let _ = captured();
    // the hash of the structural prefix `9f ff` only: what a truncating walker would hash
    let wrong = *blake2b_256(&AUX[..2]).as_bytes();
    let block = decode_block(&block_bytes(&wrong)).expect("decodes");
    let tx = block.transactions[0].clone();
    let ledger = ledger();
    let errors = mempool_errors(&tx, &ledger);
    assert!(
        errors.iter().any(|e| {
            let e = e.to_lowercase();
            e.contains("metadata") || e.contains("auxiliary")
        }),
        "a wrong aux hash must be refused as such: {errors:?}"
    );
}
