//! The rules of Dijkstra's BBODY about certificates and about the version a header names.
//!
//! dugite does not verify Leios certificates yet. A block with one that breaks no other rule must
//! stop the ledger before anything of it is applied, and not count as invalid: a certified
//! endorser block has transactions that this node does not have.

use dugite_ledger::state::{BlockValidationMode, LedgerError, LedgerState};
use dugite_primitives::block::{Block, DijkstraBlockCerts, LeiosCert, Point};
use dugite_primitives::era::Era;
use dugite_primitives::protocol_params::ProtocolParameters;

/// A real empty block.
fn empty_block() -> Block {
    let cbor = include_bytes!(
        "../../dugite-serialization/tests/fixtures/dijkstra/dijkstra_131760054.cbor"
    );
    dugite_serialization::decode_block(cbor).expect("a real block")
}

fn ledger() -> LedgerState {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = 12;
    let mut ledger = LedgerState::new(params);
    ledger.dijkstra_genesis =
        Some(dugite_primitives::genesis::DijkstraGenesis::shipped_for_tests().into());
    ledger
}

fn with(leios: bool, peras: bool, flag: bool) -> Block {
    let mut block = empty_block();
    block.dijkstra = Some(Box::new(DijkstraBlockCerts {
        leios: leios.then(|| LeiosCert {
            signers: vec![0x80],
            signature: vec![0; 48],
        }),
        peras: peras.then(Vec::new),
    }));
    block.header.leios.as_mut().unwrap().contains_leios_cert = flag;
    block
}

const MODES: [BlockValidationMode; 2] = [
    BlockValidationMode::ApplyOnly,
    BlockValidationMode::ValidateAll,
];

/// Apply `block`, which must fail and change nothing.
fn refusal(block: &Block, mode: BlockValidationMode) -> LedgerError {
    let mut ledger = ledger();
    let era = ledger.era;
    let error = ledger.apply_block(block, mode).expect_err("refused");
    assert_eq!(ledger.tip.point, Point::Origin);
    assert_eq!(ledger.era, era);
    error
}

fn assert_invalid(block: &Block, mode: BlockValidationMode, failure: &str) {
    match refusal(block, mode) {
        LedgerError::BlockTxValidationFailed { slot, errors, .. } => {
            assert_eq!(slot, block.slot().0);
            assert!(errors.starts_with(failure), "{errors}");
        }
        other => panic!("{failure}: {other:?}"),
    }
}

#[test]
fn a_leios_certificate_is_no_verdict() {
    let block = with(true, false, true);
    for mode in MODES {
        let error = refusal(&block, mode);
        assert!(
            matches!(error, LedgerError::UnsupportedCertificate { slot } if slot == block.slot().0),
            "{error:?}"
        );
    }
}

#[test]
fn a_block_that_breaks_a_certificate_rule_is_invalid() {
    let flag = "LeiosCertBlockHeaderFlagMismatch";
    let mut with_a_transaction = with(true, false, true);
    let cbor = include_bytes!(
        "../../dugite-serialization/tests/fixtures/dijkstra/dijkstra_131770082.cbor"
    );
    let other = dugite_serialization::decode_block(cbor).expect("a real block");
    assert!(!other.transactions.is_empty(), "control");
    with_a_transaction.transactions = other.transactions;
    for (block, failure) in [
        (with(true, false, false), flag),
        (with(false, false, true), flag),
        (with(false, true, false), "PerasCertValidationFailed"),
        (with(true, true, true), "PerasCertValidationFailed"),
        (with_a_transaction, "LeiosCertBlockBodyHasTxs"),
    ] {
        for mode in MODES {
            assert_invalid(&block, mode, failure);
        }
    }
}

/// The version a header names is the highest its maker supports. Above the chain's it is right.
#[test]
fn a_header_that_names_an_earlier_version_is_refused() {
    let named = |major| {
        let mut block = empty_block();
        block.header.protocol_version.major = major;
        block
    };
    let mode = BlockValidationMode::ValidateAll;
    assert_invalid(&named(11), mode, "HeaderProtVerTooLow");
    for major in [12, 13] {
        ledger()
            .apply_block(&named(major), mode)
            .unwrap_or_else(|e| panic!("version {major}: {e}"));
    }
}

#[test]
fn a_block_without_one_is_applied() {
    let mut ledger = ledger();
    let block = with(false, false, false);
    ledger
        .apply_block(&block, BlockValidationMode::ApplyOnly)
        .expect("applies");
    assert_eq!(ledger.era, Era::Dijkstra);
    assert_eq!(ledger.tip.point.hash(), Some(block.hash()));
}
