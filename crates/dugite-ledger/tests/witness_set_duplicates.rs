//! A transaction's witnesses are `Set`s: two entries that are EQUAL under the
//! set's `Ord` are ONE witness, and Dijkstra rejects the duplicate outright.
//!
//! cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5:
//!
//! * `libs/cardano-ledger-core/src/Cardano/Ledger/Keys/Bootstrap.hs` L108-109:
//!   `instance Ord BootstrapWitness where compare = comparing
//!   bootstrapWitKeyHash`. Two bootstrap witnesses with the same key hash are
//!   equal, whatever their signatures.
//! * `libs/cardano-ledger-core/src/Cardano/Ledger/Keys/WitVKey.hs` L58-68:
//!   `compare x y = comparing wvkKeyHash x y <> comparing (hashTxBodySignature
//!   . wvkSignature) x y`. A vkey witness is equal to another only when the
//!   key AND the signature are the same, so the same key with two different
//!   signatures is TWO elements, and both are verified.
//! * `eras/shelley/impl/src/Cardano/Ledger/Shelley/TxWits.hs` L237/L249 and
//!   `eras/alonzo/impl/src/Cardano/Ledger/Alonzo/TxWits.hs` L618/L631/L658/L668
//!   (Shelley through Conway): the sets are `Set.fromList`. `Data.Set.insert`
//!   REPLACES an equal element, so the LAST duplicate survives.
//! * The same Alonzo `TxWits.hs` L616-621 (`addrWitsSetDecoder`): from decoder
//!   version 12 (`eraProtVerLow @DijkstraEra`) the decoder is
//!   `decodeNonEmptySetLikeEnforceNoDuplicates`, so a duplicate is a decode
//!   failure.
//!
//! Every transaction here is built as wire CBOR and decoded by the production
//! decoder, then validated on both production paths: the mempool entry point
//! (`validate_transaction_with_context` over `mempool_validation_context`) and
//! `apply_block(ValidateAll)`.

use std::sync::{Arc, Mutex, OnceLock};

use dugite_crypto::keys::PaymentSigningKey;
use dugite_ledger::plutus::SlotConfig;
use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_ledger::utxo::UtxoSet;
use dugite_ledger::validation::{validate_transaction_with_context, ValidationError};
use dugite_primitives::address::{Address, ByronAddress};
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224, blake2b_256, Hash32};
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::{
    OutputDatum, Transaction, TransactionInput, TransactionOutput,
};
use dugite_primitives::value::Value;
use dugite_serialization::decode_transaction_for_era;
use minicbor::Encoder;
use sha3::{Digest, Sha3_256};

const INPUT_ID: [u8; 32] = [0x93; 32];
const INPUT_VALUE: u64 = 100_000_000;
const FEE: u64 = 1_000_000;

/// Every era whose decoder keeps a witness `Set` with `Set.fromList` semantics.
const LENIENT_ERAS: [(Era, u64); 6] = [
    (Era::Shelley, 2),
    (Era::Allegra, 3),
    (Era::Mary, 4),
    (Era::Alonzo, 5),
    (Era::Babbage, 7),
    (Era::Conway, 9),
];

/// Record a failed check against its era and keep going, so that one run names
/// EVERY era that diverges instead of stopping at the first.
macro_rules! soft {
    ($problems:expr, $cond:expr, $($msg:tt)+) => {
        if !$cond {
            $problems.push(format!($($msg)+));
        }
    };
}

// ---------------------------------------------------------------------------
// WARN capture for `apply_block`, which tolerates a Phase-1 failure and logs it.
// One global subscriber per test binary; every test filters by its own tx hash.
// ---------------------------------------------------------------------------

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
// Fixture: a signer, the address that input sits at, and the tx around it.
// ---------------------------------------------------------------------------

/// How the spent input is locked, hence which witness authorises the spend.
#[derive(Clone)]
enum Lock {
    /// Byron address whose root is `bootstrapWitKeyHash` of the signer.
    ByronRoot,
    /// Enterprise key address of the signer's key hash.
    KeyHash,
    /// Enterprise script address of this native script's hash.
    NativeScript(Vec<u8>),
}

