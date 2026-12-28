//! A Byron output at an address with a non-minimal outer array head (`98 02`)
//! and what becomes of it across the hard fork.
//!
//! cardano-ledger rev 95b369053fd3:
//!
//! * Byron decodes the address with any head width (`decodeCrcProtected`,
//!   `Chain/Common/CBOR.hs` L125-140) and keeps no raw bytes. Byron's UTxO holds
//!   `toCompactAddress addr = serialize' byronProtVer addr`
//!   (`Chain/Common/Compact.hs` L56-58), keyed by
//!   `txId = serializeCborHash tx` of the DECODED transaction
//!   (`Chain/UTxO/UTxO.hs` L176-188), i.e. the hash of the re-encoding.
//! * The Shelley translation wraps that compact address verbatim
//!   (`Shelley/API/ByronTranslation.hs` L60-64, `fromBoostrapCompactAddress`),
//!   so from the fork on the entry is an ordinary canonical `82 ..` bootstrap
//!   address, spendable like any other: by `TxIn`, with the witness for its
//!   root.
//!
//! Stage 1 drives `apply_block` for a Byron block holding the decoded
//! transaction; stage 2 drives `apply_block(ValidateAll)` for a Shelley block
//! spending the entry stage 1 created.

use dugite_ledger::byron_fixture;
use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_primitives::address::{Address, ByronAddress, EnterpriseAddress};
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_256, Hash28, Hash32};
use dugite_primitives::network::NetworkId;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::{
    OutputDatum, Transaction, TransactionBody, TransactionInput, TransactionOutput,
    TransactionWitnessSet,
};
use dugite_primitives::value::{Lovelace, Value};
use dugite_serialization::decode_transaction;

const INPUT_VALUE: u64 = 10_000_000;
const FEE: u64 = 400_000;

fn cbor_bytes(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    match b.len() {
        n if n < 24 => out.push(0x40 | n as u8),
        n if n < 256 => out.extend_from_slice(&[0x58, n as u8]),
        _ => unreachable!("test payloads are short"),
    }
    out.extend_from_slice(b);
    out
}

/// The fixture address (witnessed by `byron_fixture::witness`) with its outer
/// `82` written as `98 02`.
fn wide_fixture_address() -> Vec<u8> {
    let mut a = byron_fixture::address_with_root(byron_fixture::root()).payload;
    assert_eq!(a[0], 0x82);
    a.splice(0..1, [0x98, 0x02]);
    a
}

/// The Byron tx `[[input 0x11..#0], [[address, INPUT_VALUE]], {}]` in the
/// standalone `tag(30, bstr([tx, []]))` envelope, and the bare tx bytes.
fn byron_tx_paying(address: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut input_inner = vec![0x82];
    input_inner.extend(cbor_bytes(&[0x11; 32]));
    input_inner.push(0x00);
    let mut tx = vec![0x83, 0x9f, 0x82, 0x00, 0xd8, 0x18];
    tx.extend(cbor_bytes(&input_inner));
    tx.extend_from_slice(&[0xff, 0x9f, 0x82]);
    tx.extend_from_slice(address);
    tx.extend_from_slice(&[0x1a, 0x00, 0x98, 0x96, 0x80]); // 10_000_000
    tx.extend_from_slice(&[0xff, 0xa0]);
    let mut payload = vec![0x82];
    payload.extend_from_slice(&tx);
    payload.push(0x80);
    let mut out = vec![0xd8, 0x1e];
    out.extend(cbor_bytes(&payload));
    (out, tx)
}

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

fn spend_tx(era: Era, input: TransactionInput, witness_hash: Hash32) -> Transaction {
    let mut tx = Transaction::empty_with_hash(witness_hash);
    tx.era = era;
    tx.body = TransactionBody {
        inputs: vec![input],
        outputs: vec![output(
            Address::Enterprise(EnterpriseAddress {
                network: NetworkId::Mainnet,
                payment: Credential::VerificationKey(Hash28::from_bytes([0x22; 28])),
            }),
            INPUT_VALUE - FEE,
        )],
        fee: Lovelace(FEE),
        ttl: Some(SlotNo(1_000_000)),
        ..tx.body
    };
    tx.witness_set = TransactionWitnessSet {
        vkey_witnesses: vec![byron_fixture::witness(&witness_hash)],
        ..tx.witness_set
    };
    tx
}

fn block(era: Era, pv: u64, slot: u64, txs: Vec<Transaction>) -> Block {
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
            slot: SlotNo(slot),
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
        transactions: txs,
        era,
        raw_cbor: None,
        byron: None,
        dijkstra: None,
    }
}

