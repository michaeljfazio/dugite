//! `HeaderProtVerTooHigh`: on mainnet, a Conway block whose header names a protocol version
//! more than one above the chain's is refused, as a failure of the block.
//!
//! cardano-ledger 8af7a3a915, `Conway/Rules/Bbody.hs` L311-328: `when (netId == Mainnet)`, with
//! the protocol parameters of the ledger ticked to the block's slot. dugite did not check it.

use dugite_ledger::state::{BlockValidationMode, FuturePParams, LedgerError, LedgerState};
use dugite_primitives::block::{
    Block, BlockHeader, HeaderProtocol, OperationalCert, ProtocolVersion, VrfOutput,
};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::network::NetworkId::{self, Mainnet, Testnet};
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, SlotNo};
use dugite_primitives::transaction::ProtocolParamUpdate;
use BlockValidationMode::{ApplyOnly, ValidateAll};

/// See `block_era_tag.rs`.
const EPOCH: u64 = 21_600;

/// An empty block on the tip of `ls`, whose header names protocol version `major`.
fn block(ls: &LedgerState, era: Era, slot: u64, major: u64) -> Block {
    let number = ls.tip.block_number.0 + 1;
    Block {
        header: BlockHeader {
            header_hash: Hash32::from_bytes([number as u8; 32]),
            prev_hash: ls.tip.point.hash().copied().unwrap_or(Hash32::ZERO),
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
            block_number: BlockNo(number),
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
            protocol_version: ProtocolVersion { major, minor: 0 },
            kes_signature: vec![],
        },
        transactions: vec![],
        era,
        raw_cbor: None,
        byron: None,
        dijkstra: None,
    }
}

/// A ledger at protocol version `current` of `era`, with one block, on `network`.
fn ledger(era: Era, current: u64, network: Option<NetworkId>) -> LedgerState {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = current;
    let mut ls = LedgerState::new(params);
    ls.dijkstra_genesis =
        Some(dugite_primitives::genesis::DijkstraGenesis::shipped_for_tests().into());
    ls.apply_block(&block(&ls, era, 100, current), ApplyOnly)
        .expect("the first block");
    ls.node_network = network;
    ls
}

/// The verdict on a block of `era` at `slot` that names `major`; `Err`: the numbers that the
/// refusal gives.
fn verdict(
    ls: &LedgerState,
    era: Era,
    slot: u64,
    major: u64,
    mode: BlockValidationMode,
) -> Result<(), String> {
    match ls.clone().apply_block(&block(ls, era, slot, major), mode) {
        Ok(()) => Ok(()),
        // The variant of the other failures of a block's body, so the block is recorded as
        // invalid like theirs.
        Err(LedgerError::BlockTxValidationFailed { errors, .. })
            if errors.contains("HeaderProtVerToo") =>
        {
            Err(errors)
        }
        Err(e) => panic!("another failure: {e}"),
    }
}

#[test]
fn a_conway_header_may_name_one_version_above_the_chains_on_mainnet() {
    for current in [9, 10, 11] {
        for network in [Some(Mainnet), Some(Testnet), None] {
            let ls = ledger(Era::Conway, current, network);
            for major in [1, current, current + 1, current + 2, current + 9] {
                let what = format!("{network:?}, chain {current}, header {major}");
                let refused = network == Some(Mainnet) && major > current + 1;
                let got = verdict(&ls, Era::Conway, 200, major, ValidateAll);
                assert_eq!(got.is_err(), refused, "{what}: {got:?}");
                if let Err(text) = got {
                    let next = current + 1;
                    assert!(text.contains(&format!("version {major},")), "{text}");
                    assert!(text.contains(&format!("allowed is {next} ")), "{text}");
                }
                // The checks of a body are not made for a block that is only applied again.
                let again = verdict(&ls, Era::Conway, 200, major, ApplyOnly);
                assert_eq!(again, Ok(()), "{what}");
            }
        }
    }
}

/// It is a rule of the Conway era alone.
#[test]
fn a_header_of_another_era_may_name_any_version() {
    for (era, current) in [(Era::Alonzo, 6), (Era::Babbage, 8), (Era::Dijkstra, 12)] {
        let ls = ledger(era, current, Some(Mainnet));
        for major in [current + 1, current + 2, current + 9] {
            let got = verdict(&ls, era, 200, major, ValidateAll);
            assert_eq!(got, Ok(()), "{era}, header {major}");
        }
        assert_eq!(ls.newest_header_major_after_tick(200), None, "{era}");
    }
}

