//! A chain that boots in Conway or later never counts pointer-addressed stake.
//!
//! The node boots through `Node::init_fresh_ledger`, which seeds the Shelley
//! genesis `initialFunds` and then calls `finalize_genesis_state` (which
//! rebuilds the stake distribution) BEFORE the first block. The pointer
//! exclusion therefore has to be in force from the start of that function, not
//! only from the first block (Haskell builds the genesis instant stake at the
//! Conway type, which has no pointer map).
use dugite_ledger::{BlockValidationMode, LedgerState};
use dugite_primitives::block::{Block, BlockHeader, HeaderProtocol, OperationalCert, VrfOutput};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};

use crate::genesis::ShelleyGenesis;

const EPOCH_LENGTH: u64 = 100;
const FUND: u64 = 5_000_000;

/// A Shelley genesis whose only `initialFunds` entry pays a POINTER address
/// (header 0x40, a 28-byte payment key hash, pointer slot 7 / tx 0 / cert 0).
fn genesis_with_pointer_fund() -> ShelleyGenesis {
    let addr = format!("40{}070000", "ab".repeat(28));
    let json = format!(
        r#"{{
            "networkMagic": 42, "networkId": "Testnet",
            "systemStart": "2024-01-01T00:00:00Z",
            "activeSlotsCoeff": 0.2, "securityParam": 10,
            "epochLength": {EPOCH_LENGTH}, "slotLength": 1,
            "maxLovelaceSupply": 45000000000000000,
            "maxKESEvolutions": 62, "slotsPerKESPeriod": 129600,
            "updateQuorum": 1,
            "initialFunds": {{ "{addr}": {FUND} }},
            "protocolParams": {{
                "minFeeA": 44, "minFeeB": 155381, "maxBlockBodySize": 65536,
                "maxTxSize": 16384, "maxBlockHeaderSize": 1100,
                "keyDeposit": 2000000, "poolDeposit": 500000000,
                "eMax": 18, "nOpt": 150, "a0": 0.3, "rho": 0.003, "tau": 0.2,
                "minPoolCost": 340000000, "minUTxOValue": 1000000,
                "protocolVersion": {{ "major": 10, "minor": 0 }}
            }}
        }}"#
    );
    serde_json::from_str(&json).expect("genesis parses")
}

/// The ledger the node boots from for a chain at protocol version `pv`.
fn boot(pv: u64) -> LedgerState {
    let genesis = genesis_with_pointer_fund();
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = pv;
    super::Node::init_fresh_ledger(
        &params,
        &params,
        Some(&genesis),
        None,
        &[],
        None,
        42,
        0,
        1000,
    )
}

fn block(era: Era, slot: u64, block_no: u64, prev: Hash32) -> Block {
    Block {
        header: BlockHeader {
            header_hash: Hash32::from_bytes([block_no as u8; 32]),
            prev_hash: prev,
            issuer_vkey: vec![],
            vrf_vkey: vec![],
            vrf_result: VrfOutput {
                output: vec![],
                proof: vec![],
            },
            nonce_vrf_output: vec![],
            nonce_vrf_proof: vec![],
            header_protocol: HeaderProtocol::Praos,
            prev_nonce: None,
            block_number: BlockNo(block_no),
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
            protocol_version: dugite_primitives::block::ProtocolVersion {
                major: 10,
                minor: 0,
            },
            kes_signature: vec![],
        },
        transactions: vec![],
        era,
        raw_cbor: None,
        byron: None,
    }
}

#[test]
fn conway_genesis_boot_never_counts_a_pointer_fund() {
    let ledger = boot(10);
    assert!(
        ledger.epochs.ptr_stake_excluded,
        "a chain that boots in Conway excludes pointer stake from the start"
    );
    assert!(
        ledger.epochs.ptr_stake.is_empty(),
        "the seeded pointer fund must not be counted: {:?}",
        ledger.epochs.ptr_stake
    );
}

#[test]
fn dijkstra_genesis_boot_never_counts_a_pointer_fund() {
    let ledger = boot(12);
    assert!(ledger.epochs.ptr_stake_excluded);
    assert!(ledger.epochs.ptr_stake.is_empty());
}

/// Negative control: a chain that boots in Babbage counts the fund.
#[test]
fn babbage_genesis_boot_counts_a_pointer_fund() {
    let ledger = boot(8);
    assert!(!ledger.epochs.ptr_stake_excluded);
    assert_eq!(ledger.epochs.ptr_stake.values().sum::<u64>(), FUND);
}

/// Forward state equals `state_at_index(0)`, and the next stake distribution
/// (the first epoch boundary) holds no pointer stake.
#[test]
fn conway_genesis_forward_state_equals_reconstruction_and_snap_excludes_it() {
    let mut ledger = boot(10);
    let mut seq =
        dugite_ledger::ledger_seq::LedgerSeq::with_defaults(ledger.clone_without_utxos(), 100);
    let b0 = block(Era::Conway, 10, 1, Hash32::ZERO);
    let d0 = ledger
        .apply_block_with_delta(&b0, BlockValidationMode::ApplyOnly)
        .expect("first block applies");
    seq.push(d0);
    // First block of epoch 1: SNAP rotates the stake distribution.
    let b1 = block(Era::Conway, EPOCH_LENGTH + 1, 2, *b0.hash());
    let d1 = ledger
        .apply_block_with_delta(&b1, BlockValidationMode::ApplyOnly)
        .expect("epoch-boundary block applies");
    seq.push(d1);

    assert!(ledger.epochs.ptr_stake.is_empty());
    for idx in 0..seq.len() {
        let r = seq.state_at_index(idx);
        assert_eq!(
            r.epochs.ptr_stake_excluded,
            ledger.epochs.ptr_stake_excluded
        );
        assert_eq!(r.epochs.ptr_stake, ledger.epochs.ptr_stake, "index {idx}");
    }
    let mark = ledger
        .epochs
        .snapshots
        .mark
        .as_ref()
        .expect("mark snapshot");
    assert_eq!(
        mark.stake_distribution.values().map(|l| l.0).sum::<u64>(),
        0,
        "the next stake distribution holds no pointer stake"
    );
}