#[test]
fn wide_head_output_is_stored_canonical_under_the_canonical_id_and_is_spendable_after_the_fork() {
    let wide = wide_fixture_address();
    let canonical = byron_fixture::address_with_root(byron_fixture::root()).payload;

    // Stage 1: decode the Byron transaction as the Byron era does, and apply it.
    let (standalone, bare_tx) = byron_tx_paying(&wide);
    let t1 = decode_transaction(0, &standalone).expect("Byron era accepts 98 02");
    let canonical_id = decode_transaction(0, &byron_tx_paying(&canonical).0)
        .unwrap()
        .hash;
    assert_eq!(t1.hash, canonical_id, "id = hash of the re-encoding");
    assert_ne!(
        t1.hash,
        blake2b_256(&bare_tx),
        "not the hash of the block bytes"
    );

    let mut byron_ledger = LedgerState::new(ProtocolParameters::mainnet_defaults());
    byron_ledger.era = Era::Byron;
    byron_ledger.utxo.utxo_set.insert(
        TransactionInput {
            transaction_id: Hash32::from_bytes([0x11; 32]),
            index: 0,
        },
        output(
            Address::Byron(ByronAddress {
                payload: canonical.clone(),
            }),
            INPUT_VALUE,
        ),
    );
    byron_ledger
        .apply_block(
            &block(Era::Byron, 1, 100, vec![t1]),
            BlockValidationMode::ApplyOnly,
        )
        .expect("a Byron block holding a 98 02 output applies");

    let created = TransactionInput {
        transaction_id: canonical_id,
        index: 0,
    };
    let stored = byron_ledger
        .utxo
        .utxo_set
        .lookup(&created)
        .expect("the output exists under the canonical transaction id");
    let Address::Byron(b) = &stored.address else {
        panic!("expected Byron")
    };
    assert_eq!(b.payload, canonical, "stored in the canonical form");
    assert!(
        Address::from_bytes(&b.payload).is_ok(),
        "a Shelley-onwards decode of the stored bytes succeeds"
    );

    // Stage 2: after the fork, a Shelley-era transaction spends it by TxIn,
    // with the witness for the address root.
    let mut shelley = {
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 2;
        LedgerState::new(params)
    };
    shelley.utxo.utxo_set.insert(created.clone(), stored);
    let hash = Hash32::from_bytes([0xB2; 32]);
    let tx = spend_tx(Era::Shelley, created, hash);
    shelley
        .apply_block(
            &block(Era::Shelley, 2, 1_000, vec![tx]),
            BlockValidationMode::ValidateAll,
        )
        .expect("the entry is an ordinary bootstrap UTxO and spends with its witness");
}

/// A Byron tx whose lovelace is written `1b 00 00 00 00 ..` (a `Word64` any width
/// of which `decodeWord64` takes) has the id of its CANONICAL re-encoding
/// (`UTxO/UTxO.hs` L176-188), so a spend naming that id finds the output.
#[test]
fn wide_lovelace_output_is_created_under_the_canonical_id() {
    let canonical = byron_fixture::address_with_root(byron_fixture::root()).payload;
    let (canonical_standalone, bare) = byron_tx_paying(&canonical);
    let canonical_id = decode_transaction(0, &canonical_standalone).unwrap().hash;
    assert_eq!(
        canonical_id,
        blake2b_256(&bare),
        "canonical: unchanged rule"
    );

    let narrow = [0x1a, 0x00, 0x98, 0x96, 0x80];
    let at = bare
        .windows(narrow.len())
        .rposition(|w| w == narrow)
        .expect("the lovelace");
    let mut wide_tx = bare[..at].to_vec();
    wide_tx.extend_from_slice(&[0x1b, 0, 0, 0, 0, 0x00, 0x98, 0x96, 0x80]);
    wide_tx.extend_from_slice(&bare[at + narrow.len()..]);
    let mut payload = vec![0x82];
    payload.extend_from_slice(&wide_tx);
    payload.push(0x80);
    let mut standalone = vec![0xd8, 0x1e];
    standalone.extend(cbor_bytes(&payload));

    let t = decode_transaction(0, &standalone).expect("decodes");
    assert_eq!(t.hash, canonical_id, "id = hash of the re-encoding");
    assert_ne!(t.hash, blake2b_256(&wide_tx), "not the hash of the bytes");

    let mut ledger = LedgerState::new(ProtocolParameters::mainnet_defaults());
    ledger.era = Era::Byron;
    ledger.utxo.utxo_set.insert(
        TransactionInput {
            transaction_id: Hash32::from_bytes([0x11; 32]),
            index: 0,
        },
        output(
            Address::Byron(ByronAddress {
                payload: canonical.clone(),
            }),
            INPUT_VALUE,
        ),
    );
    ledger
        .apply_block(
            &block(Era::Byron, 1, 100, vec![t]),
            BlockValidationMode::ApplyOnly,
        )
        .expect("applies");
    assert!(
        ledger
            .utxo
            .utxo_set
            .lookup(&TransactionInput {
                transaction_id: canonical_id,
                index: 0
            })
            .is_some(),
        "the output exists under the canonical transaction id"
    );
}
