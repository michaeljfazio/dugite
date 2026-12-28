//! dugite does not verify Leios and Peras certificates yet. A block with one, or whose header
//! says it has one, must stop the ledger before anything of it is applied: a certified endorser
//! block has transactions that this node does not have.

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

#[test]
fn a_block_with_a_certificate_is_refused_and_changes_nothing() {
    for (block, name) in [
        (with(true, false, true), "Leios"),
        (with(true, false, false), "Leios"),
        (with(false, false, true), "Leios"),
        (with(true, true, true), "Leios"),
        (with(false, true, false), "Peras"),
    ] {
        for mode in [
            BlockValidationMode::ApplyOnly,
            BlockValidationMode::ValidateAll,
        ] {
            let mut ledger = ledger();
            let era = ledger.era;
            match ledger.apply_block(&block, mode) {
                Err(LedgerError::UnsupportedCertificate { slot, certificate }) => {
                    assert_eq!((slot, certificate), (block.slot().0, name));
                }
                other => panic!("{name}: {other:?}"),
            }
            assert_eq!(ledger.tip.point, Point::Origin);
            assert_eq!(ledger.era, era);
        }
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