struct Signer {
    sk: PaymentSigningKey,
    vkey: Vec<u8>,
    chain_code: Vec<u8>,
    attributes: Vec<u8>,
}

impl Signer {
    fn new(seed: u8) -> Self {
        let sk = PaymentSigningKey::from_bytes(&[seed; 32]).expect("seed is a valid key");
        let vkey = sk.verification_key().to_bytes().to_vec();
        Signer {
            sk,
            vkey,
            chain_code: vec![0x5C; 32],
            attributes: vec![0xa0], // empty address-attribute map
        }
    }

    /// `bootstrapWitKeyHash`, rebuilt independently of production code:
    /// `blake2b_224(sha3_256(0x83 00 82 00 58 40 || key || chain code || attrs))`.
    fn bootstrap_root(&self) -> [u8; 28] {
        let mut bytes = vec![0x83, 0x00, 0x82, 0x00, 0x58, 0x40];
        bytes.extend_from_slice(&self.vkey);
        bytes.extend_from_slice(&self.chain_code);
        bytes.extend_from_slice(&self.attributes);
        let digest: [u8; 32] = Sha3_256::digest(&bytes).into();
        *blake2b_224(&digest).as_bytes()
    }

    fn key_hash(&self) -> [u8; 28] {
        *blake2b_224(&self.vkey).as_bytes()
    }
}

fn byron_payload(root: &[u8; 28]) -> Vec<u8> {
    let mut inner = Vec::new();
    let mut e = Encoder::new(&mut inner);
    e.array(3).unwrap();
    e.bytes(root).unwrap();
    e.map(0).unwrap();
    e.u8(0).unwrap();
    let mut outer = Vec::new();
    let mut e = Encoder::new(&mut outer);
    e.array(2).unwrap();
    e.tag(minicbor::data::Tag::new(24)).unwrap();
    e.bytes(&inner).unwrap();
    e.u32(0).unwrap(); // CRC is not checked
    outer
}

fn native_script_pubkey(key_hash: &[u8; 28]) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut e = Encoder::new(&mut buf);
    e.array(2).unwrap();
    e.u8(0).unwrap();
    e.bytes(key_hash).unwrap();
    buf
}

fn native_script_hash(raw: &[u8]) -> [u8; 28] {
    let mut tagged = vec![0x00u8];
    tagged.extend_from_slice(raw);
    *blake2b_224(&tagged).as_bytes()
}

fn input_output(signer: &Signer, lock: &Lock) -> TransactionOutput {
    let address = match lock {
        Lock::ByronRoot => Address::Byron(ByronAddress {
            payload: byron_payload(&signer.bootstrap_root()),
        }),
        Lock::KeyHash => {
            let mut raw = vec![0x61u8];
            raw.extend_from_slice(&signer.key_hash());
            Address::from_bytes(&raw).expect("enterprise key address")
        }
        Lock::NativeScript(script) => {
            let mut raw = vec![0x71u8];
            raw.extend_from_slice(&native_script_hash(script));
            Address::from_bytes(&raw).expect("enterprise script address")
        }
    };
    TransactionOutput {
        address,
        value: Value::lovelace(INPUT_VALUE),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

fn input() -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes(INPUT_ID),
        index: 0,
    }
}

fn params_at(pv: u64) -> ProtocolParameters {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = pv;
    params
}

/// The tx body, as wire CBOR. `salt` varies the fee so that every test builds
/// a tx with its OWN hash (the WARN sink is shared by the whole test binary).
fn body_cbor(salt: u64) -> Vec<u8> {
    let fee = FEE + salt;
    let mut buf = Vec::new();
    let mut e = Encoder::new(&mut buf);
    e.map(4).unwrap();
    e.u8(0).unwrap();
    e.array(1).unwrap();
    e.array(2).unwrap();
    e.bytes(&INPUT_ID).unwrap();
    e.u8(0).unwrap();
    e.u8(1).unwrap();
    e.array(1).unwrap();
    e.array(2).unwrap(); // legacy `[address, coin]` output, valid in every era
    let mut recipient = vec![0x61u8];
    recipient.extend_from_slice(&[0xBB; 28]);
    e.bytes(&recipient).unwrap();
    e.u64(INPUT_VALUE - fee).unwrap();
    e.u8(2).unwrap();
    e.u64(fee).unwrap();
    e.u8(3).unwrap();
    e.u64(1_000_000).unwrap();
    buf
}

