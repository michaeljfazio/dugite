//! The Byron transaction size, fee and output-network rules through
//! `LedgerState::apply_block`, fed by the ADOPTED Byron protocol parameters.
//!
//! cardano-ledger rev 95b369053fd3 `Cardano/Chain/Block/Validation.hs`
//! L428-433: `UTxO.Environment { protocolParameters = UPI.adoptedProtocolParameters
//! updateState, .. }`; `UTxO/Validation.hs` L189-199 (`maxTxSize`, `ppTxFeePolicy`)
//! and L280-295 (`validateTxOutNM`).
//!
//! Byron's update system moves `maxTxSize` on chain (a real mainnet epoch-120
//! transaction is 4525 bytes against a genesis limit of 4096), so the limit and
//! the fee policy the block is checked against are the ledger's own state, not
//! constants.

use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_primitives::address::byron::{ByronAddrType, ByronAddressPayload};
use dugite_primitives::address::Address;
use dugite_primitives::block::{Block, BlockHeader, OperationalCert, ProtocolVersion, VrfOutput};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::{
    OutputDatum, Transaction, TransactionInput, TransactionOutput,
};
use dugite_primitives::value::Value;

const MAINNET: u64 = 764_824_073;
const INPUT_VALUE: u64 = 10_000_000;

fn address(attrs: Vec<u8>) -> Address {
    let wire = ByronAddressPayload {
        addr_type: ByronAddrType::PubKey,
        root: [0x44; 28],
        attributes: attrs,
    }
    .to_wire_bytes();
    Address::from_bytes(&wire).expect("a strict Byron address")
}

fn output(address: Address, lovelace: u64) -> TransactionOutput {
    TransactionOutput {
        address,
        value: Value::lovelace(lovelace),
        datum: OutputDatum::None,
        script_ref: None,
        is_legacy: true,
        raw_cbor: None,
    }
}

fn input() -> TransactionInput {
    TransactionInput {
        transaction_id: Hash32::from_bytes([0xA1; 32]),
        index: 0,
    }
}

/// A Byron transaction paying `fee`, whose `TxAux` is `size` bytes.
fn tx(fee: u64, size: usize, out_attrs: Vec<u8>) -> Transaction {
    let mut tx = Transaction::empty_with_hash(Hash32::from_bytes([0xB2; 32]));
    tx.era = Era::Byron;
    tx.body.inputs = vec![input()];
    tx.body.outputs = vec![output(address(out_attrs), INPUT_VALUE - fee)];
    tx.raw_cbor = Some(vec![0x82; size]);
    tx
}

fn block(tx: Transaction) -> Block {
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
            slot: SlotNo(100),
            epoch_nonce: Hash32::ZERO,
            body_size: 0,
            body_hash: Hash32::ZERO,
            operational_cert: OperationalCert {
                hot_vkey: vec![],
                sequence_number: 0,
                kes_period: 0,
                sigma: vec![],
            },
            protocol_version: ProtocolVersion { major: 1, minor: 0 },
            kes_signature: vec![],
        },
        transactions: vec![tx],
        era: Era::Byron,
        raw_cbor: None,
        byron: None,
        dijkstra: None,
    }
}

/// A ledger holding exactly the input, with the given adopted limits.
fn ledger(max_tx_size: u64, fee_policy: (u64, (u64, u64)), magic: u64) -> LedgerState {
    let mut l = LedgerState::new(ProtocolParameters::mainnet_defaults());
    l.network_magic = magic;
    let adopted = &mut l.byron.update.adopted_protocol_parameters;
    adopted.max_tx_size = max_tx_size;
    adopted.tx_fee_policy = fee_policy;
    l.utxo
        .utxo_set
        .insert(input(), output(address(vec![0xa0]), INPUT_VALUE));
    l
}

fn apply(l: &mut LedgerState, tx: Transaction, mode: BlockValidationMode) -> Result<(), String> {
    l.apply_block(&block(tx), mode)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

const FLAT: (u64, (u64, u64)) = (1_000_000, (0, 1));
const CANONICAL: (u64, (u64, u64)) = (155_381, (21_973, 500));

#[test]
fn max_tx_size_is_the_adopted_one() {
    use BlockValidationMode::ValidateAll;
    let t = || tx(400_000, 4_525, vec![0xa0]);
    // The genesis limit refuses the real epoch-120 sized transaction ...
    let err = apply(&mut ledger(4_096, CANONICAL, MAINNET), t(), ValidateAll).unwrap_err();
    assert!(err.contains("TxValidationTxTooLarge"), "{err}");
    // ... the adopted limit that chain raised it to accepts it, at the boundary.
    apply(&mut ledger(4_525, CANONICAL, MAINNET), t(), ValidateAll).expect("at the limit");
    assert!(apply(&mut ledger(4_524, CANONICAL, MAINNET), t(), ValidateAll).is_err());
}

#[test]
fn the_fee_policy_is_the_adopted_one() {
    use BlockValidationMode::ValidateAll;
    // Under the canonical policy 500_000 pays for 200 bytes ...
    apply(
        &mut ledger(4_096, CANONICAL, MAINNET),
        tx(500_000, 200, vec![0xa0]),
        ValidateAll,
    )
    .expect("canonical policy");
    // ... under an adopted flat 1 ADA it does not.
    let err = apply(
        &mut ledger(4_096, FLAT, MAINNET),
        tx(500_000, 200, vec![0xa0]),
        ValidateAll,
    )
    .unwrap_err();
    assert!(err.contains("Fee too small"), "{err}");
    apply(
        &mut ledger(4_096, FLAT, MAINNET),
        tx(1_000_000, 200, vec![0xa0]),
        ValidateAll,
    )
    .expect("exactly the adopted minimum");
}

#[test]
fn output_addresses_must_be_on_the_ledgers_network() {
    use BlockValidationMode::ValidateAll;
    // preprod magic: attribute 2 must be present and equal to 1.
    let attrs_magic_1 = vec![0xa1, 0x02, 0x41, 0x01];
    apply(
        &mut ledger(4_096, CANONICAL, 1),
        tx(400_000, 200, attrs_magic_1.clone()),
        ValidateAll,
    )
    .expect("preprod address on preprod");
    let err = apply(
        &mut ledger(4_096, CANONICAL, 1),
        tx(400_000, 200, vec![0xa0]),
        ValidateAll,
    )
    .unwrap_err();
    assert!(err.contains("TxValidationNetworkMagicMismatch"), "{err}");
    let err = apply(
        &mut ledger(4_096, CANONICAL, MAINNET),
        tx(400_000, 200, attrs_magic_1),
        ValidateAll,
    )
    .unwrap_err();
    assert!(err.contains("TxValidationNetworkMagicMismatch"), "{err}");
}

/// Replay (`NoTxValidation`, `reupdate`) never runs these rules: a block the
/// chain already holds applies whatever its size.
#[test]
fn replay_does_not_check_size_fee_or_network() {
    use BlockValidationMode::ApplyOnly;
    let mut l = ledger(10, FLAT, 1);
    apply(&mut l, tx(0, 5_000, vec![0xa0]), ApplyOnly).expect("replay applies it");
    assert!(l.utxo.utxo_set.lookup(&input()).is_none(), "input spent");
}
