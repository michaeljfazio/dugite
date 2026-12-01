//! `OutputBootAddrAttrsTooBig` through `apply_block(ValidateAll)`.
//!
//! cardano-ledger rev 95b369053fd3:
//!
//! * `eras/shelley/impl/src/Cardano/Ledger/Shelley/Rules/Utxo.hs` L546-562:
//!   an output at a bootstrap address fails when
//!   `bootstrapAddressAttrsSize addr > 64`.
//! * `libs/cardano-ledger-core/src/Cardano/Ledger/Address.hs` L332-339:
//!   `bootstrapAddressAttrsSize = maybe 0 payloadLen derivationPath +
//!   unknownAttributesLength attrs`, with `payloadLen = BS.length .
//!   getHDAddressPayload`.
//! * `eras/byron/ledger/impl/src/Cardano/Chain/Common/Attributes.hs` L140-142:
//!   `unknownAttributesLength = sum . map LBS.length . attrRemain`.
//!
//! So the measure is the CONTENT length of the HD payload plus the content
//! lengths of unknown attributes; CBOR framing and the network magic count for
//! nothing. dugite used to measure the serialized attribute map, which refused
//! an HD payload of about 60 bytes that Haskell accepts.

use dugite_crypto::keys::PaymentSigningKey;
use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_primitives::address::byron::{ByronAddrType, ByronAddressPayload};
use dugite_primitives::address::{Address, EnterpriseAddress};
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::{
    OutputDatum, Transaction, TransactionBody, TransactionInput, TransactionOutput,
    TransactionWitnessSet, VKeyWitness,
};
use dugite_primitives::value::{Lovelace, Value};
use std::collections::BTreeMap;

/// `(era, protocol major)` for every era a malformed address could appear in.
const ERAS: [(Era, u64); 6] = [
    (Era::Shelley, 2),
    (Era::Allegra, 3),
    (Era::Mary, 4),
    (Era::Alonzo, 5),
    (Era::Babbage, 7),
    (Era::Conway, 9),
];

const INPUT_VALUE: u64 = 10_000_000;
const FEE: u64 = 400_000;

fn output(address: Address, lovelace: u64) -> TransactionOutput {
    TransactionOutput {
        address,
        value: Value::lovelace(lovelace),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

fn enterprise(hash: Hash28) -> Address {
    Address::Enterprise(EnterpriseAddress {
        network: NetworkId::Mainnet,
        payment: Credential::VerificationKey(hash),
    })
}

fn input() -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([0xA1; 32]),
        index: 0,
    }
}

fn tx(era: Era, outputs: Vec<TransactionOutput>, vkey_witnesses: Vec<VKeyWitness>) -> Transaction {
    Transaction {
        era,
        hash: Hash32::from_bytes([0xB2; 32]),
        body: TransactionBody {
            inputs: vec![input()],
            outputs,
            fee: Lovelace(FEE),
            ttl: Some(SlotNo(1_000_000)),
            certificates: vec![],
            withdrawals: BTreeMap::new(),
            auxiliary_data_hash: None,
            validity_interval_start: None,
            mint: BTreeMap::new(),
            script_data_hash: None,
            collateral: vec![],
            required_signers: vec![],
            network_id: None,
            collateral_return: None,
            total_collateral: None,
            reference_inputs: vec![],
            update: None,
            voting_procedures: BTreeMap::new(),
            proposal_procedures: vec![],
            treasury_value: None,
            donation: None,
            sub_transactions: vec![],
            account_balance_intervals: vec![],
            direct_deposits: BTreeMap::new(),
            guards: Vec::new(),
        },
        witness_set: TransactionWitnessSet {
            vkey_witnesses,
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
        },
        is_valid: true,
        auxiliary_data: None,
        raw_cbor: None,
        raw_body_cbor: None,
        raw_witness_cbor: None,
    }
}

