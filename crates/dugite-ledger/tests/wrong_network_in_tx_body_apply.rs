//! `WrongNetworkInTxBody` through `apply_block(ValidateAll)`.
//!
//! cardano-ledger rev 95b369053fd3:
//!
//! * `eras/alonzo/impl/src/Cardano/Ledger/Alonzo/Rules/Utxo.hs` L446-459:
//!   `validateWrongNetworkInTxBody netId txBody` passes when the body's
//!   `networkIdTxBodyL` is `SNothing`, and otherwise fails unless it equals
//!   the ledger's `netId` (`Globals.networkId`), with
//!   `WrongNetworkInTxBody Mismatch {mismatchSupplied = bid, mismatchExpected = netId}`.
//! * Alonzo `Utxo.hs` L572-573, Babbage `Utxo.hs` L417-418: the UTXO rule runs
//!   it (`runTestOnSignal`) after `WrongNetwork` and `WrongNetworkWithdrawal`
//!   and before `MaxTxSizeUTxO`. Conway runs `Babbage.babbageUtxoValidation`
//!   (`Conway/Rules/Utxo.hs` L253).
//! * UTXO is not gated on `isValid`, so an `is_valid = false` tx is refused too.
//!
//! The ledger's network is the one the node is configured for. A node learns
//! it at startup from `LedgerState::set_shelley_transition`, which every
//! startup path calls with the chain's network magic; these tests configure
//! the ledger the same way, for preprod (magic 1) and mainnet.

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

/// Preprod's network magic (`networkMagic` in its Shelley genesis).
const PREPROD_MAGIC: u64 = 1;
/// Mainnet's network magic.
const MAINNET_MAGIC: u64 = 764_824_073;

/// The eras whose tx body can carry a network id: `(era, protocol major)`.
const ERAS: [(Era, u64); 4] = [
    (Era::Alonzo, 5),
    (Era::Babbage, 7),
    (Era::Conway, 9),
    (Era::Conway, 10),
];

const INPUT_VALUE: u64 = 10_000_000;
const FEE: u64 = 400_000;
const RULE: &str = "WrongNetworkInTxBody";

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

fn enterprise(network: NetworkId, hash: Hash28) -> Address {
    Address::Enterprise(EnterpriseAddress {
        network,
        payment: Credential::VerificationKey(hash),
    })
}

/// A Byron address carrying the network magic attribute (key 2) for `magic`,
/// or no attribute for mainnet. cardano-ledger's `getNetwork` reads a
/// bootstrap address's network from that attribute (`Address.hs` L173-178),
/// so for Haskell's `WrongNetwork` this output is on the ledger's network.
fn byron(magic: Option<u64>) -> Address {
    let mut attributes = Vec::new();
    let mut e = minicbor::Encoder::new(&mut attributes);
    match magic {
        Some(m) => {
            let mut v = Vec::new();
            minicbor::Encoder::new(&mut v).u64(m).unwrap();
            e.map(1).unwrap();
            e.u8(2).unwrap();
            e.bytes(&v).unwrap();
        }
        None => {
            e.map(0).unwrap();
        }
    }
    let payload = ByronAddressPayload {
        addr_type: ByronAddrType::PubKey,
        root: [0x44; 28],
        attributes,
    }
    .to_wire_bytes();
    let a = Address::from_bytes(&payload).expect("synthetic Byron address decodes");
    assert!(matches!(a, Address::Byron(_)));
    a
}

fn input() -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([0xA1; 32]),
        index: 0,
    }
}

fn sk() -> PaymentSigningKey {
    PaymentSigningKey::from_bytes(&[0x5C; 32]).unwrap()
}