/// The network is the genesis `networkId`, not what the magic suggests.
#[test]
fn the_network_of_the_genesis_decides() {
    for (magic, genesis) in [(764_824_073, Testnet), (42, Mainnet)] {
        let mut ls = ledger(Era::Conway, 10, None);
        let (epoch, length) = (ls.shelley_transition_epoch, ls.byron_epoch_length);
        ls.set_shelley_transition(epoch, length, magic);
        ls.set_node_network(genesis);
        let got = verdict(&ls, Era::Conway, 200, 12, ValidateAll);
        assert_eq!(got.is_err(), genesis == Mainnet, "magic {magic}: {got:?}");
    }
}

/// The first block of an epoch is judged by the version that this epoch brings: here 9, which
/// the genesis delegates voted for in Babbage's last epoch.
#[test]
fn the_first_block_of_an_epoch_is_judged_by_the_new_version() {
    let mut ls = ledger(Era::Babbage, 8, Some(Mainnet));
    ls.blocks_after_voting = Some(ls.security_param as u32);
    ls.set_update_quorum(2);
    let update = ProtocolParamUpdate {
        protocol_version_major: Some(9),
        protocol_version_minor: Some(0),
        ..Default::default()
    };
    let votes = [1, 2].map(|n| (Hash32::from_bytes([n; 32]), update.clone()));
    ls.epochs
        .pending_pp_updates
        .insert(ls.epoch, votes.to_vec());
    let first = EPOCH + 100;
    for (major, refused) in [(9, false), (10, false), (11, true)] {
        let got = verdict(&ls, Era::Conway, first, major, ValidateAll);
        assert_eq!(got.is_err(), refused, "header {major}: {got:?}");
    }
    // The forger reads the same limit from the ledger before that block.
    assert_eq!(ls.newest_header_major_after_tick(first), Some(10));
    assert_eq!(ls.newest_header_major_after_tick(EPOCH - 1), None);
}

/// What the forger may name: one above the version at its slot, on mainnet only.
#[test]
fn the_forger_reads_the_limit_at_its_slot() {
    for (network, limits) in [(Mainnet, [Some(11), Some(12)]), (Testnet, [None, None])] {
        let mut ls = ledger(Era::Conway, 10, Some(network));
        let mut next = ls.epochs.protocol_params.clone();
        next.protocol_version_major = 11;
        std::sync::Arc::make_mut(&mut ls.gov.governance).future_pparams =
            FuturePParams::DefinitePParamsUpdate(Box::new(next));
        let got = [EPOCH - 1, EPOCH].map(|slot| ls.newest_header_major_after_tick(slot));
        assert_eq!(got, limits, "{network:?}");
    }
}

/// The least that the forger may name is the version at its slot, from Dijkstra on, on every
/// network. It is the limit that the block rule holds a block to.
#[test]
fn the_forger_reads_the_least_version_at_its_slot() {
    for network in [Mainnet, Testnet] {
        assert_eq!(
            ledger(Era::Conway, 11, Some(network)).oldest_header_major_after_tick(200),
            0
        );
        let ls = ledger(Era::Dijkstra, 12, Some(network));
        assert_eq!(ls.oldest_header_major_after_tick(200), 12);
        assert!(verdict(&ls, Era::Dijkstra, 200, 11, ValidateAll).is_err());
        assert!(verdict(&ls, Era::Dijkstra, 200, 12, ValidateAll).is_ok());
    }
    // The first block after the fork: the ledger is still in Conway.
    let mut ls = ledger(Era::Conway, 11, Some(Testnet));
    ls.blocks_after_voting = Some(ls.security_param as u32);
    let mut next = ls.epochs.protocol_params.clone();
    next.protocol_version_major = 12;
    std::sync::Arc::make_mut(&mut ls.gov.governance).future_pparams =
        FuturePParams::DefinitePParamsUpdate(Box::new(next));
    let got = [EPOCH - 1, EPOCH].map(|slot| ls.oldest_header_major_after_tick(slot));
    assert_eq!(got, [0, 12]);
}