/// One bootstrap witness as it sits on the wire.
fn bootstrap_wit(signer: &Signer, signature: &[u8]) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut e = Encoder::new(&mut buf);
    e.array(4).unwrap();
    e.bytes(&signer.vkey).unwrap();
    e.bytes(signature).unwrap();
    e.bytes(&signer.chain_code).unwrap();
    e.bytes(&signer.attributes).unwrap();
    buf
}

fn vkey_wit(signer: &Signer, signature: &[u8]) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut e = Encoder::new(&mut buf);
    e.array(2).unwrap();
    e.bytes(&signer.vkey).unwrap();
    e.bytes(signature).unwrap();
    buf
}

/// A signature that is the right length and does NOT verify.
fn bad_signature(good: &[u8]) -> Vec<u8> {
    let mut bad = good.to_vec();
    bad[0] ^= 0xFF;
    bad
}

/// The witness set's entries, each already CBOR-encoded.
#[derive(Default, Clone)]
struct Wits {
    vkeys: Vec<Vec<u8>>,
    natives: Vec<Vec<u8>>,
    bootstraps: Vec<Vec<u8>>,
}

fn encode_wits(wits: &Wits, era: Era) -> Vec<u8> {
    // Conway writes sets with tag 258 (optional at its decoder version); earlier
    // eras write plain arrays.
    let tagged = era >= Era::Conway;
    let mut buf = Vec::new();
    let mut e = Encoder::new(&mut buf);
    let fields: Vec<(u8, &Vec<Vec<u8>>)> = [
        (0u8, &wits.vkeys),
        (1, &wits.natives),
        (2, &wits.bootstraps),
    ]
    .into_iter()
    .filter(|(_, v)| !v.is_empty())
    .collect();
    e.map(fields.len() as u64).unwrap();
    for (key, entries) in fields {
        e.u8(key).unwrap();
        if tagged {
            e.tag(minicbor::data::Tag::new(258)).unwrap();
        }
        e.array(entries.len() as u64).unwrap();
        for entry in entries {
            e.writer_mut().extend_from_slice(entry);
        }
    }
    buf
}

/// A complete transaction of `era`, plus its hash. `witnesses` builds the
/// witness set from the tx hash, because the signatures cover it.
fn build_tx(era: Era, salt: u64, witnesses: impl FnOnce(&Hash32) -> Wits) -> (Vec<u8>, Hash32) {
    let body = body_cbor(salt);
    let hash = blake2b_256(&body);
    let wits = encode_wits(&witnesses(&hash), era);
    let mut buf = Vec::new();
    let mut e = Encoder::new(&mut buf);
    // Dijkstra and the pre-Alonzo eras have no `isValid` flag.
    let has_is_valid = (Era::Alonzo..=Era::Conway).contains(&era);
    e.array(if has_is_valid { 4 } else { 3 }).unwrap();
    e.writer_mut().extend_from_slice(&body);
    e.writer_mut().extend_from_slice(&wits);
    if has_is_valid {
        e.bool(true).unwrap();
    }
    e.null().unwrap();
    (buf, hash)
}

fn decode(era: Era, cbor: &[u8], hash: &Hash32) -> Transaction {
    let tx = decode_transaction_for_era(era, cbor).expect("decode");
    assert_eq!(&tx.hash, hash, "the decoded tx id is the body hash");
    tx
}

fn ledger_with(pv: u64, signer: &Signer, lock: &Lock) -> (LedgerState, UtxoSet) {
    let params = params_at(pv);
    let mut ledger = LedgerState::new(params.clone());
    ledger.epochs.protocol_params = params;
    ledger.epoch_length = 100;
    let out = input_output(signer, lock);
    ledger.utxo.utxo_set.insert(input(), out.clone());
    let mut utxo = UtxoSet::new();
    utxo.insert(input(), out);
    (ledger, utxo)
}

