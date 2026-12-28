//! #1163: a native-script `n of k` threshold is a signed 64-bit `Int`.
//!
//! The reference decodes `RequireMOf m xs` with `m :: Int` (`decodeInt`) and evaluates it
//! with `isValidMOf` (cardano-ledger 95b369053fd3, `Allegra/Scripts.hs:194-195, 246-258,
//! 509-520`; `Shelley/Scripts.hs:104, 271-285, 314-323`):
//!
//! ```haskell
//! isValidMOf n SSeq.Empty = n <= 0
//! isValidMOf n (ts SSeq.:<| tss) =
//!   n <= 0 || if go ts then isValidMOf (n - 1) tss else isValidMOf n tss
//! ```
//!
//! So `[3, -1, []]` is satisfied by everyone and `[3, 4294967297, [s]]` by nobody, even
//! when `s` holds. dugite decoded the threshold as `u32` (refusing negatives, truncating
//! the rest). Each case here builds wire CBOR, decodes it with the production decoder and
//! spends a script-locked output with it through `apply_block(ValidateAll)`.

use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_ledger::utxo::UtxoSet;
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
use dugite_serialization::{
    decode_native_script_cbor_for_era, decode_transaction, encode_native_script,
};
use minicbor::Encoder;

const SCRIPT_INPUT_ID: [u8; 32] = [0x38; 32];
const FEE: u64 = 2_000_000;
const INPUT_VALUE: u64 = 10_000_000;
const CONWAY_ERA_ID: u16 = 6;
/// The transaction's `ttl`, hence its `invalid_hereafter` bound.
const TTL: u64 = 1_000;

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn native_script_hash(script: &[u8]) -> Hash28 {
    let mut tagged = vec![0x00u8];
    tagged.extend_from_slice(script);
    blake2b_224(&tagged)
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
    reference_input: Option<&[u8; 32]>,
) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    enc.array(4).unwrap();
    enc.map(if reference_input.is_some() { 5 } else { 4 })
        .unwrap();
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
    if let Some(r) = reference_input {
        enc.u8(18).unwrap();
        enc.array(1).unwrap();
        tx_in_cbor(&mut enc, r);
    }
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

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Wire bytes of `[3, threshold, [children..]]`, each child `[5, lock]`
/// (`InvalidHereafter(lock)`, satisfied iff the tx `ttl <= lock`). A child with lock
/// `2_000` holds under `ttl = 1_000`; one with lock `500` does not.
fn n_of_k(threshold: i64, locks: &[u16]) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    enc.array(3).unwrap().u8(3).unwrap().i64(threshold).unwrap();
    enc.array(locks.len() as u64).unwrap();
    for lock in locks {
        enc.array(2).unwrap().u8(5).unwrap().u16(*lock).unwrap();
    }
    buf
}

const HOLDS: u16 = 2_000;
const FAILS: u16 = 500;

const REF_INPUT_ID: [u8; 32] = [0x55; 32];

/// Spend a script-locked output with `script` through `apply_block(ValidateAll)`;
/// returns whether the block applied. With `by_reference` the script is not in the
/// witness set: it sits as a reference script on another UTxO, which went through
/// bincode (the UTxO store's format) before the block saw it.
fn spends_via(script: &[u8], by_reference: bool) -> bool {
    let mut utxos = vec![(txin(SCRIPT_INPUT_ID), native_locked_out(script))];
    let cbor = if by_reference {
        let decoded = decode_native_script_cbor_for_era(script, Era::Conway).expect("decodes");
        let holder = TransactionOutput {
            script_ref: Some(ScriptRef::NativeScript {
                script: decoded,
                raw_cbor: Some(script.to_vec()),
            }),
            ..native_locked_out(&[0x82, 0x01, 0x80])
        };
        let stored: TransactionOutput =
            bincode::deserialize(&bincode::serialize(&holder).expect("serialize"))
                .expect("deserialize");
        assert!(stored.script_ref == holder.script_ref);
        utxos.push((txin(REF_INPUT_ID), stored));
        tx_cbor(
            &SCRIPT_INPUT_ID,
            INPUT_VALUE,
            None,
            None,
            Some(&REF_INPUT_ID),
        )
    } else {
        tx_cbor(&SCRIPT_INPUT_ID, INPUT_VALUE, Some(script), None, None)
    };
    let tx = decode_transaction(CONWAY_ERA_ID, &cbor).expect("the transaction decodes");
    let (mut ledger, _) = ledger_at(10, utxos);
    let applied = ledger
        .apply_block(
            &block_of(tx, Era::Conway, 10),
            BlockValidationMode::ValidateAll,
        )
        .is_ok();
    let spent = !ledger.utxo.utxo_set.contains(&txin(SCRIPT_INPUT_ID));
    assert_eq!(
        applied, spent,
        "an applied block spends the input, a refused one leaves it"
    );
    applied
}

fn spends(script: &[u8]) -> bool {
    spends_via(script, false)
}

/// `isValidMOf n xs` through the production apply path, one case per threshold class.
#[test]
fn apply_block_evaluates_a_threshold_as_a_signed_int() {
    // (label, threshold, children, the reference's verdict)
    let cases: &[(&str, i64, &[u16], bool)] = &[
        ("1 of [holds]", 1, &[HOLDS], true),
        ("1 of [fails]", 1, &[FAILS], false),
        ("0 of []", 0, &[], true),
        ("0 of [fails]", 0, &[FAILS], true),
        ("-1 of []", -1, &[], true),
        ("-1 of [fails]", -1, &[FAILS], true),
        ("i64::MIN of [fails]", i64::MIN, &[FAILS], true),
        ("2 of [holds]: above the child count", 2, &[HOLDS], false),
        ("1 of []: above the child count", 1, &[], false),
        // The issue's example: truncated to `1` it was satisfied by one signer.
        ("2^32+1 of [holds]", (1 << 32) + 1, &[HOLDS], false),
        ("2^32 of [holds]", 1 << 32, &[HOLDS], false),
        ("i64::MAX of [holds]", i64::MAX, &[HOLDS], false),
    ];
    for (label, threshold, locks, want) in cases {
        let script = n_of_k(*threshold, locks);
        assert_eq!(spends(&script), *want, "{label}");
        assert_eq!(
            spends_via(&script, true),
            *want,
            "{label}, as a reference script"
        );
    }
}

/// The decoded value is the wire value, and re-encoding it gives the wire bytes back.
#[test]
fn a_decoded_threshold_re_encodes_to_the_original_bytes() {
    for threshold in [
        i64::MIN,
        -3_013_431_063_116_489_852,
        -1,
        0,
        1,
        (1 << 32) + 1,
        i64::MAX,
    ] {
        let wire = n_of_k(threshold, &[HOLDS]);
        let decoded = decode_native_script_cbor_for_era(&wire, Era::Conway).expect("decodes");
        let NativeScript::ScriptNOfK(n, _) = &decoded else {
            panic!("expected ScriptNOfK, got {decoded:?}");
        };
        assert_eq!(*n, threshold);
        assert_eq!(
            encode_native_script(&decoded),
            wire,
            "threshold {threshold}"
        );
    }
}
