//! Before PV9 a repeated script certificate answers to the redeemer index of
//! its FIRST occurrence.
//!
//! cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5:
//!
//! * `eras/alonzo/impl/src/Cardano/Ledger/Alonzo/UTxO.hs`,
//!   `getAlonzoScriptsNeeded`: the certificates are folded with
//!   `addUniqueTxCertPurpose`. The counter advances for every certificate, but a
//!   script-witnessed certificate equal (whole `TxCert`) to one already seen
//!   reuses the first occurrence's index. `getScriptsNeeded` of Alonzo AND
//!   Babbage is this function (`Babbage/UTxO.hs`).
//! * `eras/conway/impl/src/Cardano/Ledger/Conway/UTxO.hs`,
//!   `getConwayScriptsNeeded`: `zipAsIxItem` over the certificates, plain list
//!   position.
//! * `Alonzo/Rules/Utxow.hs`, `hasExactSetOfRedeemers`: the redeemer pointers
//!   must EXACTLY equal the needed pointers, so a redeemer at a repeat's own
//!   position is `ExtraRedeemers`.
//!
//! The transaction here is `[Delegate(S -> P), Delegate(S -> P)]` with S a
//! PlutusV2 script credential. Every tx is wire CBOR run through the production
//! decoder, and both production paths are driven: the mempool entry point
//! (`validate_transaction_with_context`, which includes Phase-2 evaluation of
//! the real script) and `apply_block(ValidateAll)`.

use std::sync::{Arc, Mutex, OnceLock};

use dugite_ledger::plutus::SlotConfig;
use dugite_ledger::state::{BlockValidationMode, LedgerState, PoolRegistration};
use dugite_ledger::utxo::UtxoSet;
use dugite_ledger::validation::{validate_transaction_with_context, ValidationError};
use dugite_primitives::address::{Address, EnterpriseAddress};
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224, Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::{
    ExUnits, OutputDatum, PlutusData, Redeemer, RedeemerTag, Transaction, TransactionInput,
    TransactionOutput,
};
use dugite_primitives::value::{Lovelace, Value};
use dugite_serialization::{compute_script_data_hash, decode_transaction};
use dugite_uplc::term::{Constant, Term};
use dugite_uplc::Program;
use minicbor::Encoder;
use std::rc::Rc;

const FUNDS_ID: [u8; 32] = [0x38; 32];
const COLLATERAL_ID: [u8; 32] = [0xC0; 32];
const FEE: u64 = 300_000;
const FUNDS_VALUE: u64 = 10_000_000;
const BABBAGE_ERA_ID: u16 = 5;
const POOL: [u8; 28] = [0x77; 28];
const OTHER_POOL: [u8; 28] = [0x78; 28];

// One global subscriber per test binary; every test filters by its own tx hash.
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

fn program(term: Term) -> Vec<u8> {
    Program {
        version: Program::version_triple(1, 0, 0),
        term,
    }
    .to_cbor()
    .expect("encode script")
}

/// `(lam _ (lam _ (con unit ())))`: a certifying validator takes TWO arguments
/// (redeemer, context) and ignores both.
fn always_succeeds_v2() -> Vec<u8> {
    program(Term::Lam(Rc::new(Term::Lam(Rc::new(Term::Const(
        Constant::Unit,
    ))))))
}

/// `(lam _ (lam _ (error)))`: fails whenever it is evaluated.
fn always_fails_v2() -> Vec<u8> {
    program(Term::Lam(Rc::new(Term::Lam(Rc::new(Term::Error)))))
}

/// `(lam _ (lam _ (lam _ (force (delay (con unit ()))))))`: a spending validator
/// (datum, redeemer, context) that locks the funds input. A Byron-locked
/// input cannot be observed by Plutus, so the funds cannot be Byron.
fn funds_script() -> Vec<u8> {
    program(Term::Lam(Rc::new(Term::Lam(Rc::new(Term::Lam(Rc::new(
        Term::Force(Rc::new(Term::Delay(Rc::new(Term::Const(Constant::Unit))))),
    )))))))
}

fn script_hash(script: &[u8]) -> Hash28 {
    let mut tagged = vec![0x02u8];
    tagged.extend_from_slice(script);
    blake2b_224(&tagged)
}