/// Mempool path: every error `validate_transaction_with_context` gives.
fn mempool_errors(ledger: &LedgerState, utxo: &UtxoSet, tx: &Transaction) -> Vec<ValidationError> {
    let size = tx.raw_cbor.as_ref().map_or(0, |c| c.len() as u64);
    validate_transaction_with_context(
        tx,
        utxo,
        &ledger.epochs.protocol_params,
        /* current_slot */ 100,
        size,
        Some(&SlotConfig::preview()),
        ledger.mempool_validation_context(),
    )
    .err()
    .unwrap_or_default()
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
            prev_nonce: None,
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
    }
}

/// Block path: a single-transaction block under `ValidateAll`. Returns the
/// apply result as text plus every WARN line that names the tx.
fn apply_single_tx_block(
    mut ledger: LedgerState,
    tx: Transaction,
    era: Era,
    pv: u64,
) -> (Result<(), String>, Vec<String>) {
    let _ = captured();
    let hash = tx.hash;
    let result = ledger
        .apply_block(&block_of(tx, era, pv), BlockValidationMode::ValidateAll)
        .map_err(|e| e.to_string());
    (result, log_lines_for(&hash))
}

fn is_bad_witness(e: &ValidationError) -> bool {
    matches!(e, ValidationError::InvalidWitnessSignature(_))
}

/// `(good, bad)` signatures of `signer` over `hash`.
fn sigs(signer: &Signer, hash: &Hash32) -> (Vec<u8>, Vec<u8>) {
    let good = signer.sk.sign(hash.as_bytes());
    let bad = bad_signature(&good);
    (good, bad)
}

fn bootstrap_tx(era: Era, salt: u64, order: &[bool]) -> (Vec<u8>, Hash32, Signer) {
    // `order[i]` is true for a GOOD signature, false for a BAD one.
    let signer = Signer::new(0x11);
    let (cbor, hash) = build_tx(era, salt, |hash| {
        let (good, bad) = sigs(&signer, hash);
        Wits {
            bootstraps: order
                .iter()
                .map(|&ok| bootstrap_wit(&signer, if ok { &good } else { &bad }))
                .collect(),
            ..Wits::default()
        }
    });
    (cbor, hash, signer)
}

// ---------------------------------------------------------------------------
// Control: the fixture is valid, so every failure below is the duplicate.
// ---------------------------------------------------------------------------

#[test]
fn control_a_single_good_bootstrap_witness_is_accepted_in_every_era() {
    for (i, (era, pv)) in LENIENT_ERAS.into_iter().enumerate() {
        let (cbor, hash, signer) = bootstrap_tx(era, 10 + i as u64, &[true]);
        let tx = decode(era, &cbor, &hash);
        let (ledger, utxo) = ledger_with(pv, &signer, &Lock::ByronRoot);
        let errors = mempool_errors(&ledger, &utxo, &tx);
        assert!(
            errors.is_empty(),
            "{era:?}: control must be valid: {errors:?}"
        );
    }
}