fn block(tx: Transaction, era: Era, pv: u64) -> Block {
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
            slot: SlotNo(1_000),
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

/// A ledger at `pv` holding exactly one UTxO, `input()`, at `address`.
fn ledger_with(pv: u64, address: Address) -> LedgerState {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = pv;
    let mut ledger = LedgerState::new(params);
    ledger
        .utxo
        .utxo_set
        .insert(input(), output(address, INPUT_VALUE));
    ledger
}

/// `apply_block(ValidateAll)` of a one-tx block, the error rendered as text.
fn apply(mut ledger: LedgerState, tx: Transaction, era: Era, pv: u64) -> Result<(), String> {
    ledger
        .apply_block(&block(tx, era, pv), BlockValidationMode::ValidateAll)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn sk() -> PaymentSigningKey {
    PaymentSigningKey::from_bytes(&[0x5C; 32]).unwrap()
}

/// A valid Byron address whose attribute map is `entries`.
fn byron_with_attrs(entries: &[(u8, Vec<u8>)]) -> Address {
    let mut attributes = Vec::new();
    let mut e = minicbor::Encoder::new(&mut attributes);
    e.map(entries.len() as u64).unwrap();
    for (k, v) in entries {
        e.u8(*k).unwrap();
        e.bytes(v).unwrap();
    }
    let payload = ByronAddressPayload {
        addr_type: ByronAddrType::PubKey,
        root: [0x44; 28],
        attributes,
    }
    .to_wire_bytes();
    // The address must be one the strict decoder admits.
    let a = Address::from_bytes(&payload).expect("synthetic Byron address decodes");
    assert!(matches!(a, Address::Byron(_)));
    a
}

/// Attribute 1: `HDAddressPayload`, a CBOR byte string of `n` bytes.
fn hd(n: usize) -> (u8, Vec<u8>) {
    let mut v = Vec::new();
    minicbor::Encoder::new(&mut v)
        .bytes(&vec![0xAAu8; n])
        .unwrap();
    (1, v)
}

/// Pay `address` from an owner-controlled UTxO, in `era` at `pv`.
fn pay(era: Era, pv: u64, address: Address) -> Result<(), String> {
    let key = sk();
    let hash = Hash32::from_bytes([0xB2; 32]);
    let signed = VKeyWitness {
        vkey: key.verification_key().to_bytes().to_vec(),
        signature: key.sign(hash.as_bytes()),
    };
    let ledger = ledger_with(pv, enterprise(key.verification_key().hash()));
    let outputs = vec![output(address, INPUT_VALUE - FEE)];
    apply(ledger, tx(era, outputs, vec![signed]), era, pv)
}

fn assert_accepted(label: &str, address: impl Fn() -> Address) {
    for (era, pv) in ERAS {
        let r = pay(era, pv, address());
        assert!(r.is_ok(), "{era:?}/{label}: must apply, got {r:?}");
    }
}

fn assert_refused(label: &str, address: impl Fn() -> Address) {
    for (era, pv) in ERAS {
        let err = pay(era, pv, address()).expect_err(&format!("{era:?}/{label}: must be refused"));
        assert!(
            err.contains("OutputBootAddrAttrsTooBig"),
            "{era:?}/{label}: expected OutputBootAddrAttrsTooBig, got: {err}"
        );
    }
}

/// An HD payload of 60 bytes: the serialized map is 66 bytes, so the old
/// measure refused what Haskell (60 <= 64) accepts.
#[test]
fn hd_payload_of_60_bytes_is_accepted() {
    assert_accepted("hd60", || byron_with_attrs(&[hd(60)]));
}

#[test]
fn hd_payload_boundary_64_accepted_65_refused() {
    assert_accepted("hd64", || byron_with_attrs(&[hd(64)]));
    assert_refused("hd65", || byron_with_attrs(&[hd(65)]));
}

/// Unknown attributes count their content bytes: 64 passes (the serialized map
/// is 68 bytes), 65 does not.
#[test]
fn unknown_attribute_boundary_64_accepted_65_refused() {
    assert_accepted("unk64", || byron_with_attrs(&[(3, vec![0xBB; 64])]));
    assert_refused("unk65", || byron_with_attrs(&[(3, vec![0xBB; 65])]));
}

/// HD and unknown bytes add; the network magic (key 2) adds nothing.
#[test]
fn hd_and_unknown_sum_and_magic_is_free() {
    assert_accepted("40+24+magic", || {
        byron_with_attrs(&[hd(40), (2, vec![0x02]), (3, vec![0xBB; 24])])
    });
    assert_refused("40+25+magic", || {
        byron_with_attrs(&[hd(40), (2, vec![0x02]), (3, vec![0xBB; 25])])
    });
}

// ── The COLLATERAL RETURN is an output for this rule from Babbage ───────────
//
// `Babbage/Rules/Utxo.hs` L399-407:
//   `runTestOnSignal $ Shelley.validateOutputBootAddrAttrsTooBig allOutputs`
// where `allOutputs` is `allSizedOutputsBabbageTxBodyF` (`Babbage/TxBody.hs`
// L238-247): the outputs, then the collateral return. Conway inherits it via
// `Babbage.babbageUtxoValidation`. UTXO is Phase-1, so `isValid` is not read.

const COLLATERAL_VALUE: u64 = 10_000_000;
const COLLATERAL_RETURN_VALUE: u64 = 9_000_000;

fn collateral_input() -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([0xA2; 32]),
        index: 0,
    }
}