fn byron_out(lovelace: u64) -> TransactionOutput {
    TransactionOutput {
        address: dugite_ledger::byron_fixture::address(),
        value: Value::lovelace(lovelace),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

fn funds_out() -> TransactionOutput {
    TransactionOutput {
        address: Address::Enterprise(EnterpriseAddress {
            network: NetworkId::Mainnet,
            payment: Credential::Script(script_hash(&funds_script())),
        }),
        value: Value::lovelace(FUNDS_VALUE),
        datum: OutputDatum::InlineDatum {
            data: PlutusData::Constr(0, vec![]),
            raw_cbor: None,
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

/// A ledger whose stake credential `script` is registered and whose pools
/// `POOL` and `OTHER_POOL` exist, plus the standalone `UtxoSet` for the mempool
/// entry point.
fn ledger_at(pv: u64, script: &[u8]) -> (LedgerState, UtxoSet) {
    let params = params_at(pv);
    let mut ledger = LedgerState::new(params.clone());
    ledger.epochs.protocol_params = params;
    ledger.epoch_length = 100;
    let stake = Credential::Script(script_hash(script)).to_typed_hash32();
    ledger.certs.reward_accounts.insert(stake, Lovelace(0));
    ledger.certs.stake_key_deposits.insert(stake, 2_000_000);
    let mut pools = (*ledger.certs.pool_params).clone();
    for id in [POOL, OTHER_POOL] {
        let pool_id = Hash28::from_bytes(id);
        pools.insert(
            pool_id,
            PoolRegistration {
                pool_id,
                vrf_keyhash: Hash32::from_bytes([0x11; 32]),
                pledge: Lovelace(0),
                cost: Lovelace(340_000_000),
                margin_numerator: 0,
                margin_denominator: 1,
                reward_account: vec![0xe0; 29],
                owners: vec![],
                relays: vec![],
                metadata_url: None,
                metadata_hash: None,
                bls_key: None,
            },
        );
    }
    ledger.certs.pool_params = Arc::new(pools);

    let mut utxo_set = UtxoSet::new();
    for (input, output) in [
        (txin(FUNDS_ID), funds_out()),
        (txin(COLLATERAL_ID), byron_out(5_000_000)),
    ] {
        ledger.utxo.utxo_set.insert(input.clone(), output.clone());
        utxo_set.insert(input, output);
    }
    (ledger, utxo_set)
}

/// `[2, [1, script], pool]`: `DelegStakeTxCert` with a script stake credential.
fn delegate(enc: &mut Encoder<&mut Vec<u8>>, script: &Hash28, pool: [u8; 28]) {
    enc.array(3).unwrap();
    enc.u8(2).unwrap();
    enc.array(2).unwrap();
    enc.u8(1).unwrap();
    enc.bytes(script.as_bytes()).unwrap();
    enc.bytes(&pool).unwrap();
}

/// Wire CBOR of a Babbage-shaped tx whose certificates delegate the stake
/// credential of `script` to each pool in `pools`, in order, carrying one Cert
/// redeemer per entry of `cert_redeemers`. `salt` makes every tx hash unique.
fn build_tx_cbor(
    pv: u64,
    script: &[u8],
    pools: &[[u8; 28]],
    cert_redeemers: &[u32],
    salt: u64,
) -> Vec<u8> {
    let fee = FEE + salt;
    let params = params_at(pv);
    let ex = (100_000u64, 10_000_000u64);
    let sh = script_hash(script);

    let mut redeemers = Vec::new();
    {
        let mut e = Encoder::new(&mut redeemers);
        e.array(1 + cert_redeemers.len() as u64).unwrap();
        // Spend#0 for the script-locked funds input, then the Cert redeemers.
        for (tag, ix) in std::iter::once((0u8, 0u32)).chain(cert_redeemers.iter().map(|i| (2, *i)))
        {
            e.array(4).unwrap();
            e.u8(tag).unwrap();
            e.u32(ix).unwrap();
            e.tag(minicbor::data::Tag::new(121)).unwrap();
            e.array(0).unwrap();
            e.array(2).unwrap();
            e.u64(ex.0).unwrap();
            e.u64(ex.1).unwrap();
        }
    }
    let typed: Vec<Redeemer> = std::iter::once((RedeemerTag::Spend, 0u32))
        .chain(cert_redeemers.iter().map(|i| (RedeemerTag::Cert, *i)))
        .map(|(tag, index)| Redeemer {
            tag,
            index,
            data: PlutusData::Constr(0, vec![]),
            ex_units: ExUnits {
                mem: ex.0,
                steps: ex.1,
            },
        })
        .collect();
    let sdh = compute_script_data_hash(
        &typed,
        &[],
        &params.cost_models,
        false,
        true,
        false,
        Some(&redeemers),
        None,
        false,
    );

    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    enc.array(4).unwrap();
    enc.map(6).unwrap();
    enc.u8(0).unwrap();
    enc.array(1).unwrap();
    enc.array(2).unwrap();
    enc.bytes(&FUNDS_ID).unwrap();
    enc.u8(0).unwrap();
    enc.u8(1).unwrap();
    enc.array(1).unwrap();
    enc.map(2).unwrap();
    enc.u8(0).unwrap();
    let mut recipient = vec![0x61u8];
    recipient.extend_from_slice(&[0xBB; 28]);
    enc.bytes(&recipient).unwrap();
    enc.u8(1).unwrap();
    enc.u64(FUNDS_VALUE - fee).unwrap();
    enc.u8(2).unwrap();
    enc.u64(fee).unwrap();
    enc.u8(4).unwrap();
    enc.array(pools.len() as u64).unwrap();
    for pool in pools {
        delegate(&mut enc, &sh, *pool);
    }
    enc.u8(11).unwrap();
    enc.bytes(sdh.as_bytes()).unwrap();
    enc.u8(13).unwrap();
    enc.array(1).unwrap();
    enc.array(2).unwrap();
    enc.bytes(&COLLATERAL_ID).unwrap();
    enc.u8(0).unwrap();
    // witness set: redeemers (5), plutus v2 scripts (6)
    enc.map(2).unwrap();
    enc.u8(5).unwrap();
    enc.writer_mut().extend_from_slice(&redeemers);
    enc.u8(6).unwrap();
    enc.array(2).unwrap();
    enc.bytes(script).unwrap();
    enc.bytes(&funds_script()).unwrap();
    enc.bool(true).unwrap();
    enc.null().unwrap();
    buf
}

fn decode(cbor: &[u8]) -> Transaction {
    let mut tx = decode_transaction(BABBAGE_ERA_ID, cbor).expect("decode");
    // The spent input is at the fixture Byron address: it needs its witness.
    tx.witness_set
        .vkey_witnesses
        .push(dugite_ledger::byron_fixture::witness(&tx.hash));
    tx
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

fn is_cert_missing(e: &ValidationError, want: u32) -> bool {
    matches!(e, ValidationError::MissingRedeemer { tag, index, .. } if tag == "Cert" && *index == want)
}

fn is_cert_extra(e: &ValidationError, want: u32) -> bool {
    matches!(e, ValidationError::ExtraRedeemer { tag, index } if tag == "Cert" && *index == want)
}

fn cert_redeemer_errors(errors: &[ValidationError]) -> Vec<&ValidationError> {
    errors
        .iter()
        .filter(|e| {
            matches!(e, ValidationError::MissingRedeemer { tag, .. } if tag == "Cert")
                || matches!(e, ValidationError::ExtraRedeemer { tag, .. } if tag == "Cert")
        })
        .collect()
}

// ---------------------------------------------------------------------------
// PV8 (Babbage): `[Delegate(S->P), Delegate(S->P)]` needs ONLY Cert#0.
// ---------------------------------------------------------------------------

#[test]
fn control_a_single_delegation_with_cert0_is_accepted() {
    let script = always_succeeds_v2();
    let (ledger, utxo) = ledger_at(8, &script);
    let tx = decode(&build_tx_cbor(8, &script, &[POOL], &[0], 1));
    assert_eq!(tx.body.certificates.len(), 1);
    let errors = mempool_errors(&ledger, &utxo, &tx);
    assert!(errors.is_empty(), "control must pass; got {errors:?}");
}

#[test]
fn pv8_duplicate_delegation_with_cert0_only_is_accepted_by_mempool_validation() {
    let script = always_succeeds_v2();
    let (ledger, utxo) = ledger_at(8, &script);
    let tx = decode(&build_tx_cbor(8, &script, &[POOL, POOL], &[0], 2));
    assert_eq!(
        tx.body.certificates.len(),
        2,
        "the duplicate must survive the production decoder"
    );
    assert_eq!(tx.body.certificates[0], tx.body.certificates[1]);
    let errors = mempool_errors(&ledger, &utxo, &tx);
    assert!(
        errors.is_empty(),
        "addUniqueTxCertPurpose: the repeat reuses index 0, so Cert#0 is the whole \
         needed set and the real script runs to success; got {errors:?}"
    );
}

#[test]
fn pv8_duplicate_delegation_with_cert0_only_is_accepted_by_apply_block_validate_all() {
    let script = always_succeeds_v2();
    let (ledger, _utxo) = ledger_at(8, &script);
    let tx = decode(&build_tx_cbor(8, &script, &[POOL, POOL], &[0], 3));
    assert_eq!(tx.body.certificates.len(), 2);
    let (result, warns) = apply_single_tx_block(ledger, tx, Era::Babbage, 8);
    assert!(result.is_ok(), "ValidateAll must accept; got {result:?}");
    assert!(
        warns.is_empty(),
        "no Phase-1 or Phase-2 divergence; got {warns:?}"
    );
}

/// Phase-2 is really reached for the first-occurrence redeemer: with a script
/// that always fails, the duplicate tx is rejected for the SCRIPT, not for a
/// missing or extra redeemer.
#[test]
fn pv8_duplicate_delegation_runs_the_script_for_the_first_occurrence_redeemer() {
    let script = always_fails_v2();
    let (ledger, utxo) = ledger_at(8, &script);
    let tx = decode(&build_tx_cbor(8, &script, &[POOL, POOL], &[0], 4));
    let errors = mempool_errors(&ledger, &utxo, &tx);
    assert!(
        cert_redeemer_errors(&errors).is_empty(),
        "redeemer set is exact; got {errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ValidationError::ScriptFailed(_))),
        "Phase-2 must evaluate the failing script; got {errors:?}"
    );
}

/// The FALSE ACCEPT direction: a redeemer at the repeat's own position is
/// `ExtraRedeemers [(Cert,1)]` in Haskell.
#[test]
fn pv8_duplicate_delegation_with_cert0_and_cert1_is_rejected_as_extra() {
    let script = always_succeeds_v2();
    let (ledger, utxo) = ledger_at(8, &script);
    let tx = decode(&build_tx_cbor(8, &script, &[POOL, POOL], &[0, 1], 5));
    let errors = mempool_errors(&ledger, &utxo, &tx);
    assert!(
        errors.iter().any(|e| is_cert_extra(e, 1)),
        "Cert#1 is not a needed pointer; got {errors:?}"
    );
    assert!(
        !errors.iter().any(|e| is_cert_missing(e, 0)),
        "Cert#0 is present; got {errors:?}"
    );
}

#[test]
fn pv8_duplicate_delegation_with_cert1_only_is_missing_cert0_and_extra_cert1() {
    let script = always_succeeds_v2();
    let (ledger, utxo) = ledger_at(8, &script);
    let tx = decode(&build_tx_cbor(8, &script, &[POOL, POOL], &[1], 6));
    let errors = mempool_errors(&ledger, &utxo, &tx);
    assert!(
        errors.iter().any(|e| is_cert_missing(e, 0)),
        "got {errors:?}"
    );
    assert!(errors.iter().any(|e| is_cert_extra(e, 1)), "got {errors:?}");
    assert!(
        !errors.iter().any(|e| is_cert_missing(e, 1)),
        "the repeat is not a separate needed pointer; got {errors:?}"
    );
}

/// Different certificates are different purposes: the dedup key is the WHOLE
/// certificate, not the credential.
#[test]
fn pv8_delegations_to_different_pools_are_not_duplicates() {
    let script = always_succeeds_v2();
    let (ledger, utxo) = ledger_at(8, &script);
    let both = decode(&build_tx_cbor(8, &script, &[POOL, OTHER_POOL], &[0, 1], 7));
    let errors = mempool_errors(&ledger, &utxo, &both);
    assert!(errors.is_empty(), "both indices are needed; got {errors:?}");

    let only0 = decode(&build_tx_cbor(8, &script, &[POOL, OTHER_POOL], &[0], 8));
    let errors = mempool_errors(&ledger, &utxo, &only0);
    assert!(
        errors.iter().any(|e| is_cert_missing(e, 1)),
        "distinct certs each need their own redeemer; got {errors:?}"
    );
}

// ---------------------------------------------------------------------------
// PV9+ (Conway): plain list position. Unchanged.
// ---------------------------------------------------------------------------

#[test]
fn pv9_duplicate_delegation_is_positional() {
    let script = always_succeeds_v2();
    let (ledger, utxo) = ledger_at(9, &script);

    let only0 = decode(&build_tx_cbor(9, &script, &[POOL, POOL], &[0], 9));
    let errors = mempool_errors(&ledger, &utxo, &only0);
    assert!(
        errors.iter().any(|e| is_cert_missing(e, 1)),
        "Conway needs one redeemer per certificate position; got {errors:?}"
    );

    let both = decode(&build_tx_cbor(9, &script, &[POOL, POOL], &[0, 1], 10));
    let errors = mempool_errors(&ledger, &utxo, &both);
    assert!(
        cert_redeemer_errors(&errors).is_empty(),
        "Cert#0 and Cert#1 are both needed at PV9; got {errors:?}"
    );
}
