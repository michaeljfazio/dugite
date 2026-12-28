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

use super::era_tag_tests::triggers_up_to;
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
            "genDelegs": {{}}, "updateQuorum": 1,
            "initialFunds": {{ "{addr}": {FUND} }},
            "protocolParams": {{
                "extraEntropy": {{ "tag": "NeutralNonce" }}, "decentralisationParam": 0, "minFeeA": 44, "minFeeB": 155381, "maxBlockBodySize": 65536,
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

/// The ledger the node boots from for a chain at protocol version `pv`, with
/// the config's `TestXHardForkAtEpoch` triggers.
fn boot_with_triggers(pv: u64, triggers: &std::collections::BTreeMap<Era, u64>) -> LedgerState {
    let genesis = genesis_with_pointer_fund();
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = pv;
    let config = super::Node::build_genesis_config(
        Some(&genesis),
        None,
        42,
        0,
        1000,
        None,
        triggers.clone(),
    )
    .unwrap();
    super::Node::init_fresh_ledger(
        &params,
        &params,
        Some(&genesis),
        &config,
        &[],
        None,
        &Default::default(),
    )
}

/// The ledger the node boots from for a chain that starts in the era of the protocol
/// version `pv`.
fn boot(pv: u64) -> LedgerState {
    boot_with_triggers(pv, &triggers_up_to(Era::from_protocol_major(pv)))
}

/// The triggers of a chain that starts in Babbage, with Conway at `epoch`.
fn conway_at(epoch: u64) -> std::collections::BTreeMap<Era, u64> {
    let mut triggers = triggers_up_to(Era::Babbage);
    triggers.insert(Era::Conway, epoch);
    triggers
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
            leios: None,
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
        dijkstra: None,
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

/// Forward state equals `state_at_index` at every index, across the first
/// epoch boundary.
#[test]
fn conway_genesis_forward_state_equals_reconstruction() {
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
    // Sanity only: this ledger has no pools or delegations and `pointer_map`
    // is empty at PV >= 9, so a stake-distribution assertion could not go red.
    // The exclusion is asserted above through `ptr_stake`, the flag, and the
    // reconstruction.
}

/// Genesis at PV 10 whose Conway fork is configured for epoch 2
/// (`TestConwayHardForkAtEpoch = 2`): the chain starts in Babbage, so the fund
/// stays counted and the flag stays false until the real Babbage->Conway
/// transition, which then excludes it.
#[test]
fn pv10_genesis_that_starts_in_babbage_keeps_the_fund_until_the_transition() {
    let triggers = conway_at(2);
    let mut ledger = boot_with_triggers(10, &triggers);
    assert!(
        !ledger.epochs.ptr_stake_excluded,
        "a chain whose Conway fork is at epoch 2 starts in Babbage"
    );
    assert_eq!(ledger.epochs.ptr_stake.values().sum::<u64>(), FUND);

    let b0 = block(Era::Babbage, 10, 1, Hash32::ZERO);
    ledger
        .apply_block(&b0, BlockValidationMode::ApplyOnly)
        .expect("first Babbage block applies");
    assert!(!ledger.epochs.ptr_stake_excluded);
    assert_eq!(ledger.epochs.ptr_stake.values().sum::<u64>(), FUND);

    // First block of epoch 2: the real Babbage->Conway transition.
    let b1 = block(Era::Conway, 2 * EPOCH_LENGTH, 2, *b0.hash());
    ledger
        .apply_block(&b1, BlockValidationMode::ApplyOnly)
        .expect("fork block applies");
    assert!(ledger.epochs.ptr_stake_excluded);
    assert!(ledger.epochs.ptr_stake.is_empty());
}

/// A Conway fork trigger at epoch 0 is a chain that starts in Conway, though its
/// protocol version is still Babbage's.
#[test]
fn conway_trigger_at_epoch_zero_is_a_chain_that_starts_in_conway() {
    let triggers = conway_at(0);
    let ledger = boot_with_triggers(8, &triggers);
    assert!(ledger.epochs.ptr_stake_excluded);
    assert!(ledger.epochs.ptr_stake.is_empty());
}

/// The era schedule steps one era at a time and stops at the first that is not
/// due: a later era's trigger or a high protocol version does not skip one.
#[test]
fn the_start_era_stops_at_the_first_era_that_is_not_due() {
    type Triggers = &'static [(Era, u64)];
    const TO_ALONZO: [(Era, u64); 4] = [
        (Era::Shelley, 0),
        (Era::Allegra, 0),
        (Era::Mary, 0),
        (Era::Alonzo, 0),
    ];
    let cases: [(Triggers, u64, Era); 8] = [
        (&[], 0, Era::Shelley),
        (&[], 208, Era::Byron),
        (&[(Era::Shelley, 0)], 208, Era::Shelley),
        (&TO_ALONZO, 0, Era::Alonzo),
        (&[(Era::Babbage, 0), (Era::Conway, 0)], 0, Era::Shelley),
        (&[(Era::Shelley, 1), (Era::Allegra, 0)], 0, Era::Byron),
        (&[(Era::Allegra, 0), (Era::Mary, 1)], 0, Era::Allegra),
        (&[(Era::Allegra, 0), (Era::Alonzo, 0)], 0, Era::Allegra),
    ];
    for (triggers, transition, era) in cases {
        let map = triggers.iter().copied().collect();
        let at = format!("{triggers:?}, Shelley at {transition}");
        assert_eq!(dugite_ledger::start_era(&map, transition), era, "{at}");
        assert!(!super::chain_starts_in_conway(&map, transition), "{at}");
    }
    // All at once, as on the devnet, and one of them later.
    let mut all = triggers_up_to(Era::Conway);
    assert_eq!(dugite_ledger::start_era(&all, 0), Era::Conway);
    assert!(super::chain_starts_in_conway(&all, 0));
    all.insert(Era::Conway, 2);
    assert_eq!(dugite_ledger::start_era(&all, 0), Era::Babbage);
}

/// The first reward calculation reads `d` and the protocol version of the
/// genesis parameters: `d` as given up to Alonzo, 0 from Babbage on, by the era
/// the chain starts in.
#[test]
fn the_previous_parameters_at_genesis_follow_the_start_era() {
    use dugite_primitives::transaction::Rational;
    let ratio = |numerator, denominator| Rational {
        numerator,
        denominator,
    };
    let boot = |pv: u64, magic: u64, start: Era| {
        let genesis = genesis_with_pointer_fund();
        let mut params = ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = pv;
        params.d = ratio(1, 2);
        let config = super::Node::build_genesis_config(
            Some(&genesis),
            None,
            magic,
            0,
            1000,
            None,
            triggers_up_to(start),
        )
        .unwrap();
        let ledger = super::Node::init_fresh_ledger(
            &params,
            &params,
            Some(&genesis),
            &config,
            &[],
            None,
            &Default::default(),
        );
        (
            ledger.epochs.prev_d,
            ledger.epochs.prev_protocol_version_major,
        )
    };
    assert_eq!(boot(10, 42, Era::Conway), (ratio(0, 1), 10));
    assert_eq!(boot(8, 42, Era::Babbage), (ratio(0, 1), 8));
    assert_eq!(boot(10, 42, Era::Babbage), (ratio(0, 1), 10));
    assert_eq!(boot(6, 42, Era::Alonzo), (ratio(1, 2), 6));
    assert_eq!(boot(10, 42, Era::Alonzo), (ratio(1, 2), 10));
    // Mainnet's magic: starts in Byron, and keeps what it had.
    assert_eq!(boot(2, 764_824_073, Era::Byron), (ratio(1, 1), 6));
}