/// A one-tx case in which ONLY the collateral return pays `address`: a ledger
/// at `pv` holding the spent input and a collateral input, both owned by `sk()`,
/// and the signed tx (tagged `is_valid`).
fn collateral_return_case(
    era: Era,
    pv: u64,
    address: Address,
    is_valid: bool,
) -> (LedgerState, Transaction) {
    let key = sk();
    let owner = enterprise(key.verification_key().hash());
    let mut ledger = ledger_with(pv, owner.clone());
    ledger
        .utxo
        .utxo_set
        .insert(collateral_input(), output(owner.clone(), COLLATERAL_VALUE));
    let hash = Hash32::from_bytes([0xB2; 32]);
    let signed = VKeyWitness {
        vkey: key.verification_key().to_bytes().to_vec(),
        signature: key.sign(hash.as_bytes()),
    };
    let mut t = tx(era, vec![output(owner, INPUT_VALUE - FEE)], vec![signed]);
    t.body.collateral = vec![collateral_input()];
    t.body.collateral_return = Some(output(address, COLLATERAL_RETURN_VALUE));
    t.is_valid = is_valid;
    (ledger, t)
}

fn pay_collateral_return(era: Era, pv: u64, address: Address) -> Result<(), String> {
    let (ledger, t) = collateral_return_case(era, pv, address, true);
    apply(ledger, t, era, pv)
}

/// Babbage (PV 7) and Conway (PV 9, 10): the eras with a collateral return.
const RETURN_ERAS: [(Era, u64); 3] = [(Era::Babbage, 7), (Era::Conway, 9), (Era::Conway, 10)];

fn assert_return_accepted(label: &str, address: impl Fn() -> Address) {
    for (era, pv) in RETURN_ERAS {
        let r = pay_collateral_return(era, pv, address());
        assert!(
            r.is_ok(),
            "{era:?}/pv{pv}/{label}: collateral return must apply, got {r:?}"
        );
    }
}

fn assert_return_refused(label: &str, address: impl Fn() -> Address) {
    for (era, pv) in RETURN_ERAS {
        let err = pay_collateral_return(era, pv, address())
            .expect_err(&format!("{era:?}/pv{pv}/{label}: must be refused"));
        assert!(
            err.contains("OutputBootAddrAttrsTooBig"),
            "{era:?}/pv{pv}/{label}: expected OutputBootAddrAttrsTooBig, got: {err}"
        );
    }
}

#[test]
fn collateral_return_hd_payload_boundary_64_accepted_65_refused() {
    assert_return_accepted("hd64", || byron_with_attrs(&[hd(64)]));
    assert_return_refused("hd65", || byron_with_attrs(&[hd(65)]));
}

/// 40 HD + 24 unknown = 64 with the network magic present: the magic counts
/// for nothing, so 64 passes and one more byte refuses.
#[test]
fn collateral_return_boundary_with_network_magic_present() {
    assert_return_accepted("40+24+magic", || {
        byron_with_attrs(&[hd(40), (2, vec![0x02]), (3, vec![0xBB; 24])])
    });
    assert_return_refused("40+25+magic", || {
        byron_with_attrs(&[hd(40), (2, vec![0x02]), (3, vec![0xBB; 25])])
    });
}

/// Below PV 7 there is no collateral return: the gate stays off. (An Alonzo
/// wire tx cannot carry key 16; this pins that the validator does not consult
/// it below Babbage.)
#[test]
fn collateral_return_is_not_checked_below_babbage() {
    let r = pay_collateral_return(Era::Alonzo, 5, byron_with_attrs(&[hd(65)]));
    assert!(
        !r.as_ref()
            .err()
            .is_some_and(|e| e.contains("OutputBootAddrAttrsTooBig")),
        "Alonzo must not consult a collateral return; got {r:?}"
    );
}

fn validator_errors(
    ledger: &LedgerState,
    t: &Transaction,
) -> Vec<dugite_ledger::validation::ValidationError> {
    dugite_ledger::validation::validate_transaction(
        t,
        &ledger.utxo.utxo_set,
        &ledger.epochs.protocol_params,
        1_000,
        1_000,
        None,
    )
    .err()
    .unwrap_or_default()
}

fn names_the_collateral_return(e: &dugite_ledger::validation::ValidationError) -> bool {
    matches!(e,
        dugite_ledger::validation::ValidationError::OutputBootAddrAttrsTooBig { oversized_outputs }
            if oversized_outputs
                == &vec![dugite_ledger::validation::COLLATERAL_RETURN_OUTPUT_INDEX])
}