fn tx(era: Era, outputs: Vec<TransactionOutput>, network_id: Option<u8>) -> Transaction {
    let key = sk();
    let hash = Hash32::from_bytes([0xB2; 32]);
    let signed = VKeyWitness {
        vkey: key.verification_key().to_bytes().to_vec(),
        signature: key.sign(hash.as_bytes()),
    };
    Transaction {
        era,
        hash,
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
            network_id,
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
            vkey_witnesses: vec![signed],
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

/// A ledger at `pv`, configured as a node on the network of `magic` is at
/// startup, holding one UTxO, `input()`, owned by `sk()` on that network.
fn ledger(pv: u64, magic: u64, network: NetworkId) -> LedgerState {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = pv;
    let mut ledger = LedgerState::new(params);
    // The startup call every node path makes (main.rs, the snapshot-load
    // path, the Mithril path and the Haskell-snapshot import). Transition
    // epoch 0 keeps the block's slot inside the Shelley-based eras.
    ledger.set_shelley_transition(0, 21_600, magic);
    let owner = enterprise(network, sk().verification_key().hash());
    ledger
        .utxo
        .utxo_set
        .insert(input(), output(owner, INPUT_VALUE));
    ledger
}

fn apply(
    era: Era,
    pv: u64,
    magic: u64,
    network: NetworkId,
    address: Address,
    network_id: Option<u8>,
    is_valid: bool,
) -> Result<(), String> {
    let mut l = ledger(pv, magic, network);
    let mut t = tx(era, vec![output(address, INPUT_VALUE - FEE)], network_id);
    t.is_valid = is_valid;
    l.apply_block(&block(t, era, pv), BlockValidationMode::ValidateAll)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn preprod(era: Era, pv: u64, address: Address, network_id: Option<u8>) -> Result<(), String> {
    apply(
        era,
        pv,
        PREPROD_MAGIC,
        NetworkId::Testnet,
        address,
        network_id,
        true,
    )
}

/// The issue's case: a preprod tx declaring mainnet (1) whose only output is a
/// Byron address on preprod's network. `WrongNetwork` has nothing to say about
/// the output, so the body's network id is the only thing wrong with it, and
/// Haskell refuses it with `WrongNetworkInTxBody`.
#[test]
fn preprod_tx_declaring_mainnet_with_byron_outputs_is_refused() {
    for (era, pv) in ERAS {
        let err = preprod(era, pv, byron(Some(PREPROD_MAGIC)), Some(1)).expect_err(&format!(
            "{era:?}/pv{pv}: network_id=1 on preprod must be refused"
        ));
        assert!(
            err.contains(RULE),
            "{era:?}/pv{pv}: expected {RULE}, got: {err}"
        );
    }
}

/// Same, with a Shelley output on preprod's network: `WrongNetwork` passes
/// and the only failure Haskell reports is the body's network id.
#[test]
fn preprod_tx_declaring_mainnet_with_testnet_outputs_is_refused_with_the_rule_only() {
    for (era, pv) in ERAS {
        let out = enterprise(NetworkId::Testnet, Hash28::from_bytes([0x33; 28]));
        let err = preprod(era, pv, out, Some(1)).expect_err(&format!(
            "{era:?}/pv{pv}: network_id=1 on preprod must be refused"
        ));
        assert!(
            err.contains(RULE),
            "{era:?}/pv{pv}: expected {RULE}, got: {err}"
        );
        // The non-Haskell output-vs-body comparison must not add a failure.
        assert!(
            !err.contains("Output address network mismatch"),
            "{era:?}/pv{pv}: no non-Haskell NetworkMismatch expected, got: {err}"
        );
    }
}

/// A mainnet ledger refuses a body declaring testnet (0).
#[test]
fn mainnet_tx_declaring_testnet_is_refused() {
    for (era, pv) in ERAS {
        let err = apply(
            era,
            pv,
            MAINNET_MAGIC,
            NetworkId::Mainnet,
            byron(None),
            Some(0),
            true,
        )
        .expect_err(&format!(
            "{era:?}/pv{pv}: network_id=0 on mainnet must be refused"
        ));
        assert!(
            err.contains(RULE),
            "{era:?}/pv{pv}: expected {RULE}, got: {err}"
        );
    }
}

/// A body declaring the ledger's own network is accepted.
#[test]
fn matching_network_id_is_accepted() {
    for (era, pv) in ERAS {
        let r = preprod(era, pv, byron(Some(PREPROD_MAGIC)), Some(0));
        assert!(
            r.is_ok(),
            "{era:?}/pv{pv}: network_id=0 on preprod must apply, got {r:?}"
        );
        let r = apply(
            era,
            pv,
            MAINNET_MAGIC,
            NetworkId::Mainnet,
            byron(None),
            Some(1),
            true,
        );
        assert!(
            r.is_ok(),
            "{era:?}/pv{pv}: network_id=1 on mainnet must apply, got {r:?}"
        );
    }
}

/// A body with no network id (`SNothing`) is accepted.
#[test]
fn absent_network_id_is_accepted() {
    for (era, pv) in ERAS {
        let r = preprod(era, pv, byron(Some(PREPROD_MAGIC)), None);
        assert!(
            r.is_ok(),
            "{era:?}/pv{pv}: no network_id must apply, got {r:?}"
        );
    }
}

// ── `is_valid = false` ──────────────────────────────────────────────────────
//
// Block apply runs Phase-1 for an `is_valid = false` tx. These fixtures carry
// no redeemers, so such a block is ALSO refused for the tag mismatch; the
// assertions are on the presence or absence of this rule's own error.

fn preprod_invalid(era: Era, pv: u64, network_id: Option<u8>) -> Result<(), String> {
    apply(
        era,
        pv,
        PREPROD_MAGIC,
        NetworkId::Testnet,
        byron(Some(PREPROD_MAGIC)),
        network_id,
        false,
    )
}

#[test]
fn invalid_tagged_tx_with_wrong_network_id_is_still_refused_with_the_rule() {
    for (era, pv) in ERAS {
        let err = preprod_invalid(era, pv, Some(1))
            .expect_err(&format!("{era:?}/pv{pv}: is_valid=false must be refused"));
        assert!(
            err.contains(RULE),
            "{era:?}/pv{pv}: is_valid=false must carry {RULE}, got: {err}"
        );
    }
}

#[test]
fn invalid_tagged_tx_with_matching_or_absent_network_id_does_not_carry_the_rule() {
    for (era, pv) in ERAS {
        for network_id in [Some(0), None] {
            let r = preprod_invalid(era, pv, network_id);
            assert!(
                !r.as_ref().err().is_some_and(|e| e.contains(RULE)),
                "{era:?}/pv{pv}/{network_id:?}: must not raise {RULE}, got {r:?}"
            );
        }
    }
}
