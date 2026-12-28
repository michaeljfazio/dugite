//! Block apply under `ValidateAll` against malformed Byron addresses.
//!
//! cardano-ledger rev 95b369053fd3:
//!
//! * `libs/cardano-ledger-core/src/Cardano/Ledger/Address.hs` L655-663 and
//!   L700-703: only header `0x82` is Byron and it is decoded by
//!   `decodeBootstrapAddress`, so a malformed Byron address is not an `Addr` at
//!   all. Such an output is rejected when the block is DECODED (see
//!   `dugite-serialization/tests/byron_output_address_strict.rs`).
//! * `eras/shelley/impl/src/Cardano/Ledger/Shelley/UTxO.hs` L224-225 and
//!   `Rules/Utxow.hs` L423-434: every input at a bootstrap address needs the
//!   witness for its root (`bootstrapKeyHash`).
//!
//! dugite used to read an address it could not parse as "no root, so no
//! witness required": an output at `82 00 01` was spendable by anyone with an
//! empty witness set. These tests drive `apply_block(ValidateAll)`, the
//! production consumer, with the unparseable entry INJECTED into the UTxO set
//! (the decoder no longer lets one in through a block).

use dugite_crypto::keys::PaymentSigningKey;
use dugite_ledger::byron_fixture;
use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_primitives::address::{Address, ByronAddress, EnterpriseAddress};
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

fn byron(payload: Vec<u8>) -> Address {
    Address::Byron(ByronAddress { payload })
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
            starting_account_balance_intervals: Vec::new(),
            required_top_level_guards: Vec::new(),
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
            plutus_v4_scripts: Vec::new(),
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
            leios: None,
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
        dijkstra: None,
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

fn pays_enterprise(era: Era) -> Vec<TransactionOutput> {
    let _ = era;
    vec![output(
        enterprise(Hash28::from_bytes([0x22; 28])),
        INPUT_VALUE - FEE,
    )]
}

// ---------------------------------------------------------------------------
// The spend side: an unparseable Byron UTxO entry demands a witness.
// ---------------------------------------------------------------------------

/// The payloads the issue names, plus other shapes `Address::from_bytes` used
/// to wrap as Byron: none has an extractable root.
fn unparseable_payloads() -> Vec<(&'static str, Vec<u8>)> {
    let mut flipped_crc = byron_fixture::address_with_root([0x33; 28]).payload;
    *flipped_crc.last_mut().unwrap() ^= 0x01;
    vec![
        ("82 00 01", vec![0x82, 0x00, 0x01]),
        ("83 00 01 02", vec![0x83, 0x00, 0x01, 0x02]),
        ("32 zero bytes", vec![0u8; 32]),
        ("flipped CRC", flipped_crc),
        ("empty", vec![]),
    ]
}

#[test]
fn spend_of_unparseable_byron_utxo_with_no_witness_is_refused_in_every_era() {
    for (era, pv) in ERAS {
        for (label, payload) in unparseable_payloads() {
            let ledger = ledger_with(pv, byron(payload));
            let result = apply(ledger, tx(era, pays_enterprise(era), vec![]), era, pv);
            let err = result.expect_err(&format!(
                "{era:?}/{label}: an empty witness set must not spend an unparseable Byron UTxO"
            ));
            assert!(
                err.contains("Missing VKey witness for input credential"),
                "{era:?}/{label}: expected a missing-witness refusal, got: {err}"
            );
        }
    }
}

/// No witness the transaction can carry covers an UNREADABLE address: its root
/// is unknown, so even the fixture key's witness must not satisfy it.
#[test]
fn spend_of_unparseable_byron_utxo_is_refused_even_with_a_vkey_witness() {
    let (era, pv) = (Era::Conway, 9);
    let hash = Hash32::from_bytes([0xB2; 32]);
    let ledger = ledger_with(pv, byron(vec![0x82, 0x00, 0x01]));
    let result = apply(
        ledger,
        tx(
            era,
            pays_enterprise(era),
            vec![byron_fixture::witness(&hash)],
        ),
        era,
        pv,
    );
    let err = result.expect_err("an unreadable Byron input has no witness that can cover it");
    assert!(
        err.contains("Missing VKey witness for input credential"),
        "got: {err}"
    );
}

// ---------------------------------------------------------------------------
// Control: a valid Byron input still needs, and accepts, its witness.
// ---------------------------------------------------------------------------

#[test]
fn valid_byron_input_still_needs_its_witness() {
    for (era, pv) in ERAS {
        let ledger = ledger_with(pv, byron_fixture::address());
        let result = apply(ledger, tx(era, pays_enterprise(era), vec![]), era, pv);
        let err = result.expect_err(&format!("{era:?}: no witness for a valid Byron input"));
        let root_hex = hex::encode(byron_fixture::root());
        assert!(
            err.contains(&format!(
                "Missing VKey witness for input credential: {root_hex}"
            )),
            "{era:?}: the refusal must name the input's root {root_hex}; got: {err}"
        );
    }
}

#[test]
fn valid_byron_input_is_accepted_with_its_witness() {
    for (era, pv) in ERAS {
        let hash = Hash32::from_bytes([0xB2; 32]);
        let ledger = ledger_with(pv, byron_fixture::address());
        let result = apply(
            ledger,
            tx(
                era,
                pays_enterprise(era),
                vec![byron_fixture::witness(&hash)],
            ),
            era,
            pv,
        );
        assert!(
            result.is_ok(),
            "{era:?}: a valid Byron input with its witness must apply, got {result:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// The create side: an output at a malformed Byron address is refused even when
// it reaches apply by a path that skipped the decoder.
// ---------------------------------------------------------------------------

#[test]
fn output_at_malformed_byron_address_is_refused_in_every_era() {
    let sk = PaymentSigningKey::from_bytes(&[0x5C; 32]).unwrap();
    let owner = sk.verification_key().hash();
    let hash = Hash32::from_bytes([0xB2; 32]);
    let signed = VKeyWitness {
        vkey: sk.verification_key().to_bytes().to_vec(),
        signature: sk.sign(hash.as_bytes()),
    };
    for (era, pv) in ERAS {
        for (label, payload) in unparseable_payloads() {
            let ledger = ledger_with(pv, enterprise(owner));
            let outputs = vec![output(byron(payload), INPUT_VALUE - FEE)];
            let result = apply(ledger, tx(era, outputs, vec![signed.clone()]), era, pv);
            let err = result.expect_err(&format!(
                "{era:?}/{label}: an output at a malformed Byron address must be refused"
            ));
            assert!(
                err.contains("OutputBootAddrAttrsTooBig"),
                "{era:?}/{label}: expected the Byron-output refusal, got: {err}"
            );
        }
    }
}

/// Control for the test above: the same transaction paying a valid Byron
/// address applies.
#[test]
fn output_at_valid_byron_address_is_accepted() {
    let sk = PaymentSigningKey::from_bytes(&[0x5C; 32]).unwrap();
    let owner = sk.verification_key().hash();
    let hash = Hash32::from_bytes([0xB2; 32]);
    let signed = VKeyWitness {
        vkey: sk.verification_key().to_bytes().to_vec(),
        signature: sk.sign(hash.as_bytes()),
    };
    for (era, pv) in ERAS {
        let ledger = ledger_with(pv, enterprise(owner));
        let outputs = vec![output(byron_fixture::address(), INPUT_VALUE - FEE)];
        let result = apply(ledger, tx(era, outputs, vec![signed.clone()]), era, pv);
        assert!(
            result.is_ok(),
            "{era:?}: a valid Byron output must apply, got {result:?}"
        );
    }
}
