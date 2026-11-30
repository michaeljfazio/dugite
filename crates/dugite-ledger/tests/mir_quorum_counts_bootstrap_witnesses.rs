//! The MIR genesis-delegate quorum counts the union of vkey AND bootstrap witness key hashes.
//!
//! cardano-ledger-shelley 1.20.0.1 `Shelley/Rules/Utxow.hs`: `witsKeyHashes =
//! keyHashWitnessesTxWits (tx ^. witsTxL)` (L306), which is
//! `Set.map witVKeyHash addrTxWitsL `Set.union` Set.map bootstrapWitKeyHash bootAddrTxWitsL`
//! (cardano-ledger-core 1.23.0.0 `Core.hs` L552-554), and `validateMIRInsufficientGenesisSigs`
//! (L469-482) takes `genSig = Set.intersection genDelegates witsKeyHashes` and fails unless
//! `Set.size genSig >= quorum`. The same set feeds the `MissingVKeyWitnesses` check. Babbage reruns
//! it in `babbageUtxowMirTransition` with the same function. dugite counted vkey witnesses only
//! (issue #1272, part 2).
//!
//! Driven through `apply_block(ValidateAll)` with a one-transaction block. The delegate hash is the
//! `bootstrapWitKeyHash` of a real, correctly signed bootstrap witness that also covers the
//! transaction's Byron input.

use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_primitives::address::{Address, ByronAddress};
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::credentials::Credential;
use dugite_primitives::era::Era;
use dugite_primitives::hash::{blake2b_224, Hash28, Hash32};
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::{
    BootstrapWitness, Certificate, MIRSource, MIRTarget, OutputDatum, Transaction,
    TransactionInput, TransactionOutput, VKeyWitness,
};
use dugite_primitives::value::{Lovelace, Value};
use sha3::Digest as _;

const FEE: u64 = 200_000;
const INPUT_AMOUNT: u64 = 10_000_000;
const CHAIN_CODE: [u8; 32] = [0x07; 32];
const ATTRIBUTES: [u8; 1] = [0xa0];

fn seed_input() -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([0xAA; 32]),
        index: 0,
    }
}

/// `bootstrapWitKeyHash` = `blake2b_224(sha3_256(prefix || vkey || chain_code || attributes))`
/// (cardano-ledger-core `Keys/Bootstrap.hs` L158-192, prefix `"\131\00\130\00\88\64"`).
fn bootstrap_key_hash(vkey: &[u8]) -> Hash28 {
    let mut buf = vec![0x83, 0x00, 0x82, 0x00, 0x58, 0x40];
    buf.extend_from_slice(vkey);
    buf.extend_from_slice(&CHAIN_CODE);
    buf.extend_from_slice(&ATTRIBUTES);
    blake2b_224(&sha3::Sha3_256::digest(&buf))
}

/// A Byron address whose root is `root`: `[tag24(bytes([root, {}, 0])), crc]`.
fn byron_address(root: &Hash28) -> Address {
    let mut inner = vec![0x83, 0x58, 0x1c];
    inner.extend_from_slice(root.as_bytes());
    inner.extend([0xa0, 0x00]);
    let mut payload = vec![0x82, 0xd8, 0x18, 0x58, inner.len() as u8];
    payload.extend(inner);
    payload.push(0x00); // crc (not inspected)
    Address::Byron(ByronAddress { payload })
}

fn out(address: Address, lovelace: u64) -> TransactionOutput {
    TransactionOutput {
        address,
        value: Value::lovelace(lovelace),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: false,
        raw_cbor: None,
    }
}

