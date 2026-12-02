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