/// The Phase-1 validator, the one call behind block apply and mempool
/// admission, reports the collateral return under the sentinel index for BOTH
/// `is_valid` tags (UTXO does not read the tag).
#[test]
fn collateral_return_oversized_attrs_refused_by_the_validator_for_both_tags() {
    for is_valid in [true, false] {
        let over = [
            ("hd65", byron_with_attrs(&[hd(65)])),
            (
                "40+25+magic",
                byron_with_attrs(&[hd(40), (2, vec![0x02]), (3, vec![0xBB; 25])]),
            ),
        ];
        for (label, address) in over {
            let (ledger, t) = collateral_return_case(Era::Conway, 10, address, is_valid);
            let errors = validator_errors(&ledger, &t);
            assert!(
                errors.iter().any(names_the_collateral_return),
                "is_valid={is_valid}/{label}: expected OutputBootAddrAttrsTooBig on the \
                 collateral return, got {errors:?}"
            );
        }
        let at_cap = byron_with_attrs(&[hd(40), (2, vec![0x02]), (3, vec![0xBB; 24])]);
        let (ledger, t) = collateral_return_case(Era::Conway, 10, at_cap, is_valid);
        let errors = validator_errors(&ledger, &t);
        assert!(
            !errors.iter().any(|e| matches!(
                e,
                dugite_ledger::validation::ValidationError::OutputBootAddrAttrsTooBig { .. }
            )),
            "is_valid={is_valid}: 64 with magic present must not fire; got {errors:?}"
        );
    }
}

/// When regular outputs AND the collateral return are over the cap, the one
/// aggregated failure lists the regular output indices in order and the
/// collateral return LAST: Haskell `filter`s `allOutputs`, which is the outputs
/// followed by the collateral return (`Babbage/TxBody.hs` L238-247,
/// `Shelley/Rules/Utxo.hs` L558-564).
#[test]
fn regular_outputs_then_collateral_return_are_listed_in_all_outputs_order() {
    let big = || byron_with_attrs(&[hd(65)]);
    let (ledger, mut t) = collateral_return_case(Era::Conway, 10, big(), true);
    let small = t.body.outputs[0].clone();
    t.body.outputs = vec![
        output(big(), INPUT_VALUE / 4),
        small,
        output(big(), INPUT_VALUE / 4),
    ];
    let errors = validator_errors(&ledger, &t);
    let listed: Vec<Vec<usize>> = errors
        .iter()
        .filter_map(|e| match e {
            dugite_ledger::validation::ValidationError::OutputBootAddrAttrsTooBig {
                oversized_outputs,
            } => Some(oversized_outputs.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        listed,
        vec![vec![
            0,
            2,
            dugite_ledger::validation::COLLATERAL_RETURN_OUTPUT_INDEX
        ]],
        "one failure; regular output indices first, the collateral return last; got {errors:?}"
    );
}

// ── `is_valid = false` through block apply ──────────────────────────────────
//
// Block apply runs Phase-1 for `is_valid = false` transactions only once the
// Phase-1 run for such txs (main's a7ebc9e905) is in the tree. This branch's
// base predates it, so these are `#[ignore]`d here and must be enabled when the
// stack is rebased onto main. They assert on the rule's own error: these
// fixtures have no redeemers, so an `is_valid = false` block is ALSO refused for
// the tag mismatch, which is why a bare `is_err()` would prove nothing.

fn apply_invalid_collateral_return(address: Address) -> Result<(), String> {
    let (ledger, t) = collateral_return_case(Era::Conway, 10, address, false);
    apply(ledger, t, Era::Conway, 10)
}

#[test]
#[ignore = "needs block apply to run Phase-1 for is_valid=false txs (main a7ebc9e905); enable on rebase"]
fn invalid_tx_collateral_return_oversized_attrs_is_refused_with_the_rule_error() {
    for (label, address) in [
        ("hd65", byron_with_attrs(&[hd(65)])),
        (
            "40+25+magic",
            byron_with_attrs(&[hd(40), (2, vec![0x02]), (3, vec![0xBB; 25])]),
        ),
    ] {
        let err = apply_invalid_collateral_return(address)
            .expect_err("an is_valid=false block with an oversized collateral return is refused");
        assert!(
            err.contains("OutputBootAddrAttrsTooBig"),
            "{label}: the refusal must carry the rule's own error, got: {err}"
        );
    }
}

#[test]
#[ignore = "needs block apply to run Phase-1 for is_valid=false txs (main a7ebc9e905); enable on rebase"]
fn invalid_tx_collateral_return_at_the_cap_does_not_carry_the_rule_error() {
    // The block is still refused (tag mismatch: no failing script), so the
    // assertion is on the ABSENCE of this rule's error, not on success.
    for (label, address) in [
        ("hd64", byron_with_attrs(&[hd(64)])),
        (
            "40+24+magic",
            byron_with_attrs(&[hd(40), (2, vec![0x02]), (3, vec![0xBB; 24])]),
        ),
    ] {
        let r = apply_invalid_collateral_return(address);
        assert!(
            !r.as_ref()
                .err()
                .is_some_and(|e| e.contains("OutputBootAddrAttrsTooBig")),
            "{label}: at the cap must not raise the rule's error, got {r:?}"
        );
    }
}