/// A MIR tx, witnessed ONLY by a bootstrap witness (no vkey witness at all).
fn mir_tx(sk: &dugite_crypto::keys::PaymentSigningKey) -> Transaction {
    let vkey = sk.verification_key().to_bytes().to_vec();
    let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([0x5C; 32]));
    tx.era = Era::Shelley;
    tx.body.inputs = vec![seed_input()];
    tx.body.outputs = vec![out(
        Address::Byron(ByronAddress {
            payload: vec![0x82, 0x00, 0x01],
        }),
        INPUT_AMOUNT - FEE,
    )];
    tx.body.fee = Lovelace(FEE);
    tx.body.certificates = vec![Certificate::MoveInstantaneousRewards {
        source: MIRSource::Reserves,
        target: MIRTarget::StakeCredentials(vec![(
            Credential::VerificationKey(Hash28::from_bytes([0x33; 28])),
            1_000,
        )]),
    }];
    tx.witness_set.bootstrap_witnesses = vec![BootstrapWitness {
        signature: sk.sign(tx.hash.as_bytes()),
        vkey,
        chain_code: CHAIN_CODE.to_vec(),
        attributes: ATTRIBUTES.to_vec(),
    }];
    tx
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
            header_protocol: dugite_primitives::block::HeaderProtocol::TPraos,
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
            protocol_version: ProtocolVersion { major: 2, minor: 0 },
            kes_signature: vec![],
        },
        transactions: vec![tx],
        era: Era::Shelley,
        raw_cbor: None,
        byron: None,
    }
}

/// A Shelley ledger holding the Byron input rooted at the witness, with one genesis delegate whose
/// delegate key hash is `delegate` and a quorum of one.
fn ledger(root: &Hash28, delegate: Hash28) -> LedgerState {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 2;
    let mut ledger = LedgerState::new(params.clone());
    ledger.epochs.protocol_params = params;
    ledger.epoch_length = 432_000;
    ledger.epochs.reserves = Lovelace(1_000_000_000_000);
    ledger
        .utxo
        .utxo_set
        .insert(seed_input(), out(byron_address(root), INPUT_AMOUNT));
    ledger.update_quorum = 1;
    ledger
        .genesis_delegates
        .insert(Hash28::from_bytes([0x11; 28]), (delegate, Hash32::ZERO));
    ledger
}

/// The delegate key hash equals the bootstrap witness's key hash, which counts: accepted.
#[test]
fn a_bootstrap_witness_counts_toward_the_mir_quorum() {
    let sk = dugite_crypto::keys::PaymentSigningKey::from_bytes(&[0x42; 32]).unwrap();
    let root = bootstrap_key_hash(&sk.verification_key().to_bytes());
    let tx = mir_tx(&sk);
    let mut ledger = ledger(&root, root);
    ledger
        .apply_block(&block_of(tx), BlockValidationMode::ValidateAll)
        .unwrap_or_else(|e| panic!("MIR tx with the quorum met by a bootstrap witness: {e}"));
}

/// Control: the same tx and witness with a delegate hash nobody witnessed is refused for the
/// quorum, so the acceptance above is the quorum being met and not the check being skipped.
#[test]
fn without_a_matching_delegate_the_mir_quorum_is_not_met() {
    let sk = dugite_crypto::keys::PaymentSigningKey::from_bytes(&[0x42; 32]).unwrap();
    let root = bootstrap_key_hash(&sk.verification_key().to_bytes());
    let tx = mir_tx(&sk);
    let mut ledger = ledger(&root, Hash28::from_bytes([0x99; 28]));
    let err = ledger
        .apply_block(&block_of(tx), BlockValidationMode::ValidateAll)
        .expect_err("quorum of one, no delegate witnessed")
        .to_string();
    assert!(
        err.contains("MIRInsufficientGenesisSigs") || err.to_lowercase().contains("genesis"),
        "{err}"
    );
}

/// A vkey witness of the delegate still counts (the union keeps the old accepts).
#[test]
fn a_vkey_witness_still_counts_toward_the_mir_quorum() {
    let sk = dugite_crypto::keys::PaymentSigningKey::from_bytes(&[0x42; 32]).unwrap();
    let root = bootstrap_key_hash(&sk.verification_key().to_bytes());
    let delegate_sk = dugite_crypto::keys::PaymentSigningKey::from_bytes(&[0x43; 32]).unwrap();
    let delegate = delegate_sk.verification_key().hash();
    let mut tx = mir_tx(&sk);
    tx.witness_set.vkey_witnesses = vec![VKeyWitness {
        vkey: delegate_sk.verification_key().to_bytes().to_vec(),
        signature: delegate_sk.sign(tx.hash.as_bytes()),
    }];
    let mut ledger = ledger(&root, delegate);
    ledger
        .apply_block(&block_of(tx), BlockValidationMode::ValidateAll)
        .unwrap_or_else(|e| panic!("MIR tx with the quorum met by a vkey witness: {e}"));
}