#[test]
fn control_a_single_good_vkey_witness_is_accepted_in_every_era() {
    for (i, (era, pv)) in LENIENT_ERAS.into_iter().enumerate() {
        let signer = Signer::new(0x22);
        let (cbor, hash) = build_tx(era, 20 + i as u64, |hash| Wits {
            vkeys: vec![vkey_wit(&signer, &sigs(&signer, hash).0)],
            ..Wits::default()
        });
        let tx = decode(era, &cbor, &hash);
        let (ledger, utxo) = ledger_with(pv, &signer, &Lock::KeyHash);
        let errors = mempool_errors(&ledger, &utxo, &tx);
        assert!(
            errors.is_empty(),
            "{era:?}: control must be valid: {errors:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Bootstrap witnesses: equal by key hash, last one survives (Shelley..Conway).
// ---------------------------------------------------------------------------

/// `[bad, good]` for ONE key: `Set.fromList` keeps the LAST, the good one, so
/// cardano-node accepts the transaction.
#[test]
fn bootstrap_bad_then_good_keeps_the_good_witness_in_every_era() {
    let mut problems = Vec::new();
    for (i, (era, pv)) in LENIENT_ERAS.into_iter().enumerate() {
        let (cbor, hash, signer) = bootstrap_tx(era, 30 + i as u64, &[false, true]);
        let tx = decode(era, &cbor, &hash);
        let kept = &tx.witness_set.bootstrap_witnesses;
        soft!(
            problems,
            kept.len() == 1,
            "{era:?}: {} witnesses kept, want one per key hash",
            kept.len()
        );
        soft!(
            problems,
            kept.last().map(|w| &w.signature) == Some(&sigs(&signer, &hash).0),
            "{era:?}: the LAST duplicate must survive"
        );
        let (ledger, utxo) = ledger_with(pv, &signer, &Lock::ByronRoot);
        let errors = mempool_errors(&ledger, &utxo, &tx);
        soft!(
            problems,
            errors.is_empty(),
            "{era:?}: Haskell keeps the good witness and accepts; got {errors:?}"
        );
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

/// `[good, bad]` for ONE key: the LAST, the bad one, survives, so
/// cardano-node rejects the transaction.
#[test]
fn bootstrap_good_then_bad_keeps_the_bad_witness_in_every_era() {
    let mut problems = Vec::new();
    for (i, (era, pv)) in LENIENT_ERAS.into_iter().enumerate() {
        let (cbor, hash, signer) = bootstrap_tx(era, 40 + i as u64, &[true, false]);
        let tx = decode(era, &cbor, &hash);
        let kept = &tx.witness_set.bootstrap_witnesses;
        soft!(
            problems,
            kept.len() == 1,
            "{era:?}: {} witnesses kept, want one per key hash",
            kept.len()
        );
        soft!(
            problems,
            kept.last().map(|w| &w.signature) == Some(&sigs(&signer, &hash).1),
            "{era:?}: the LAST duplicate must survive"
        );
        let (ledger, utxo) = ledger_with(pv, &signer, &Lock::ByronRoot);
        let errors = mempool_errors(&ledger, &utxo, &tx);
        soft!(
            problems,
            errors.iter().any(is_bad_witness),
            "{era:?}: Haskell keeps the bad witness and rejects; got {errors:?}"
        );
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

#[test]
fn bootstrap_exact_duplicate_is_one_witness_in_every_era() {
    let mut problems = Vec::new();
    for (i, (era, pv)) in LENIENT_ERAS.into_iter().enumerate() {
        let (cbor, hash, signer) = bootstrap_tx(era, 50 + i as u64, &[true, true, true]);
        let tx = decode(era, &cbor, &hash);
        let n = tx.witness_set.bootstrap_witnesses.len();
        soft!(problems, n == 1, "{era:?}: {n} witnesses kept, want one");
        // Size and fee are over the bytes on the wire, duplicates included.
        soft!(
            problems,
            tx.raw_cbor.as_deref() == Some(cbor.as_slice()),
            "{era:?}: the tx keeps its original bytes"
        );
        let (ledger, utxo) = ledger_with(pv, &signer, &Lock::ByronRoot);
        let errors = mempool_errors(&ledger, &utxo, &tx);
        soft!(problems, errors.is_empty(), "{era:?}: {errors:?}");
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

/// `bootstrapWitKeyHash` hashes the plain concatenation `key || chain code ||
/// attributes` under a constant prefix, and below decoder version 12 a chain
/// code of any length decodes. A 33-byte chain code with empty attributes and a
/// 32-byte one with the last byte moved into the attributes therefore have the
/// SAME key hash: they are one element, the last wins, and the ledger's own
/// address-root derivation (`compute_bootstrap_root`, which covers the Byron
/// input here) agrees with the decoder's key hash.
#[test]
fn bootstrap_witnesses_with_a_33_and_a_32_byte_chain_code_and_one_key_hash_collapse() {
    let signer = Signer::new(0x11);
    let mut long_cc = signer.chain_code.clone();
    long_cc.extend_from_slice(&signer.attributes);
    let wit = |chain_code: &[u8], attributes: &[u8], signature: &[u8]| {
        let mut buf = Vec::new();
        let mut e = Encoder::new(&mut buf);
        e.array(4).unwrap();
        e.bytes(&signer.vkey).unwrap();
        e.bytes(signature).unwrap();
        e.bytes(chain_code).unwrap();
        e.bytes(attributes).unwrap();
        buf
    };
    for (j, bad_first) in [true, false].into_iter().enumerate() {
        let (cbor, hash) = build_tx(Era::Conway, 150 + j as u64, |hash| {
            let (good, bad) = sigs(&signer, hash);
            let short = wit(&signer.chain_code, &signer.attributes, &bad);
            let long = wit(&long_cc, &[], &good);
            Wits {
                bootstraps: if bad_first {
                    vec![short, long]
                } else {
                    vec![long, short]
                },
                ..Wits::default()
            }
        });
        let tx = decode(Era::Conway, &cbor, &hash);
        let kept = &tx.witness_set.bootstrap_witnesses;
        assert_eq!(kept.len(), 1, "bad_first={bad_first}: one key hash");
        // The 33-byte-chain-code witness carries the good signature in both
        // orders; the LAST of the pair survives, so only `bad_first` accepts.
        let (ledger, utxo) = ledger_with(9, &signer, &Lock::ByronRoot);
        let errors = mempool_errors(&ledger, &utxo, &tx);
        assert_eq!(
            errors.is_empty(),
            bad_first,
            "bad_first={bad_first}: the last of the pair decides; got {errors:?}"
        );
    }
}

/// Bootstrap witnesses of DIFFERENT keys are different elements and are all kept.
#[test]
fn bootstrap_witnesses_of_different_keys_are_all_kept() {
    let a = Signer::new(0x11);
    let b = Signer::new(0x12);
    for (i, (era, _)) in LENIENT_ERAS.into_iter().enumerate() {
        let (cbor, hash) = build_tx(era, 60 + i as u64, |hash| Wits {
            bootstraps: vec![
                bootstrap_wit(&a, &sigs(&a, hash).0),
                bootstrap_wit(&b, &sigs(&b, hash).0),
            ],
            ..Wits::default()
        });
        let tx = decode(era, &cbor, &hash);
        assert_eq!(tx.witness_set.bootstrap_witnesses.len(), 2, "{era:?}");
    }
}

// ---------------------------------------------------------------------------
// VKey witnesses: equal only when key AND signature are equal.
// ---------------------------------------------------------------------------

#[test]
fn vkey_exact_duplicate_is_one_witness_in_every_era() {
    let mut problems = Vec::new();
    for (i, (era, pv)) in LENIENT_ERAS.into_iter().enumerate() {
        let signer = Signer::new(0x22);
        let (cbor, hash) = build_tx(era, 70 + i as u64, |hash| {
            let w = vkey_wit(&signer, &sigs(&signer, hash).0);
            Wits {
                vkeys: vec![w.clone(), w],
                ..Wits::default()
            }
        });
        let tx = decode(era, &cbor, &hash);
        let n = tx.witness_set.vkey_witnesses.len();
        soft!(problems, n == 1, "{era:?}: {n} witnesses kept, want one");
        let (ledger, utxo) = ledger_with(pv, &signer, &Lock::KeyHash);
        let errors = mempool_errors(&ledger, &utxo, &tx);
        soft!(problems, errors.is_empty(), "{era:?}: {errors:?}");
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

/// The same key with two different signatures is TWO set elements (the `Ord`
/// breaks the key-hash tie on the signature hash), so BOTH are verified and
/// the bad one rejects the transaction, in either order. The tempting
/// "collapse by key hash" fix would accept `[bad, good]`.
#[test]
fn vkey_same_key_different_signatures_are_both_kept_and_both_verified() {
    for (i, (era, pv)) in LENIENT_ERAS.into_iter().enumerate() {
        for (j, bad_first) in [true, false].into_iter().enumerate() {
            let signer = Signer::new(0x22);
            let (cbor, hash) = build_tx(era, 80 + (2 * i + j) as u64, |hash| {
                let (good, bad) = sigs(&signer, hash);
                let (good, bad) = (vkey_wit(&signer, &good), vkey_wit(&signer, &bad));
                Wits {
                    vkeys: if bad_first {
                        vec![bad, good]
                    } else {
                        vec![good, bad]
                    },
                    ..Wits::default()
                }
            });
            let tx = decode(era, &cbor, &hash);
            assert_eq!(
                tx.witness_set.vkey_witnesses.len(),
                2,
                "{era:?}: distinct signatures are distinct elements"
            );
            let (ledger, utxo) = ledger_with(pv, &signer, &Lock::KeyHash);
            let errors = mempool_errors(&ledger, &utxo, &tx);
            assert!(
                errors.iter().any(is_bad_witness),
                "{era:?} bad_first={bad_first}: both are verified; got {errors:?}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Native script witnesses: a Map keyed by script hash, duplicates are identical.
// ---------------------------------------------------------------------------

/// `Map.fromList` over `(hash, script)` collapses a repeated script to one
/// entry, so the transaction is exactly as valid as with one copy.
#[test]
fn duplicate_native_script_witnesses_validate_as_one_script() {
    for (i, (era, pv)) in LENIENT_ERAS.into_iter().enumerate() {
        let signer = Signer::new(0x33);
        let script = native_script_pubkey(&signer.key_hash());
        let lock = Lock::NativeScript(script.clone());
        for (j, copies) in [1usize, 3].into_iter().enumerate() {
            let (cbor, hash) = build_tx(era, 100 + (2 * i + j) as u64, |hash| Wits {
                vkeys: vec![vkey_wit(&signer, &sigs(&signer, hash).0)],
                natives: vec![script.clone(); copies],
                ..Wits::default()
            });
            let tx = decode(era, &cbor, &hash);
            let (ledger, utxo) = ledger_with(pv, &signer, &lock);
            let errors = mempool_errors(&ledger, &utxo, &tx);
            assert!(
                errors.is_empty(),
                "{era:?} copies={copies}: a duplicated script is one script; got {errors:?}"
            );
        }
    }
}

/// A duplicated native script that FAILS fails exactly like a single one: the
/// failure is reported once, not once per copy.
#[test]
fn duplicate_failing_native_script_witnesses_fail_like_one_script() {
    let owner = Signer::new(0x33);
    let stranger = Signer::new(0x34);
    let script = native_script_pubkey(&owner.key_hash());
    let lock = Lock::NativeScript(script.clone());
    let failures = |copies: usize, salt: u64| {
        let (cbor, hash) = build_tx(Era::Conway, salt, |hash| Wits {
            // Signed by someone else: the script's key never signs.
            vkeys: vec![vkey_wit(&stranger, &sigs(&stranger, hash).0)],
            natives: vec![script.clone(); copies],
            ..Wits::default()
        });
        let tx = decode(Era::Conway, &cbor, &hash);
        let (ledger, utxo) = ledger_with(9, &owner, &lock);
        mempool_errors(&ledger, &utxo, &tx)
    };
    let one = failures(1, 120);
    let three = failures(3, 121);
    assert!(
        one.iter()
            .any(|e| matches!(e, ValidationError::NativeScriptFailed { .. })),
        "the control must fail on the script: {one:?}"
    );
    assert_eq!(
        format!("{one:?}"),
        format!("{three:?}"),
        "three copies of one script give the one script's verdict"
    );
}

// ---------------------------------------------------------------------------
// Dijkstra (decoder version 12): a duplicate is a decode failure.
// ---------------------------------------------------------------------------

fn dijkstra_decode(salt: u64, witnesses: impl FnOnce(&Hash32) -> Wits) -> bool {
    let (cbor, _) = build_tx(Era::Dijkstra, salt, witnesses);
    decode_transaction_for_era(Era::Dijkstra, &cbor).is_ok()
}

#[test]
fn dijkstra_rejects_a_duplicate_bootstrap_witness_whatever_its_signature() {
    let s = Signer::new(0x11);
    // Equal under `Ord BootstrapWitness` although the signatures differ.
    assert!(!dijkstra_decode(130, |h| {
        let (good, bad) = sigs(&s, h);
        Wits {
            bootstraps: vec![bootstrap_wit(&s, &bad), bootstrap_wit(&s, &good)],
            ..Wits::default()
        }
    }));
    assert!(!dijkstra_decode(131, |h| {
        let (good, _) = sigs(&s, h);
        Wits {
            bootstraps: vec![bootstrap_wit(&s, &good), bootstrap_wit(&s, &good)],
            ..Wits::default()
        }
    }));
}

#[test]
fn dijkstra_rejects_an_exactly_duplicated_vkey_witness() {
    let s = Signer::new(0x22);
    assert!(!dijkstra_decode(132, |h| {
        let w = vkey_wit(&s, &sigs(&s, h).0);
        Wits {
            vkeys: vec![w.clone(), w],
            ..Wits::default()
        }
    }));
}

#[test]
fn dijkstra_rejects_a_duplicated_native_script_witness() {
    let s = Signer::new(0x33);
    let script = native_script_pubkey(&s.key_hash());
    assert!(!dijkstra_decode(133, |_| Wits {
        natives: vec![script.clone(), script.clone()],
        ..Wits::default()
    }));
}

/// The boundary from the other side: nothing that is not a duplicate is
/// refused at decoder version 12.
#[test]
fn dijkstra_accepts_witnesses_that_are_not_duplicates() {
    let a = Signer::new(0x11);
    let b = Signer::new(0x12);
    let script = native_script_pubkey(&a.key_hash());
    assert!(dijkstra_decode(134, |h| {
        let (good, bad) = sigs(&a, h);
        Wits {
            // Same key, different signatures: distinct under `Ord WitVKey`.
            vkeys: vec![vkey_wit(&a, &good), vkey_wit(&a, &bad)],
            natives: vec![script.clone()],
            // Different keys: distinct bootstrap key hashes.
            bootstraps: vec![
                bootstrap_wit(&a, &sigs(&a, h).0),
                bootstrap_wit(&b, &sigs(&b, h).0),
            ],
        }
    }));
}

// ---------------------------------------------------------------------------
// Both production paths for one era: the mempool entry point and block apply.
// ---------------------------------------------------------------------------

#[test]
fn conway_bootstrap_bad_then_good_is_accepted_by_mempool_validation() {
    let (cbor, hash, signer) = bootstrap_tx(Era::Conway, 140, &[false, true]);
    let tx = decode(Era::Conway, &cbor, &hash);
    let (ledger, utxo) = ledger_with(9, &signer, &Lock::ByronRoot);
    let errors = mempool_errors(&ledger, &utxo, &tx);
    assert!(
        errors.is_empty(),
        "Haskell keeps the good witness: {errors:?}"
    );
}

#[test]
fn conway_bootstrap_bad_then_good_is_accepted_by_apply_block_validate_all() {
    let (cbor, hash, signer) = bootstrap_tx(Era::Conway, 141, &[false, true]);
    let tx = decode(Era::Conway, &cbor, &hash);
    let (ledger, _) = ledger_with(9, &signer, &Lock::ByronRoot);
    let (result, warns) = apply_single_tx_block(ledger, tx, Era::Conway, 9);
    assert!(
        result.is_ok(),
        "ValidateAll must accept the block: {result:?}"
    );
    assert!(
        warns.is_empty(),
        "apply_block must not log a Phase-1 failure for this tx; got {warns:?}"
    );
}

#[test]
fn conway_bootstrap_good_then_bad_is_rejected_by_mempool_validation() {
    let (cbor, hash, signer) = bootstrap_tx(Era::Conway, 142, &[true, false]);
    let tx = decode(Era::Conway, &cbor, &hash);
    let (ledger, utxo) = ledger_with(9, &signer, &Lock::ByronRoot);
    assert!(mempool_errors(&ledger, &utxo, &tx)
        .iter()
        .any(is_bad_witness));
}

#[test]
fn conway_bootstrap_good_then_bad_is_flagged_by_apply_block_validate_all() {
    let (cbor, hash, signer) = bootstrap_tx(Era::Conway, 143, &[true, false]);
    let tx = decode(Era::Conway, &cbor, &hash);
    let (ledger, _) = ledger_with(9, &signer, &Lock::ByronRoot);
    let (result, warns) = apply_single_tx_block(ledger, tx, Era::Conway, 9);
    assert!(
        result.is_err() || !warns.is_empty(),
        "the bad surviving witness must be flagged: result {result:?}, warns {warns:?}"
    );
}
