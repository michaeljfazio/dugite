//! `Node::import_haskell_ledger_snapshot` on ledger snapshots in cardano-node 11.2's layout:
//! `state`, `tables` and `meta`.
//!
//! - Two snapshots of a small chain, stored by cardano-node 11.2.4's own tools
//!   (`tests/fixtures/cardano-node-11.2.4-snapshot/README.md`).
//! - One put together here, for what the small chain does not have: 400 UTxOs of preview with
//!   native tokens, datums and reference scripts, and the `NewEpochState` that cardano-node
//!   11.2.2 gave as its reply to `query ledger-state` (`README-cardano-node-11.2.2.md`). The two
//!   belong to different chains, so the stake in the state is replaced with that of the UTxOs:
//!   the import compares them. The UTxOs are the start of a tables file whose node still wrote
//!   the output index little-endian (`preview_tvar_head_64k.bin`); it is turned to big-endian, as
//!   codec version 1 has it. The bytes around them are written as ouroboros-consensus 5.5.0.0
//!   does it (88ae3dbc203891130b77247d9efd0f5606da1533), with a made-up tip, nonces and
//!   operational certificate counter.
//!
//! The import is right when dugite then answers with the bytes that cardano-node wrote.

use super::pulser_wire_tests::{ask, ask_with, at, DEBUG_NEW_EPOCH_STATE};
use super::Node;
use crate::genesis::ShelleyGenesis;
use dugite_ledger::state::non_myopic::{Likelihood, NonMyopic};
use dugite_ledger::LedgerState;
use dugite_primitives::hash::{blake2b_224, Hash28, Hash32};
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::transaction::{OutputDatum, ScriptRef, TransactionInput};
use dugite_primitives::value::Lovelace;
use dugite_serialization::haskell_snapshot::{HaskellLedgerState, HaskellRewardUpdate};
use dugite_serialization::mempack::snapshot_crc_of_concat;
use minicbor::{Decoder, Encoder};
use std::path::Path;

const NEW_EPOCH_STATE: &[u8] = include_bytes!(
    "../../../dugite-serialization/tests/fixtures/cardano_node_11_2_2_devnet_epoch4_new_epoch_state.cbor"
);
const PREVIEW_TABLES_HEAD: &[u8] =
    include_bytes!("../../../dugite-serialization/test_fixtures/preview_tvar_head_64k.bin");

pub(super) const DEBUG_CHAIN_DEP_STATE: u8 = 13;

/// The files of a real snapshot, and the genesis of its chain.
macro_rules! real {
    ($file:expr) => {
        include_bytes!(concat!(
            "../../tests/fixtures/cardano-node-11.2.4-snapshot/",
            $file
        ))
    };
}
pub(super) const GENESIS: &[u8] = real!("shelley-genesis.json");
/// `(slot, block, state, tables, meta)`.
pub(super) type Snapshot = (u64, u64, &'static [u8], &'static [u8], &'static [u8]);
macro_rules! snapshot {
    ($slot:literal, $block:literal) => {
        (
            $slot,
            $block,
            real!(concat!($slot, "/state")),
            real!(concat!($slot, "/tables")),
            real!(concat!($slot, "/meta")),
        )
    };
}
/// The three states of a reward update, all in epoch 5: not started, being computed (the
/// window opens after slot 1080), complete.
pub(super) const REAL: [Snapshot; 3] = [
    snapshot!(1030, 518),
    snapshot!(1084, 547),
    snapshot!(1167, 590),
];
/// The chain's blocks after slot 1030, up to slot 1420 in epoch 7.
pub(super) const BLOCKS: &[u8] = real!("blocks-1032-1420.cbor");
/// cardano-node's `state` further on: after the boundary at slot 1200, while the next reward
/// update is being computed, and after the boundary at slot 1400.
const LATER: [(u64, &[u8]); 3] = [
    (1210, real!("1210/state")),
    (1290, real!("1290/state")),
    (1420, real!("1420/state")),
];

/// How many blocks from slot 80 of the epoch on, the voting deadline, cardano-node had counted
/// at each slot (`shelleyAfterVoting`, the last field of the ledger state). Slots 1080 and 1280
/// themselves have a block.
const AFTER_VOTING: [(u64, u32); 6] = [
    (1030, 0),
    (1084, 5),
    (1167, 48),
    (1210, 0),
    (1290, 6),
    (1420, 0),
];
fn after_voting(slot: u64) -> Option<u32> {
    let known = AFTER_VOTING.iter().find(|(at, _)| *at == slot);
    Some(known.unwrap().1)
}

const CONWAY: u64 = 6;
/// In epoch 4: the devnet has 200 slots per epoch. The recorded state has no reward update yet,
/// so its last block is not after slot 880 (4k/f is 80).
const TIP_SLOT: u64 = 870;
const TIP_BLOCK: u64 = 485;
const TIP_HASH: [u8; 32] = [0xAA; 32];

/// The Peras state before an era that enables Peras: a resolver without contexts, and no
/// certificate (`Ledger/Peras.hs` L76-88, `Peras/Context.hs` L292-301).
const NO_PERAS: [u8; 6] = [0x82, 0x83, 0x01, 0x80, 0x80, 0x80];

type Cbor<'a> = Encoder<&'a mut Vec<u8>>;

/// `encodeTelescope` (`HardFork/Combinator/Serialisation/Common.hs` L375-395) in Conway.
/// `starts` has the first epoch of every era, with 200 slots of 1 s per epoch. A bound is the
/// time in picoseconds, the slot, the epoch and the Peras round
/// (`HardFork/History/Summary.hs` L573-581).
fn telescope(e: &mut Cbor, starts: &EraStarts, current: impl FnOnce(&mut Cbor)) {
    let bound = |e: &mut Cbor, epoch: u64| {
        let slot = epoch * 200;
        e.array(4).unwrap().u64(slot * 1_000_000_000_000).unwrap();
        e.u64(slot).unwrap().u64(epoch).unwrap().u8(0).unwrap();
    };
    e.array(CONWAY + 1).unwrap();
    for past_era in starts.windows(2) {
        e.array(2).unwrap();
        bound(e, past_era[0]);
        bound(e, past_era[1]);
    }
    e.array(2).unwrap();
    bound(e, starts[CONWAY as usize]);
    current(e);
}

/// The first epochs of the eras from Byron to Conway.
type EraStarts = [u64; CONWAY as usize + 1];
/// Every era of a devnet starts at its genesis.
const AT_GENESIS: EraStarts = [0; CONWAY as usize + 1];

/// The `state` file. `peras` is the encoded third element, which cardano-node 11.1 does not
/// write (`encodeExtLedgerState`, `Ledger/Extended.hs` L411-438).
fn state_file(peras: Option<&[u8]>) -> Vec<u8> {
    state_file_of(NEW_EPOCH_STATE, peras, &AT_GENESIS)
}

fn state_file_of(new_epoch_state: &[u8], peras: Option<&[u8]>, starts: &EraStarts) -> Vec<u8> {
    let mut out = Vec::new();
    let mut e = Encoder::new(&mut out);
    e.array(2).unwrap().u8(1).unwrap(); // snapshotEncodingVersion1
    e.array(if peras.is_some() { 3 } else { 2 }).unwrap();
    // `encodeShelleyLedgerState`, `Shelley/Ledger/Ledger.hs` L829-845.
    telescope(&mut e, starts, |e| {
        e.array(2).unwrap().u8(2).unwrap();
        e.array(3).unwrap();
        e.array(1).unwrap().array(3).unwrap();
        e.u64(TIP_SLOT).unwrap().u64(TIP_BLOCK).unwrap();
        e.bytes(&TIP_HASH).unwrap();
        e.writer_mut()
            .extend_from_slice(&with_the_stake_of_the_tables(new_epoch_state));
        e.u8(0).unwrap(); // shelleyAfterVoting
    });
    // `encodeHeaderState`, `HeaderValidation.hs` L728-740. The tip names its era.
    e.array(2).unwrap();
    e.array(1).unwrap().array(2).unwrap().u64(CONWAY).unwrap();
    e.array(3).unwrap().u64(TIP_SLOT).unwrap();
    e.bytes(&TIP_HASH).unwrap().u64(TIP_BLOCK).unwrap();
    // `PraosState`, `Protocol/Praos.hs` L298-321.
    telescope(&mut e, starts, |e| {
        e.array(2).unwrap().u8(0).unwrap();
        e.array(8).unwrap();
        e.array(2).unwrap().u8(1).unwrap().u64(TIP_SLOT).unwrap();
        e.map(1).unwrap().bytes(&[0xCC; 28]).unwrap().u8(3).unwrap();
        for nonce in 1..=6u8 {
            e.array(2).unwrap().u8(1).unwrap();
            e.bytes(&[nonce; 32]).unwrap();
        }
    });
    if let Some(peras) = peras {
        e.writer_mut().extend_from_slice(peras);
    }
    out
}

/// `new_epoch_state` with the stake of the outputs in [`tables_file`] as `utxosInstantStake`.
fn with_the_stake_of_the_tables(new_epoch_state: &[u8]) -> Vec<u8> {
    use dugite_serialization::mempack::{TvarIterator, TxIxEndianness};
    let mut stake = std::collections::BTreeMap::new();
    let tables = tables_file().0;
    for entry in TvarIterator::new_with_endianness(&tables, TxIxEndianness::Big).unwrap() {
        let output = entry.unwrap().1;
        // As in `assert_state_with_the_stake_of_the_tables`: scripts first.
        if output.address[0] >> 4 < 4 {
            let is_script = output.address[0] & 0x20 != 0;
            let key = (!is_script, output.address[29..57].to_vec());
            *stake.entry(key).or_insert(0) += output.coin;
        }
    }
    let entries: Vec<Vec<u8>> = stake
        .into_iter()
        .map(|((is_key, hash), coin): ((bool, Vec<u8>), u64)| {
            let mut entry = Vec::new();
            let mut e = Encoder::new(&mut entry);
            e.array(2).unwrap().u8(u8::from(!is_key)).unwrap();
            e.bytes(&hash).unwrap().u64(coin).unwrap();
            entry
        })
        .collect();
    let old = at(new_epoch_state, &[3, 1, 1, 4]);
    let start = old.as_ptr() as usize - new_epoch_state.as_ptr() as usize;
    [
        &new_epoch_state[..start],
        &collection(5, &entries),
        &new_epoch_state[start + old.len()..],
    ]
    .concat()
}

/// The `tables` file, and the number of its entries: `array(1)` with one indefinite map
/// (`LedgerDB/V2/InMemory.hs` L426-434).
fn tables_file() -> (Vec<u8>, usize) {
    tables_file_with(1)
}

/// [`tables_file`] with every output `copies` times, of other transactions.
pub(super) fn tables_file_with(copies: u8) -> (Vec<u8>, usize) {
    tables_of(None, copies, |_| true)
}

/// The entries of `real`, a tables file of cardano-node, and `copies` times those outputs of
/// [`tables_file`] whose address has no stake part: the stake is that of `real`.
pub(super) fn tables_with_the_stake_of(real: &[u8], copies: u8) -> (Vec<u8>, usize) {
    // `TxOutCompact*` and those with a datum or script begin with their tag, the length of the
    // address and its header; 6 and 7 are the enterprise addresses. The other tags are for
    // outputs with a stake credential.
    tables_of(Some(real), copies, |output| {
        matches!(output[0], 0 | 1 | 4 | 5) && matches!(output[2] >> 4, 6 | 7)
    })
}

fn tables_of(real: Option<&[u8]>, copies: u8, take: fn(&[u8]) -> bool) -> (Vec<u8>, usize) {
    let mut out = Vec::new();
    let mut e = Encoder::new(&mut out);
    e.array(1).unwrap().begin_map().unwrap();
    let mut entries = 0;
    if let Some(real) = real {
        let mut d = Decoder::new(real);
        assert_eq!(d.array().unwrap(), Some(1));
        for _ in 0..d.map().unwrap().expect("a map with its length") {
            e.bytes(d.bytes().unwrap()).unwrap();
            e.bytes(d.bytes().unwrap()).unwrap();
            entries += 1;
        }
    }
    for copy in 0..copies {
        let mut d = Decoder::new(PREVIEW_TABLES_HEAD);
        assert_eq!(d.array().unwrap(), Some(1));
        assert_eq!(d.map().unwrap(), None);
        // The recording stops inside an entry.
        while let (Ok(key), Ok(output)) = (d.bytes(), d.bytes()) {
            if !take(output) {
                continue;
            }
            let mut key = key.to_vec();
            key[31] ^= copy;
            key[32..].reverse();
            e.bytes(&key).unwrap().bytes(output).unwrap();
            entries += 1;
        }
    }
    e.end().unwrap();
    (out, entries)
}

pub(super) fn write_snapshot(dir: &Path, state: &[u8], tables: &[u8]) {
    let checksum = snapshot_crc_of_concat(crc32fast::hash(state), Some(crc32fast::hash(tables)));
    std::fs::write(dir.join("state"), state).unwrap();
    std::fs::write(dir.join("tables"), tables).unwrap();
    std::fs::write(
        dir.join("meta"),
        format!(r#"{{"backend":"utxohd-mem","checksum":{checksum},"tablesCodecVersion":1}}"#),
    )
    .unwrap();
}

/// Import `dir` and load the result as the node does when it starts. Both devnets have 200
/// slots per epoch and magic 42.
fn import(dir: &Path) -> anyhow::Result<LedgerState> {
    // As the devnets' configuration; their magic is of no known network.
    import_with(
        dir,
        super::era_tag_tests::triggers_up_to(dugite_primitives::era::Era::Conway),
    )
}

fn import_with(
    dir: &Path,
    triggers: std::collections::BTreeMap<dugite_primitives::era::Era, u64>,
) -> anyhow::Result<LedgerState> {
    import_of(dir, configuration(triggers))
}

pub(super) type Configuration = (
    ShelleyGenesis,
    ProtocolParameters,
    dugite_ledger::state::GenesisConfig,
);

pub(super) fn import_of(
    dir: &Path,
    (genesis, params, config): Configuration,
) -> anyhow::Result<LedgerState> {
    let native = dir.join("ledger-snapshot.bin");
    Node::import_haskell_ledger_snapshot(dir, &native, &params, &config, None, &|_| Ok(()))?;
    let mut ledger = LedgerState::load_snapshot(&native)?;
    Node::apply_genesis_config_to_loaded_snapshot(&mut ledger, Some(&genesis), &config);
    Ok(ledger)
}

/// `ledger` after a restart of the node: saved, and loaded as the node does when it starts.
fn restarted(
    mut ledger: LedgerState,
    triggers: std::collections::BTreeMap<dugite_primitives::era::Era, u64>,
) -> LedgerState {
    // The node clears it after every block.
    ledger.pending_era_transition = None;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger-snapshot.bin");
    ledger.save_snapshot(&path).unwrap();
    let mut ledger = LedgerState::load_snapshot(&path).unwrap();
    let (genesis, _, config) = configuration(triggers);
    Node::apply_genesis_config_to_loaded_snapshot(&mut ledger, Some(&genesis), &config);
    ledger
}

pub(super) fn configuration(
    triggers: std::collections::BTreeMap<dugite_primitives::era::Era, u64>,
) -> Configuration {
    configuration_with(GENESIS, triggers)
}

pub(super) fn configuration_with(
    genesis: &[u8],
    triggers: std::collections::BTreeMap<dugite_primitives::era::Era, u64>,
) -> Configuration {
    let genesis: ShelleyGenesis = serde_json::from_slice(genesis).unwrap();
    let mut params = ProtocolParameters::mainnet_defaults();
    genesis.apply_to_protocol_params(&mut params);
    let mut config = Node::build_genesis_config(
        Some(&genesis),
        Some(Hash32::from_bytes([0x07; 32])),
        42,
        21_600,
        20_000,
        None,
        triggers,
    )
    .unwrap();
    let dijkstra = dugite_primitives::genesis::DijkstraGenesis::shipped_for_tests();
    config.dijkstra_genesis = Some(std::sync::Arc::new(dijkstra));
    (genesis, params, config)
}

/// The state names its epoch. A configuration that puts its tip in another one has the start
/// of the Shelley era wrong: the import is refused and no snapshot is written.
#[test]
fn an_import_in_another_epoch_than_the_configuration_gives_is_refused() {
    use dugite_primitives::era::Era;
    let dir = tempfile::tempdir().unwrap();
    write_snapshot(dir.path(), &state_file(Some(&NO_PERAS)), &tables_file().0);
    let error = import_with(dir.path(), [(Era::Shelley, 1)].into()).expect_err("refused");
    assert!(
        error.is::<super::start_era::OtherEpochNumbers>(),
        "{error:#}"
    );
    let text = error.to_string();
    assert!(
        text.contains(
            "is in epoch 4 at slot 870, and by the node configuration that slot is in \
                       epoch 0"
        ),
        "{text}"
    );
    assert!(!dir.path().join("ledger-snapshot.bin").exists());
    assert_eq!(import(dir.path()).expect("control").epoch.0, 4);
}

/// The ledger state of a Mithril import comes from the database of a running node, so it can
/// be newer than the last block that came with it. The start refuses to import it. With its
/// block stored it is the start point.
///
/// An earlier version left it as a ledger snapshot. The start passes that over, as cardano-node
/// does (`InitFailureTooRecent`, ouroboros-consensus 5.5.0.0 `LedgerDB/API.hs`): the ledger is
/// never ahead of the ChainDB.
#[tokio::test(flavor = "multi_thread")]
async fn an_imported_state_newer_than_the_stored_blocks_is_not_used() {
    use dugite_primitives::block::Point;
    let mut blocks = Vec::new();
    let mut d = Decoder::new(BLOCKS);
    while d.position() < BLOCKS.len() {
        let start = d.position();
        d.skip().unwrap();
        blocks.push(BLOCKS[start..d.position()].to_vec());
    }
    let (at, _, state, tables, meta) = REAL[1];
    let slot_of = |cbor: &Vec<u8>| dugite_serialization::decode_block(cbor).unwrap().slot().0;
    let holds_it = blocks.iter().position(|b| slot_of(b) == at).unwrap() + 1;
    let hash = *dugite_serialization::decode_block(&blocks[holds_it - 1])
        .unwrap()
        .hash();
    let _one = super::forge_clock_tests::one_log_test_at_a_time().await;
    let (logs, _guard) = super::forge_clock_tests::capture_logs();

    for backend in [
        dugite_storage::UtxoBackend::InMemory,
        dugite_storage::UtxoBackend::Lsm,
    ] {
        for (stored, used) in [
            (holds_it - 1, false),
            (holds_it, true),
            (holds_it + 9, true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("shelley-genesis.json"), GENESIS).unwrap();
            std::fs::create_dir_all(dir.path().join("db/immutable")).unwrap();
            let end = super::start_sequence_tests::append_to_the_immutable_db(
                dir.path(),
                &blocks[..stored],
            );
            // As `mithril-import` leaves it.
            let import = dir.path().join("db/haskell-ledger");
            let files = import.join(at.to_string());
            std::fs::create_dir_all(&files).unwrap();
            for (name, bytes) in [("state", state), ("tables", tables), ("meta", meta)] {
                std::fs::write(files.join(name), bytes).unwrap();
            }

            let mut storage = super::startup_replay_tests::lsm_storage();
            storage.utxo.backend = backend;
            if !used {
                let error = super::era_tag_tests::try_build_node(dir.path(), storage.clone());
                let error = error.err().expect("refused").to_string();
                for part in [
                    files.display().to_string(),
                    hash.to_hex(),
                    format!("the stored blocks end at {end}"),
                    super::start_point::NEWER_THAN_THE_CHAIN.to_string(),
                    "Import a later Mithril snapshot".to_string(),
                    "before one whose endorser block is not there".to_string(),
                ] {
                    assert!(error.contains(&part), "no {part} in {error}");
                }
                assert!(files.join("tables").exists(), "the files stay");
                let db = dir.path().join("db");
                assert!(super::start_point::ledger_snapshot_files(&db).is_empty());

                let (_, params, config) = configuration(super::era_tag_tests::triggers_up_to(
                    dugite_primitives::era::Era::Conway,
                ));
                let latest = db.join(super::start_point::LATEST_SNAPSHOT);
                Node::import_haskell_ledger_snapshot(
                    &files,
                    &latest,
                    &params,
                    &config,
                    None,
                    &|_| Ok(()),
                )
                .unwrap();
                std::fs::remove_dir_all(&import).unwrap();
            }
            let before = logs.lines_with("LATER Mithril snapshot").len();
            let node = super::era_tag_tests::build_node(dir.path(), storage);
            assert!(!import.exists(), "control: the state was imported");
            let said = &logs.lines_with("LATER Mithril snapshot")[before..];
            if used {
                assert!(said.is_empty(), "{said:?}");
            } else {
                assert_eq!(said.len(), 1, "{said:?}");
                for part in [
                    format!("snapshot_slot={at} "),
                    format!("snapshot_hash={} ", hash.to_hex()),
                    format!("chain_end={end}"),
                ] {
                    assert!(said[0].contains(&part), "no {part} in {}", said[0]);
                }
            }
            let tip = node.chain_db.read().await.get_tip().point;
            assert_eq!(tip, end, "control: the stored blocks");
            let ledger = node.ledger_state.read().await.tip.point.clone();
            if used {
                assert_eq!(ledger.slot().map(|s| s.0), Some(at));
            } else {
                assert_eq!(ledger, Point::Origin);
            }
        }
    }
}

/// The leaves in which two CBOR values differ, with their paths.
pub(super) fn differences(got: &[u8], want: &[u8]) -> Vec<String> {
    fn elements<'a>(d: &mut Decoder<'a>, n: Option<u64>, per: u64) -> Vec<&'a [u8]> {
        let mut out = Vec::new();
        while n.map_or_else(
            || d.datatype().unwrap() != minicbor::data::Type::Break,
            |n| (out.len() as u64) < n * per,
        ) {
            let start = d.position();
            d.skip().unwrap();
            out.push(&d.input()[start..d.position()]);
        }
        out
    }
    fn walk(path: &str, got: &[u8], want: &[u8], out: &mut Vec<String>) {
        if got == want {
            return;
        }
        let (mut a, mut b) = (Decoder::new(got), Decoder::new(want));
        // Major types 4 and 5: array and map.
        let parts = match (got[0] >> 5, want[0] >> 5) {
            (4, 4) => {
                let (n, m) = (a.array().unwrap(), b.array().unwrap());
                Some((elements(&mut a, n, 1), elements(&mut b, m, 1)))
            }
            (5, 5) => {
                let (n, m) = (a.map().unwrap(), b.map().unwrap());
                Some((elements(&mut a, n, 2), elements(&mut b, m, 2)))
            }
            _ => None,
        };
        match parts {
            Some((a, b)) if a.len() == b.len() && a != b => {
                for (i, (a, b)) in a.iter().zip(&b).enumerate() {
                    walk(&format!("{path}/{i}"), a, b, out);
                }
            }
            _ => out.push(format!(
                "{path}: dugite {} cardano-node {}",
                hex::encode(&got[..got.len().min(60)]),
                hex::encode(&want[..want.len().min(60)])
            )),
        }
    }
    let mut out = Vec::new();
    walk("", got, want, &mut out);
    out
}

/// Fail with the leaves in which dugite's reply differs from cardano-node's bytes.
pub(super) fn assert_same(what: &str, got: &[u8], want: &[u8]) {
    let differences = differences(got, want);
    assert!(
        differences.is_empty(),
        "{what}:\n{}",
        differences.join("\n")
    );
    assert_eq!(got, want, "{what}");
}

fn real_snapshot((_, _, state, tables, meta): Snapshot) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, bytes) in [("state", state), ("tables", tables), ("meta", meta)] {
        std::fs::write(dir.path().join(name), bytes).unwrap();
    }
    dir
}

/// A snapshot that cardano-node 11.2.4 wrote is imported whole: dugite's replies to `query
/// ledger-state` and `query protocol-state` are the states in the snapshot as cardano-node
/// 12.0.1 writes them, and the UTxOs are
/// the initial funds of the genesis, as no block of the chain spends one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_real_cardano_node_11_2_4_snapshot_is_imported_whole() {
    let genesis: serde_json::Value = serde_json::from_slice(GENESIS).unwrap();
    let funds = genesis["extraConfig"]["initialFunds"]["data"].as_object();
    let mut funds: Vec<(String, u64)> = funds
        .unwrap()
        .iter()
        .map(|(address, coin)| (address.clone(), coin.as_u64().unwrap()))
        .collect();
    funds.sort();
    assert_eq!(funds.len(), 6);

    for snapshot in REAL {
        let (slot, block, state, ..) = snapshot;
        let dir = real_snapshot(snapshot);
        let ledger = import(dir.path()).unwrap();
        assert_eq!(ledger.tip.point.slot().unwrap().0, slot);
        assert_eq!(ledger.tip.block_number.0, block);
        assert_eq!(ledger.blocks_after_voting, after_voting(slot));

        let (byron, mut shelley): (Vec<_>, Vec<_>) = ledger
            .utxo
            .utxo_set
            .iter()
            .into_iter()
            .map(|(_, o)| (hex::encode(o.address.to_bytes()), o.value.coin.0))
            .partition(|(address, _)| address.starts_with("82d818"));
        shelley.sort();
        assert_eq!(shelley, funds, "slot {slot}");
        // `nonAvvmBalances` of the Byron genesis.
        assert_eq!(
            byron.iter().map(|(_, coin)| *coin).collect::<Vec<_>>(),
            [3_000_000_000; 2],
            "slot {slot}"
        );

        let nes = as_cardano_node_12(new_epoch_state(state), slot);
        let reply = ask(ledger, DEBUG_NEW_EPOCH_STATE).await;
        assert_same(&format!("slot {slot}"), &reply, &nes);
        let reply = ask(import(dir.path()).unwrap(), DEBUG_CHAIN_DEP_STATE).await;
        let praos = praos_as_cardano_node_12(praos_state(state));
        assert_same(&format!("protocol state, slot {slot}"), &reply, &praos);
    }
}

/// A registered pool's reward account has no network in the state file. The import takes the one
/// of the Shelley genesis, as cardano-node does (`stakePoolStateToStakePoolParams`,
/// cardano-ledger 8af7a3a915 `State/StakePool.hs` L310-324): `GetPoolState` answers with it. The
/// genesis of the chain is changed to say "Mainnet", and its magic stays 42, so the network
/// comes from there and not from the magic.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_imported_pool_has_the_network_of_the_genesis_in_its_reward_address() {
    let testnet = String::from_utf8(GENESIS.to_vec()).unwrap();
    let mainnet = testnet.replace(r#""networkId": "Testnet""#, r#""networkId": "Mainnet""#);
    assert_ne!(mainnet, testnet);
    for (genesis, header) in [(testnet, 0xe0), (mainnet, 0xe1)] {
        let dir = real_snapshot(REAL[0]);
        let triggers = super::era_tag_tests::triggers_up_to(dugite_primitives::era::Era::Conway);
        let configuration = configuration_with(genesis.as_bytes(), triggers);
        let ledger = import_of(dir.path(), configuration).unwrap();

        let snapshots = &ledger.epochs.snapshots;
        let stored = [
            &ledger.certs.pool_params,
            &snapshots.mark.as_ref().unwrap().pool_params,
            &snapshots.set.as_ref().unwrap().pool_params,
            &snapshots.go.as_ref().unwrap().pool_params,
        ];
        for pools in stored {
            assert!(!pools.is_empty(), "control: there is a pool");
            for pool in pools.values() {
                assert_eq!(pool.reward_account[0], header);
            }
        }
        let accounts: Vec<Vec<u8>> = ledger
            .certs
            .pool_params
            .values()
            .map(|pool| pool.reward_account.clone())
            .collect();

        // `[19, SNothing]`: `GetPoolState` of every pool.
        let reply = ask_with(ledger, &[0x82, 0x13, 0x80]).await;
        for account in accounts {
            let wire = [&[0x58, 0x1d][..], &account].concat();
            assert!(
                reply.windows(wire.len()).any(|part| part == wire),
                "{} is not in {}",
                hex::encode(wire),
                hex::encode(&reply)
            );
        }
    }
}

/// `NewEpochState` in a `state` file: [1, [ledger telescope, [tip, consensus telescope],
/// Peras]], where the last element of a telescope is `[bound, state]`.
fn new_epoch_state(state: &[u8]) -> &[u8] {
    at(state, &[1, 0, CONWAY as usize, 1, 1, 1])
}

fn praos_state(state: &[u8]) -> &[u8] {
    praos_state_of(state, CONWAY as usize)
}

/// The same in a state of another era.
pub(super) fn praos_state_of(state: &[u8], era: usize) -> &[u8] {
    at(state, &[1, 1, 1, era, 1])
}

/// The elements of a list of fewer than 24.
fn fields(cbor: &[u8]) -> Vec<Vec<u8>> {
    let n = Decoder::new(cbor).array().unwrap().unwrap() as usize;
    (0..n).map(|i| at(cbor, &[i]).to_vec()).collect()
}

/// `cbor` with `change` made to the fields of the list at `path`.
fn with_fields(cbor: &[u8], path: &[usize], change: impl FnOnce(&mut Vec<Vec<u8>>)) -> Vec<u8> {
    let old = at(cbor, path);
    let start = old.as_ptr() as usize - cbor.as_ptr() as usize;
    let mut fields = fields(old);
    change(&mut fields);
    let new = collection(4, &fields);
    [&cbor[..start], &new, &cbor[start + old.len()..]].concat()
}

/// A Conway `NewEpochState` of cardano-node 11.2.4 at `slot` as cardano-node 12.0.1 writes it,
/// which is how dugite replies. The values that both have are taken over byte for byte; what
/// 12.0.1 adds is, in Conway, what is given here (cardano-ledger 12.0.1):
/// * `nesLastTickSlotNo` is the slot of the last block (`Shelley/Rules/Tick.hs` L278), and
///   `nesPd` is no longer there (`Shelley/LedgerState/Types.hs` L398-406);
/// * `lsLastEbAnnouncement` is `SNothing` (L509-513 there);
/// * `psBlsKeyHashes` is an empty set (`State/CertState.hs` L273-274);
/// * `msLeiosMaxKeyAge` is 0 (`State/SnapShots.hs` L417-426);
/// * the free variables of a reward computation have `minPoolCost` of the previous epoch's
///   parameters, and the margin 0 (`Shelley/RewardUpdate.hs` L233-241,
///   `Shelley/LedgerState/PulsingReward.hs` L205, `Core/PParams.hs` L521).
fn as_cardano_node_12(nes: &[u8], slot: u64) -> Vec<u8> {
    // `minPoolCost` in `cgsPrevPParams`.
    let min_pool_cost = at(nes, &[3, 1, 1, 3, 4, 13]).to_vec();
    let mut out = nes.to_vec();
    let nes_ru = fields(at(nes, &[4]));
    if nes_ru.first().is_some_and(|ru| fields(ru)[0] == [0]) {
        out = with_fields(&out, &[4, 0, 2, 1], |free_vars| {
            assert_eq!(free_vars.len(), 4);
            free_vars.insert(3, min_pool_cost);
            free_vars.insert(4, vec![0xd8, 30, 0x82, 0, 1]);
        });
    }
    out = with_fields(&out, &[3, 2, 0], |mark| {
        assert_eq!(mark.len(), 3);
        mark.push(vec![0]);
    });
    out = with_fields(&out, &[3, 1, 0, 1], |p_state| {
        assert_eq!(p_state.len(), 4);
        p_state.push(vec![0xd9, 1, 2, 0x80]);
    });
    out = with_fields(&out, &[3, 1], |ledger_state| {
        assert_eq!(ledger_state.len(), 2);
        ledger_state.push(vec![0x80]);
    });
    with_fields(&out, &[], |nes| {
        assert_eq!(nes.len(), 7);
        nes.remove(5);
        nes.insert(0, minicbor::to_vec(slot).unwrap());
    })
}

/// The same for the state of the protocol: 12.0.1 has no version in front of it, and `[slot]`
/// instead of `[1, slot]` (ouroboros-consensus 12.0.1 `Protocol/PolyPraos.hs` L385-411; 11.2.4
/// `Protocol/Praos.hs` L308-321).
fn praos_as_cardano_node_12(praos: &[u8]) -> Vec<u8> {
    let versioned = fields(praos);
    assert_eq!((versioned.len(), &versioned[0][..]), (2, &[0][..]));
    with_fields(&versioned[1], &[0], |slot| {
        assert_eq!((slot.len(), &slot[0][..]), (2, &[1][..]));
        slot.remove(0);
    })
}

/// Treasury, reserves and the reward accounts' balances (sorted) in a `NewEpochState`.
fn pots(nes: &[u8]) -> (u64, u64, Vec<u64>) {
    let coin = |path: &[usize]| Decoder::new(at(nes, path)).u64().unwrap();
    let mut accounts = Decoder::new(at(nes, &[3, 1, 0, 2, 0]));
    let mut balances = Vec::new();
    for _ in 0..accounts.map().unwrap().unwrap() {
        accounts.skip().unwrap();
        let start = accounts.position();
        accounts.skip().unwrap();
        let account = &accounts.input()[start..accounts.position()];
        balances.push(Decoder::new(at(account, &[0])).u64().unwrap());
    }
    balances.sort_unstable();
    (coin(&[3, 0, 0]), coin(&[3, 0, 1]), balances)
}

/// A ledger imported before, during or after the computation of the epoch's reward update
/// takes the chain's blocks to the states cardano-node 11.2.4 itself had there, over two epoch
/// boundaries: the same rewards, treasury, reserves and stake snapshots, and every other byte.
///
/// Every one of these states is also that of a ledger which computes the whole reward update at
/// the boundary, as if the snapshot had none: taking the snapshot's over changes what a query
/// reports before the boundary, and nothing that is paid. The one exception are the values of
/// the pools' likelihoods ([`take_likelihoods_from`]). The chain has no transactions, so its fee
/// pot is 0 throughout.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_imported_ledger_goes_on_as_cardano_node_does() {
    let blocks = chain();
    let within = REAL.map(|(slot, _, state, ..)| (slot, state));
    for snapshot in REAL {
        let (from, _, state, ..) = snapshot;
        let dir = real_snapshot(snapshot);
        let mut before = pots(new_epoch_state(state));
        for (to, later) in within.into_iter().chain(LATER) {
            if to <= from {
                continue;
            }
            let mut ledger = import(dir.path()).unwrap();
            let mut without = import(dir.path()).unwrap();
            forget_reward_update(&mut without);
            for block in &blocks {
                if (from + 1..=to).contains(&block.slot().0) {
                    for ledger in [&mut ledger, &mut without] {
                        ledger
                            .apply_block(block, dugite_ledger::BlockValidationMode::ApplyOnly)
                            .unwrap();
                    }
                }
            }
            let what = format!("from slot {from} to slot {to}");
            assert_eq!(ledger.tip.point.slot().unwrap().0, to, "{what}");
            assert_eq!(ledger.blocks_after_voting, after_voting(to), "{what}");

            let want = new_epoch_state(later);
            let (treasury, reserves, rewards) = pots(want);
            assert_eq!(ledger.epochs.treasury.0, treasury, "{what}");
            assert_eq!(ledger.epochs.reserves.0, reserves, "{what}");
            let mut balances: Vec<u64> =
                ledger.certs.reward_accounts.values().map(|c| c.0).collect();
            balances.sort_unstable();
            assert_eq!(balances, rewards, "{what}");
            // Each boundary did pay something, or the comparison would show nothing.
            if [1210, 1420].contains(&to) {
                assert!(treasury > before.0 && reserves < before.1, "{what}");
                assert!(
                    rewards.iter().sum::<u64>() > before.2.iter().sum::<u64>(),
                    "{what}"
                );
            }
            before = (treasury, reserves, rewards);

            // What the last boundary paid, left over and added to the pots.
            take_likelihoods_from(&ledger, &mut without);
            assert_eq!(
                ledger.epochs.last_applied_rupd, without.epochs.last_applied_rupd,
                "{what}"
            );
            let reply = ask(ledger, DEBUG_NEW_EPOCH_STATE).await;
            assert_same(&what, &reply, &as_cardano_node_12(want, to));
            if to > 1200 {
                assert_eq!(ask(without, DEBUG_NEW_EPOCH_STATE).await, reply, "{what}");
            }
        }
    }
}

/// The blocks of the devnet.
fn chain() -> Vec<dugite_primitives::block::Block> {
    let mut blocks = Vec::new();
    let mut d = Decoder::new(BLOCKS);
    while d.position() < BLOCKS.len() {
        let start = d.position();
        d.skip().unwrap();
        blocks.push(dugite_serialization::decode_block(&BLOCKS[start..d.position()]).unwrap());
    }
    assert_eq!(blocks.len(), 202);
    blocks
}

/// Give `other` the values of `ledger`'s likelihoods, for the same pools. They are 32-bit
/// floats whose last bit depends on the machine: `ledger` has those of the machine that made the
/// snapshot, and a ledger that computed them itself has those of this one. The pools and the
/// reward pots must be equal without this.
fn take_likelihoods_from(ledger: &LedgerState, other: &mut LedgerState) {
    let copy = |from: &NonMyopic, to: &mut NonMyopic| {
        assert_eq!(from.reward_pot, to.reward_pot);
        assert_eq!(from.likelihoods.len(), to.likelihoods.len());
        for (pool, weights) in &mut to.likelihoods {
            *weights = from.likelihoods[pool].clone();
        }
    };
    let (from, to) = (&ledger.epochs, &mut other.epochs);
    copy(&from.non_myopic, &mut to.non_myopic);
    if let (Some(from), Some(to)) = (&from.last_applied_rupd, &mut to.last_applied_rupd) {
        copy(&from.non_myopic, &mut to.non_myopic);
    }
    // An update of the next epoch still has the record it started from.
    if ledger.epoch.0 > 5 {
        if let (Some(from), Some(to)) = (&from.rupd_snapshot, &mut to.rupd_snapshot) {
            copy(
                &from.snapshot().non_myopic,
                &mut to.snapshot_mut().non_myopic,
            );
        }
    }
}

/// Leave the reward update to the boundary, which then computes all of it.
fn forget_reward_update(ledger: &mut LedgerState) {
    ledger.epochs.rupd_monetary = None;
    ledger.epochs.rupd_snapshot = None;
    ledger.epochs.rupd_fold = Default::default();
    ledger.epochs.rupd_pulses = 0;
}

/// A pulser that has done every credential is not yet `Complete`: the next block makes it so
/// (`pulseStep`). cardano-node's state at slot 1290 is such a one. The chain has no
/// transactions, so the tables of slot 1167 are those of slot 1290 too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reward_update_with_nothing_left_to_do_is_imported() {
    let (slot, state) = LATER[1];
    assert_eq!(slot, 1290);
    let dir = tempfile::tempdir().unwrap();
    write_snapshot(dir.path(), state, REAL[2].3);
    let ledger = import(dir.path()).unwrap();
    assert_eq!(ledger.tip.point.slot().unwrap().0, slot);
    let reply = ask(ledger, DEBUG_NEW_EPOCH_STATE).await;
    let want = as_cardano_node_12(new_epoch_state(state), slot);
    assert_same("slot 1290", &reply, &want);
}

/// A rollback to the imported block brings the reward update back to where it stood there. No
/// rollback goes further back: the imported state is the oldest one there is. The rollback is
/// one of k blocks, the longest that a node does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rollback_to_the_import_restores_its_reward_update() {
    let dir = real_snapshot(REAL[1]);
    let mut ledger = import(dir.path()).unwrap();
    let imported = ledger.tip.point.clone();
    let k = ledger.security_param;
    let mut seq =
        dugite_ledger::ledger_seq::LedgerSeq::with_defaults(ledger.clone_without_utxos(), k);
    let mut d = Decoder::new(BLOCKS);
    while (seq.len() as u64) < k {
        let start = d.position();
        d.skip().unwrap();
        let block = dugite_serialization::decode_block(&BLOCKS[start..d.position()]).unwrap();
        if block.slot().0 <= 1084 {
            continue;
        }
        let delta = ledger
            .apply_block_with_delta(&block, dugite_ledger::BlockValidationMode::ApplyOnly)
            .unwrap();
        seq.push(delta);
    }
    let nes = as_cardano_node_12(new_epoch_state(REAL[1].2), 1084);
    let nes_ru = |reply: &[u8]| at(reply, &[5]).to_vec();
    let reply = ask(ledger.clone_without_utxos(), DEBUG_NEW_EPOCH_STATE).await;
    assert_ne!(nes_ru(&reply), nes_ru(&nes), "control: it went on");

    let older = dugite_primitives::block::Point::Specific(
        dugite_primitives::time::SlotNo(1030),
        Hash32::from_bytes([1; 32]),
    );
    assert_eq!(ledger.rollback_via_seq(&mut seq, &older), None);
    assert_eq!(ledger.rollback_via_seq(&mut seq, &imported), Some(10));
    assert_eq!(ledger.tip.point, imported);
    let reply = ask(ledger, DEBUG_NEW_EPOCH_STATE).await;
    assert_same("back at slot 1084", &reply, &nes);
}

/// The ledger of `snapshot`, decoded, and changed by `change` before its reward update is taken
/// over.
fn take_over(
    snapshot: Snapshot,
    change: impl FnOnce(&mut HaskellLedgerState),
) -> (LedgerState, Result<(), String>) {
    let mut hs = dugite_serialization::haskell_snapshot::decode_state_file(snapshot.2).unwrap();
    change(&mut hs);
    let triggers = super::era_tag_tests::triggers_up_to(dugite_primitives::era::Era::Conway);
    let (_, params, config) = configuration(triggers);
    let mut ledger =
        Node::ledger_state_from_decoded_haskell_snapshot(&hs, &params, &config).unwrap();
    let done = ledger.import_reward_update(hs.new_epoch_state.reward_update.as_ref());
    (ledger, done)
}

/// The last block's slot decides whether there is a reward update: none up to slot 1080, which
/// is the first slot of epoch 5 plus 4k/f, and always one after it.
#[test]
fn the_slot_of_the_last_block_decides_whether_there_is_a_reward_update() {
    let tip = |slot| {
        move |hs: &mut HaskellLedgerState| hs.tip_slot = dugite_primitives::time::SlotNo(slot)
    };
    // REAL[0] has none, REAL[1] has one.
    for (slot, due) in [(1000, false), (1080, false), (1081, true), (1199, true)] {
        let (_, none) = take_over(REAL[0], tip(slot));
        assert_eq!(none.is_err(), due, "slot {slot}: {none:?}");
        let (_, one) = take_over(REAL[1], tip(slot));
        assert_eq!(one.is_err(), !due, "slot {slot}: {one:?}");
    }
}

#[test]
fn a_missing_reward_update_is_refused_with_field_and_slots() {
    let (_, done) = take_over(REAL[1], |hs| hs.new_epoch_state.reward_update = None);
    assert_eq!(
        done.unwrap_err(),
        "NewEpochState.nesRu (reward update): expected one, as the last block is at slot 1084, \
         after slot 1080; found none"
    );
}

#[test]
fn a_reward_update_before_its_time_is_refused_with_field_and_slots() {
    let (_, done) = take_over(REAL[0], |hs| {
        hs.new_epoch_state.reward_update = Some(HaskellRewardUpdate::Complete {
            fees: 0,
            delta_treasury: 0,
            delta_reserves: 0,
            rewards: Vec::new(),
            non_myopic: Default::default(),
        })
    });
    assert_eq!(
        done.unwrap_err(),
        "NewEpochState.nesRu (reward update): expected none, as the last block is at slot 1030, \
         not after slot 1080; found one"
    );
}

/// An update that was computed from another state is refused. The error says `why` and what to
/// do.
fn assert_refused(snapshot: Snapshot, why: &str, change: impl FnOnce(&mut HaskellRewardUpdate)) {
    let (_, done) = take_over(snapshot, |hs| {
        change(hs.new_epoch_state.reward_update.as_mut().unwrap())
    });
    let error = done.unwrap_err();
    let start = format!("NewEpochState.nesRu (reward update): {why}");
    assert!(error.starts_with(&start), "{error}");
    assert!(error.contains("Import another Mithril snapshot"), "{error}");
}

/// The node's import ends with that error, and there is no ledger snapshot to start from. The
/// fee pot in the update is 1 instead of 0, and the checksum is right.
#[test]
fn a_snapshot_with_a_reward_update_of_another_state_is_not_imported() {
    let (_, _, state, tables, _) = REAL[2];
    let fees = at(new_epoch_state(state), &[4, 0, 1, 3]);
    assert_eq!(fees, [0]);
    let offset = fees.as_ptr() as usize - state.as_ptr() as usize;
    let mut changed = state.to_vec();
    changed[offset] = 1;
    let dir = tempfile::tempdir().unwrap();
    write_snapshot(dir.path(), &changed, tables);
    let error = import(dir.path()).expect_err("refused");
    assert_eq!(
        format!("{error:#}"),
        "The reward update in the ledger state cannot be taken over: NewEpochState.nesRu (reward \
         update): fees: expected 0, found 1. It does not follow from the rest of the state. The \
         state can be valid, if the first block of its epoch came after slot 1080, but dugite \
         cannot continue it. Import another Mithril snapshot. One from the next epoch does not \
         have this reward update"
    );
    assert!(!dir.path().join("ledger-snapshot.bin").exists());
}

#[test]
fn a_reward_update_from_another_fee_pot_is_refused() {
    for snapshot in [REAL[1], REAL[2]] {
        assert_refused(
            snapshot,
            "fees: expected 0, found 1",
            |update| match update {
                HaskellRewardUpdate::Pulsing { fees, .. }
                | HaskellRewardUpdate::Complete { fees, .. } => *fees += 1,
            },
        );
    }
}

#[test]
fn a_running_update_with_another_expansion_is_refused() {
    assert_refused(REAL[1], "rewDeltaR1: expected ", |update| match update {
        HaskellRewardUpdate::Pulsing { delta_r1, .. } => *delta_r1 += 1,
        HaskellRewardUpdate::Complete { .. } => unreachable!(),
    });
}

#[test]
fn a_running_update_with_another_treasury_share_is_refused() {
    assert_refused(REAL[1], "rewDeltaT1: expected ", |update| match update {
        HaskellRewardUpdate::Pulsing { delta_t1, .. } => *delta_t1 += 1,
        HaskellRewardUpdate::Complete { .. } => unreachable!(),
    });
}

#[test]
fn a_running_update_from_another_total_stake_is_refused() {
    assert_refused(REAL[1], "fvTotalStake: expected ", |update| match update {
        HaskellRewardUpdate::Pulsing { total_stake, .. } => *total_stake += 1,
        HaskellRewardUpdate::Complete { .. } => unreachable!(),
    });
}

#[test]
fn a_running_update_with_another_pulse_size_is_refused() {
    assert_refused(
        REAL[1],
        "pulse size: expected 1, found 2",
        |update| match update {
            HaskellRewardUpdate::Pulsing { pulse_size, .. } => *pulse_size += 1,
            HaskellRewardUpdate::Complete { .. } => unreachable!(),
        },
    );
}

/// The go snapshot has four credentials with stake.
#[test]
fn a_running_update_over_more_credentials_is_refused() {
    assert_refused(
        REAL[1],
        "balance: expected 4 credentials less a multiple of 1, found 5",
        |update| match update {
            HaskellRewardUpdate::Pulsing { remaining, .. } => *remaining = 5,
            HaskellRewardUpdate::Complete { .. } => unreachable!(),
        },
    );
}

#[test]
fn a_running_update_with_the_likelihoods_of_other_pools_is_refused() {
    assert_refused(REAL[1], "rewLikelihoods: expected the 2 pools of the go snapshot, found 2 pools, 1 of them not in it", |update| match update {
        HaskellRewardUpdate::Pulsing { likelihoods, .. } => rename_a_pool(likelihoods),
        HaskellRewardUpdate::Complete { .. } => unreachable!(),
    });
}

#[test]
fn a_finished_update_with_another_treasury_share_is_refused() {
    assert_refused(
        REAL[2],
        "deltaT: expected 2047663827153, found 2047663827154",
        |update| match update {
            HaskellRewardUpdate::Complete { delta_treasury, .. } => *delta_treasury += 1,
            HaskellRewardUpdate::Pulsing { .. } => unreachable!(),
        },
    );
}

#[test]
fn a_finished_update_with_another_reserves_share_is_refused() {
    assert_refused(
        REAL[2],
        "deltaR: expected 6770824707091, found 6770824707092",
        |update| match update {
            HaskellRewardUpdate::Complete { delta_reserves, .. } => *delta_reserves += 1,
            HaskellRewardUpdate::Pulsing { .. } => unreachable!(),
        },
    );
}

#[test]
fn a_finished_update_with_another_reward_pot_is_refused() {
    assert_refused(
        REAL[2],
        "rewardPotNM: expected 8190655308614, found 8190655308615",
        |update| match update {
            HaskellRewardUpdate::Complete { non_myopic, .. } => non_myopic.reward_pot += 1,
            HaskellRewardUpdate::Pulsing { .. } => unreachable!(),
        },
    );
}

#[test]
fn a_finished_update_with_another_reward_is_refused() {
    assert_refused(REAL[2], "rs of credential 0:", |update| match update {
        HaskellRewardUpdate::Complete { rewards, .. } => rewards[0].1[0].2 += 1,
        HaskellRewardUpdate::Pulsing { .. } => unreachable!(),
    });
}

#[test]
fn a_finished_update_without_a_credential_is_refused() {
    assert_refused(
        REAL[2],
        "rs: expected 6 credentials, found 5",
        |update| match update {
            HaskellRewardUpdate::Complete { rewards, .. } => assert!(rewards.pop().is_some()),
            HaskellRewardUpdate::Pulsing { .. } => unreachable!(),
        },
    );
}

#[test]
fn a_finished_update_with_the_likelihoods_of_other_pools_is_refused() {
    assert_refused(REAL[2], "likelihoodsNM: expected the 2 pools of the go snapshot, found 2 pools, 1 of them not in it", |update| match update {
        HaskellRewardUpdate::Complete { non_myopic, .. } => {
            rename_a_pool(&mut non_myopic.likelihoods)
        }
        HaskellRewardUpdate::Pulsing { .. } => unreachable!(),
    });
}

type Likelihoods = std::collections::HashMap<Hash28, Vec<f32>>;

fn rename_a_pool(likelihoods: &mut Likelihoods) {
    let pool = *likelihoods.keys().next().unwrap();
    let weights = likelihoods.remove(&pool).unwrap();
    likelihoods.insert(Hash28::from_bytes([0xEE; 28]), weights);
}

/// The likelihoods are 32-bit floats from the C library, and the machine that made a snapshot
/// can have another last bit than this one. cardano-node goes on with those of the snapshot,
/// so dugite does too: in the reply, after a restart, and in the next epoch. The change here is
/// larger than a bit, so that no rounding hides it. Nothing else changes with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_likelihoods_of_the_snapshot_reach_the_next_epoch() {
    for (snapshot, finished) in [(REAL[1], false), (REAL[2], true)] {
        let what = format!("slot {}", snapshot.0);
        let mut changed_weights = Vec::new();
        let mut changed_update = None;
        let (changed, done) = take_over(snapshot, |hs| {
            let update = hs.new_epoch_state.reward_update.as_mut().unwrap();
            let likelihoods = match update {
                HaskellRewardUpdate::Pulsing { likelihoods, .. } => likelihoods,
                HaskellRewardUpdate::Complete { non_myopic, .. } => &mut non_myopic.likelihoods,
            };
            let weights = likelihoods.values_mut().next().unwrap();
            weights[50] += 0.5;
            changed_weights = weights.clone();
            changed_update = Some(update.clone());
        });
        assert_eq!(done, Ok(()));
        let (unchanged, done) = take_over(snapshot, |_| ());
        assert_eq!(done, Ok(()));

        // The record of the next epoch, by `updateNonMyopic` where it is still to come.
        let expected = match changed_update.unwrap() {
            HaskellRewardUpdate::Complete { non_myopic, .. } => {
                assert!(finished, "{what}");
                NonMyopic::from_haskell_snapshot(&non_myopic)
            }
            HaskellRewardUpdate::Pulsing { likelihoods, .. } => {
                assert!(!finished, "{what}");
                let new = likelihoods.into_iter().map(|(p, l)| (p, Likelihood(l)));
                let pot = changed.epochs.rupd_monetary.unwrap().r;
                let old = &changed.epochs.non_myopic;
                old.update(Lovelace(pot), new.collect())
            }
        };

        // A list of more than 23 elements has no length in front.
        let mut bytes = vec![0x9f];
        for weight in &changed_weights {
            bytes.push(0xfa);
            bytes.extend(weight.to_be_bytes());
        }
        bytes.push(0xff);
        let mut of_epoch_6 = Vec::new();
        for (ledger, is_changed) in [(changed, true), (unchanged, false)] {
            let reply = ask(ledger.clone_without_utxos(), DEBUG_NEW_EPOCH_STATE).await;
            let nes_ru = at(&reply, &[5]);
            let shown = nes_ru.windows(bytes.len()).any(|w| w == bytes);
            assert_eq!(shown, is_changed, "{what}");

            let triggers =
                super::era_tag_tests::triggers_up_to(dugite_primitives::era::Era::Conway);
            let mut ledger = restarted(ledger, triggers);
            for block in chain() {
                if (snapshot.0 + 1..=1210).contains(&block.slot().0) {
                    ledger
                        .apply_block(&block, dugite_ledger::BlockValidationMode::ApplyOnly)
                        .unwrap();
                }
            }
            assert_eq!(ledger.epoch.0, 6, "{what}");
            assert_eq!(ledger.epochs.non_myopic == expected, is_changed, "{what}");
            of_epoch_6.push(ledger);
        }
        let [changed, unchanged] = &mut of_epoch_6[..] else {
            unreachable!()
        };
        take_likelihoods_from(changed, unchanged);
        assert_eq!(
            changed.epochs.last_applied_rupd, unchanged.epochs.last_applied_rupd,
            "{what}"
        );
        assert_eq!(pots_of(changed), pots_of(unchanged), "{what}");
    }
}

fn pots_of(ledger: &LedgerState) -> (u64, u64, Vec<(Hash32, u64)>) {
    let accounts = ledger.certs.reward_accounts.iter();
    let mut accounts: Vec<_> = accounts.map(|(k, v)| (*k, v.0)).collect();
    accounts.sort_unstable();
    (ledger.epochs.treasury.0, ledger.epochs.reserves.0, accounts)
}

/// The reply has the accounts registered when the computation started, not those of the
/// snapshot. They do not change the rewards: up to protocol version 6 they would, and an import
/// is always above it, as the decoder takes only states of the Conway era.
#[test]
fn an_imported_reward_update_keeps_the_accounts_of_its_start() {
    let mut started_with = 0;
    let (ledger, done) = take_over(REAL[1], |hs| {
        let update = hs.new_epoch_state.reward_update.as_mut().unwrap();
        let HaskellRewardUpdate::Pulsing { accounts, .. } = update else {
            panic!("the update at slot 1084 is not Pulsing")
        };
        accounts.pop();
        started_with = accounts.len();
    });
    assert_eq!(done, Ok(()));
    assert_eq!((started_with, ledger.certs.reward_accounts.len()), (3, 4));
    let pulser = ledger.epochs.rupd_snapshot.as_ref().unwrap();
    let accounts = pulser.snapshot().free_vars.addrs_rew.as_ref().unwrap();
    assert_eq!(accounts.len(), started_with);
}

/// A pulse takes the same number of credentials every time, so an update between two pulses is
/// not one of this state. With `k` 0 one pulse takes all four, and three cannot be done.
#[test]
fn a_reward_update_between_two_pulses_is_refused() {
    let mut imported = None;
    let (mut ledger, done) = take_over(REAL[1], |hs| {
        imported = hs.new_epoch_state.reward_update.clone()
    });
    assert_eq!(done, Ok(()));
    let mut update = imported.unwrap();
    let HaskellRewardUpdate::Pulsing {
        pulse_size,
        remaining,
        ..
    } = &mut update
    else {
        panic!("the update at slot 1084 is not Pulsing")
    };
    assert_eq!((*pulse_size, *remaining), (1, 1));
    *pulse_size = 4;
    ledger.security_param = 0;
    for (left, taken_over) in [(1, false), (4, true), (0, true)] {
        let HaskellRewardUpdate::Pulsing { remaining, .. } = &mut update else {
            unreachable!()
        };
        *remaining = left;
        forget_reward_update(&mut ledger);
        let done = ledger.import_reward_update(Some(&update));
        assert_eq!(done.is_ok(), taken_over, "{left} left: {done:?}");
        if let Err(error) = done {
            let why = "balance: expected 4 credentials less a multiple of 4, found 1";
            assert!(error.contains(why), "{error}");
            continue;
        }
        assert_eq!(
            ledger.epochs.rupd_pulses,
            u64::from(left == 0),
            "{left} left"
        );
    }
}

/// Compare the reply for a snapshot from `state_file` and `tables_file`. dugite computes
/// `utxosInstantStake` from the UTxOs, and here these are of another chain than the recorded
/// state. So that one map has to be the stake of the 400 outputs, and the rest the recording.
fn assert_recorded_state_with_the_stake_of_the_tables(ledger: LedgerState, reply: &[u8]) {
    assert_state_with_the_stake_of_the_tables(ledger, reply, NEW_EPOCH_STATE);
}

fn assert_state_with_the_stake_of_the_tables(ledger: LedgerState, reply: &[u8], state: &[u8]) {
    let mut stake = std::collections::BTreeMap::new();
    for (_, output) in ledger.utxo.utxo_set.iter() {
        let address = output.address.to_bytes();
        // The base addresses: types 0 to 3, where bit 5 marks a stake script. The credentials
        // are in Haskell's order, scripts first.
        if address[0] >> 4 < 4 {
            let is_script = address[0] & 0x20 != 0;
            let key = (!is_script, address[29..57].to_vec());
            *stake.entry(key).or_insert(0) += output.value.coin.0;
        }
    }
    let mut d = Decoder::new(at(reply, &[4, 1, 1, 4]));
    let length = d.map().unwrap();
    let mut got = Vec::new();
    while length.map_or_else(
        || d.datatype().unwrap() != minicbor::data::Type::Break,
        |n| (got.len() as u64) < n,
    ) {
        assert_eq!(d.array().unwrap(), Some(2));
        let is_key = d.u8().unwrap() == 0;
        got.push(((is_key, d.bytes().unwrap().to_vec()), d.u64().unwrap()));
    }
    assert!(stake.len() > 10);
    assert_eq!(got, stake.into_iter().collect::<Vec<_>>());

    let slot = ledger.tip.point.slot().unwrap().0;
    let differences = differences(reply, &as_cardano_node_12(state, slot));
    assert_eq!(differences.len(), 1, "{}", differences.join("\n"));
    assert!(differences[0].starts_with("/4/1/1/4: "), "{differences:?}");
}

/// A snapshot with cardano-node 11.2.2's `NewEpochState` is imported whole: dugite then gives
/// cardano-node 12.0.1's reply to `query ledger-state`, and holds every UTxO of `tables`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_snapshot_with_a_recorded_ledger_state_is_imported_whole() {
    let dir = tempfile::tempdir().unwrap();
    let (tables, entries) = tables_file();
    assert_eq!(entries, 400);
    write_snapshot(dir.path(), &state_file(Some(&NO_PERAS)), &tables);
    let ledger = import(dir.path()).unwrap();

    assert_eq!(ledger.tip.point.slot().unwrap().0, TIP_SLOT);
    assert_eq!(ledger.tip.point.hash().unwrap().as_bytes(), &TIP_HASH);
    assert_eq!(ledger.tip.block_number.0, TIP_BLOCK);
    assert_eq!(ledger.utxo.utxo_set.len(), entries);

    let reply = ask(ledger, DEBUG_NEW_EPOCH_STATE).await;
    let ledger = import(dir.path()).unwrap();
    assert_recorded_state_with_the_stake_of_the_tables(ledger, &reply);
}

/// cardano-node 11.1 writes no Peras state, and such a snapshot is imported to the same ledger.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_snapshot_without_a_peras_state_is_imported() {
    let dir = tempfile::tempdir().unwrap();
    write_snapshot(dir.path(), &state_file(None), &tables_file().0);
    let reply = ask(import(dir.path()).unwrap(), DEBUG_NEW_EPOCH_STATE).await;
    let ledger = import(dir.path()).unwrap();
    assert_recorded_state_with_the_stake_of_the_tables(ledger, &reply);
}

/// A list (major type 4) or a map (5) as cardano-ledger writes it: definite up to 23 elements,
/// indefinite above (`variableListLenEncoding` and `variableMapLenEncoding`,
/// cardano-ledger-binary `Encoding/Encoder.hs` L431-467, rev 8af7a3a915).
fn collection(major: u8, elements: &[Vec<u8>]) -> Vec<u8> {
    let all = elements.concat();
    if elements.len() <= 23 {
        [&[(major << 5) | elements.len() as u8][..], &all].concat()
    } else {
        [&[(major << 5) | 31][..], &all, &[0xff]].concat()
    }
}

/// The recorded `NewEpochState` with `n` committee members and `n` proposals, of which the
/// first has `n` votes of each kind. The members and the proposals are also in the pulser, and
/// the deposits of the proposals in `utxosDeposited`.
/// `voter` gives the number of the `i`-th voter.
fn new_epoch_state_with(n: usize, voter: impl Fn(usize) -> usize) -> Vec<u8> {
    let hash = |kind: u8, i: usize| {
        let mut bytes = [kind; 28];
        bytes[..2].copy_from_slice(&(i as u16).to_be_bytes());
        bytes
    };
    // Haskell's order: scripts first.
    let credential = |kind, i: usize| {
        let is_script = u8::from(i < n / 3);
        [&[0x82, is_script, 0x58, 0x1c][..], &hash(kind, i)].concat()
    };
    let votes = |kind| {
        let vote = |i| [credential(kind, voter(i)), vec![(i % 3) as u8]].concat();
        collection(5, &(0..n).map(vote).collect::<Vec<_>>())
    };
    let pool_vote = |i| [&[0x58, 0x1c][..], &hash(3, voter(i)), &[(i % 3) as u8]].concat();
    let pool_votes = collection(5, &(0..n).map(pool_vote).collect::<Vec<_>>());
    let proposal = |i: usize| {
        let votes = if i == 0 {
            [votes(1), votes(2), pool_votes.clone()].concat()
        } else {
            vec![0xa0; 3]
        };
        let mut id = [0x44; 32];
        id[..2].copy_from_slice(&(i as u16).to_be_bytes());
        [
            &[0x87, 0x82, 0x58, 0x20][..],
            &id,
            &[0],
            &votes,
            // An `InfoAction` with a deposit of 1 lovelace.
            &[0x84, 1, 0x58, 0x1d, 0xe0],
            &[0x77; 28],
            &[0x81, 6, 0x82, 0x61, b'x', 0x58, 0x20],
            &[0x55; 32],
            // From epoch 3 to 10.
            &[3, 10],
        ]
        .concat()
    };
    let proposals = collection(4, &(0..n).map(proposal).collect::<Vec<_>>());
    let member = |i| [credential(4, i), vec![20]].concat();
    let members = collection(5, &(0..n).map(member).collect::<Vec<_>>());
    let committee = [&[0x81, 0x82][..], &members, &[0xd8, 0x1e, 0x82, 2, 3]].concat();

    // `utxosDeposited` is the sum of all deposits, of proposals too (`obligationGovState`,
    // cardano-ledger 8af7a3a915 `Conway/Governance.hs` L418-424). dugite keeps the deposits and
    // no sum, and answers with theirs.
    let recorded_deposits = [0x1a, 0x20, 0x2f, 0xbf, 0x00];
    let sum = 0x202f_bf00 + u32::try_from(n).unwrap();
    let deposits = [&[0x1a][..], &sum.to_be_bytes()].concat();

    // The recording has no proposal and an empty committee.
    let no_members = [0x81, 0x82, 0xa0, 0xd8, 0x1e, 0x82, 0, 1];
    let mut out = Vec::new();
    let mut from = 0;
    for (path, recorded, new) in [
        (&[1][..], &recorded_deposits[..], &deposits),
        (&[3, 0, 1][..], &[0x80][..], &proposals),
        (&[3, 1][..], &no_members[..], &committee),
        (&[3, 6, 0, 0][..], &[0x80][..], &proposals),
        (&[3, 6, 1, 0, 0][..], &no_members[..], &committee),
    ] {
        // In the `UTxOState`.
        let old = at(NEW_EPOCH_STATE, &[&[3, 1, 1][..], path].concat());
        assert_eq!(old, recorded, "{path:?}");
        let start = old.as_ptr() as usize - NEW_EPOCH_STATE.as_ptr() as usize;
        out.extend_from_slice(&NEW_EPOCH_STATE[from..start]);
        out.extend_from_slice(new);
        from = start + old.len();
    }
    out.extend_from_slice(&NEW_EPOCH_STATE[from..]);
    out
}

/// A state with more than 23 votes, proposals or committee members, where cardano-ledger writes
/// indefinite maps and lists, is imported whole: dugite's reply to `query ledger-state` has
/// every one of them, in the same bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_state_with_any_number_of_votes_and_members_is_imported_whole() {
    let tables = tables_file().0;
    for n in [23, 24, 300] {
        let state = new_epoch_state_with(n, |i| i);
        let dir = tempfile::tempdir().unwrap();
        write_snapshot(
            dir.path(),
            &state_file_of(&state, Some(&NO_PERAS), &AT_GENESIS),
            &tables,
        );
        let reply = ask(import(dir.path()).unwrap(), DEBUG_NEW_EPOCH_STATE).await;
        let ledger = import(dir.path()).unwrap();
        assert_state_with_the_stake_of_the_tables(ledger, &reply, &state);
    }
}

/// A state in which one voter has two votes on a proposal is refused, as cardano-node refuses it.
#[test]
fn a_state_with_a_repeated_voter_is_refused() {
    let tables = tables_file().0;
    for n in [23, 24] {
        let state = new_epoch_state_with(n, |i| i.min(n - 2));
        let dir = tempfile::tempdir().unwrap();
        write_snapshot(
            dir.path(),
            &state_file_of(&state, Some(&NO_PERAS), &AT_GENESIS),
            &tables,
        );
        let error = format!("{:#}", import(dir.path()).err().unwrap());
        assert!(error.contains("different keys"), "{n}: {error}");
    }
}

/// The imported outputs are the ones Koios shows for preview (looked up on 2026-12-23), one
/// for each of the forms in the recording: address and coin, compact base address, inline
/// datum, and native token with reference script.
#[test]
fn the_imported_outputs_are_the_ones_on_the_chain() {
    let dir = tempfile::tempdir().unwrap();
    write_snapshot(dir.path(), &state_file(Some(&NO_PERAS)), &tables_file().0);
    let ledger = import(dir.path()).unwrap();
    let output = |tx: &str, index: u32| {
        let input = TransactionInput {
            transaction_id: Hash32::from_hex(tx).unwrap(),
            index,
        };
        let output = ledger.utxo.utxo_set.lookup(&input);
        output.unwrap_or_else(|| panic!("{tx}#{index} is not in the ledger"))
    };
    let address =
        |o: &dugite_primitives::transaction::TransactionOutput| hex::encode(o.address.to_bytes());
    let datum = |o: &dugite_primitives::transaction::TransactionOutput| match &o.datum {
        OutputDatum::InlineDatum { raw_cbor, .. } => hex::encode(raw_cbor.as_ref().unwrap()),
        other => panic!("not an inline datum: {other:?}"),
    };

    let plain = output(
        "00002435e40d68a58b5130644c845c05fa8e36e3935a905f718e6fa611f0304a",
        2,
    );
    assert_eq!(
        address(&plain),
        "60986cdecfc4f555a8605d621505a4a82c25c574f59fd0b79e2acdaf02"
    );
    assert_eq!(plain.value.coin.0, 1_814_145);
    assert!(plain.value.multi_asset.is_empty() && plain.script_ref.is_none());
    assert!(matches!(plain.datum, OutputDatum::None));

    let base = output(
        "00001a2493f77dcdc7a43e4edd491d30f02e78563f5a4c602185869421d0b5ae",
        1,
    );
    assert_eq!(
        address(&base),
        "001b9cdd4e5a6cb08501e46e10551b7a859d4a98251009bb91d69785f65691d68ad87582fc89b9ac43fd0227cfa4108efb791b9987b290a9ba"
    );
    assert_eq!(base.value.coin.0, 1_200_000);
    assert!(base.value.multi_asset.is_empty() && base.script_ref.is_none());

    let with_datum = output(
        "000751a369a7a354f16f2647bf6357b8d3ffcd698e5c47e3e9e9bc179bc20ed5",
        3,
    );
    assert_eq!(
        address(&with_datum),
        "7051936f3c98a04b6609aa9b5c832ba1182cf43a58e534fcc05db09d69"
    );
    assert_eq!(with_datum.value.coin.0, 1_077_500);
    assert_eq!(
        datum(&with_datum),
        "9fd8799f58209e55f5eecf66e909a7aa9767438afad2ec73fc3636bd50638b7b11044949592500ffd87a80ff"
    );

    let full = output(
        "0005096df9f63d6cf3cf7ec5241601594106a10189414f41956fe8b6d8a4f0d1",
        2,
    );
    assert_eq!(
        address(&full),
        "6066072393fd5fe2d85e3775dec1e1e0190ccfd46bfd9c45bd77558f46"
    );
    assert_eq!(full.value.coin.0, 24_463_560);
    let tokens: Vec<_> = full
        .value
        .multi_asset
        .iter()
        .flat_map(|(policy, names)| {
            names
                .iter()
                .map(|(name, n)| (policy.to_hex(), hex::encode(&name.0), *n))
        })
        .collect();
    assert_eq!(
        tokens,
        [(
            "feb0586fbf74f0652b59714c90418834617da4b73f46aa8568520a5a".to_string(),
            "26ca4cccf6dd50c681248e9e6e190fe2d7e3f88b570485d34f894f1b".to_string(),
            1
        )]
    );
    assert_eq!(
        datum(&full),
        "9f10583f616464725f74657374317771717034366d65617730346e613479376d393568763465307a\
         76613530643376366461666865733638797a657967307666356578ff"
    );
    let Some(ScriptRef::PlutusV2(script)) = &full.script_ref else {
        panic!("no Plutus V2 script: {:?}", full.script_ref);
    };
    assert_eq!(script.len(), 5299);
    assert_eq!(
        blake2b_224(&[&[2], script.as_slice()].concat()).to_hex(),
        "001aeb79eb9f59f6a4f6cb4bb2b97899da3db1669bd4df30d1c82c91"
    );
}

/// An import knows the hard forks its chain took before: Babbage in epoch 1 and Conway in
/// epoch 2, with Alonzo at the genesis by the configuration. It answers for every epoch as a
/// node that applied the chain's blocks does, also after a restart.
#[test]
fn an_import_knows_the_hard_forks_before_it() {
    use dugite_primitives::era::Era;
    use dugite_primitives::time::EpochNo;
    let dir = tempfile::tempdir().unwrap();
    let state = state_file_of(NEW_EPOCH_STATE, Some(&NO_PERAS), &[0, 0, 0, 0, 0, 1, 2]);
    write_snapshot(dir.path(), &state, &tables_file().0);
    let mut triggers = super::era_tag_tests::triggers_up_to(Era::Alonzo);
    triggers.extend([(Era::Babbage, 1), (Era::Conway, 2)]);
    let imported = import_with(dir.path(), triggers.clone()).unwrap();
    let crossed = [(Era::Babbage, EpochNo(1)), (Era::Conway, EpochNo(2))];
    assert_eq!(imported.era_starts, crossed);
    let eras = [
        (EpochNo(0), Era::Alonzo),
        (EpochNo(1), Era::Babbage),
        (EpochNo(2), Era::Conway),
    ];
    assert_eq!(imported.eras_of_own_epochs(), eras);
    assert_eq!(restarted(imported, triggers).eras_of_own_epochs(), eras);
}

/// The first hard fork after an import, here into Dijkstra: the imported chain's epoch 5 is
/// in Conway, and the chain's blocks from epoch 6 on are given the next era. After a restart
/// in epoch 6 a peer's chain that leaves ours in epoch 5 with fewer than k blocks after the
/// voting deadline is still held to Conway: the fork was not known at its intersection.
#[test]
fn the_first_hard_fork_after_an_import_is_judged_by_the_era_before_it() {
    use dugite_ledger::state::header_state::{AfterVoting, HeaderViews};
    use dugite_primitives::era::Era;
    use dugite_primitives::time::EpochNo;
    let triggers = || super::era_tag_tests::triggers_up_to(Era::Conway);
    let mut ledger = import(real_snapshot(REAL[0]).path()).unwrap();
    assert_eq!(ledger.epoch, EpochNo(5));
    let mut d = Decoder::new(BLOCKS);
    while d.position() < BLOCKS.len() {
        let start = d.position();
        d.skip().unwrap();
        let mut block = dugite_serialization::decode_block(&BLOCKS[start..d.position()]).unwrap();
        if block.slot().0 > 1210 {
            break;
        }
        if block.slot().0 >= 1200 {
            block.era = Era::Dijkstra;
        }
        ledger
            .apply_block(&block, dugite_ledger::BlockValidationMode::ApplyOnly)
            .unwrap();
    }
    let ledger = restarted(ledger, triggers());
    assert_eq!((ledger.epoch, ledger.era), (EpochNo(6), Era::Dijkstra));
    assert_eq!(
        ledger.eras_of_own_epochs(),
        [(EpochNo(0), Era::Conway), (EpochNo(6), Era::Dijkstra)]
    );

    let mut views = HeaderViews::default();
    views.update(&ledger, EpochNo(5));
    let k = ledger.security_param;
    for (blocks, due) in [(k - 1, Era::Conway), (k, Era::Dijkstra)] {
        let votes = AfterVoting {
            blocks,
            uncounted: None,
        };
        let era = |epoch| views.era_from(EpochNo(5), votes, k, EpochNo(epoch));
        assert_eq!(era(6), Ok(Some(due)), "{blocks} blocks");
        assert_eq!(era(5), Ok(Some(Era::Conway)), "{blocks} blocks");
    }
}

/// The bytes that are put around the recorded `NewEpochState` are the ones cardano-node 11.2.4
/// writes: with a real snapshot's values they give its `state` file.
#[test]
fn the_built_state_file_has_the_layout_of_a_real_one() {
    let built = state_file(Some(&NO_PERAS));
    for (_, _, real, ..) in REAL {
        let conway = CONWAY as usize;
        for path in [
            &[0][..],
            &[1, 0, 0],
            &[1, 0, conway, 0],
            &[1, 0, conway, 1, 0],
            &[1, 1, 1, 0],
            &[1, 1, 1, conway, 1, 0],
            &[1, 2],
        ] {
            assert_eq!(at(&built, path), at(real, path), "{path:?}");
        }
        let arrays: [&[usize]; 9] = [
            &[],
            &[1],
            &[1, 0],
            &[1, 0, conway, 1, 1],
            &[1, 0, conway, 1, 1, 0, 0],
            &[1, 1],
            &[1, 1, 0, 0, 1],
            &[1, 1, 1],
            &[1, 1, 1, conway, 1, 1],
        ];
        for path in arrays {
            assert_eq!(at(&built, path)[0], at(real, path)[0], "{path:?}");
        }
    }
}

/// `state` and `tables` are read only after their checksum matched `meta`.
#[test]
fn a_changed_byte_in_the_state_or_the_tables_is_refused() {
    for file in ["state", "tables"] {
        let dir = real_snapshot(REAL[0]);
        let path = dir.path().join(file);
        let mut bytes = std::fs::read(&path).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 1;
        std::fs::write(&path, bytes).unwrap();
        let error = import(dir.path()).expect_err("refused").to_string();
        assert!(error.contains("checksum mismatch"), "{file}: {error}");
    }
}

/// Every ledger that a node can start from has the count of the blocks after the voting
/// deadline: from genesis, from its own snapshot, and from cardano-node's. A ledger without
/// it, after the deadline, makes the headers past the next hard fork wait for a count in
/// the store, and a store that cannot give it would hold them up for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_ledger_a_node_starts_from_has_the_count_after_the_voting_deadline() {
    let known = |what: &str, ledger: &dugite_ledger::LedgerState| {
        assert!(ledger.blocks_after_voting.is_some(), "{what}");
        let history = ledger.header_history();
        let votes = history.current().mark().after_voting;
        assert_eq!(votes.uncounted, None, "{what}");
    };
    let genesis = super::era_tag_tests::Harness::new(9).await;
    known("genesis", &*genesis.node.ledger_state.read().await);
    for snapshot in REAL {
        let what = format!("slot {}", snapshot.0);
        let dir = real_snapshot(snapshot);
        let imported = import(dir.path()).unwrap();
        known(&format!("the import, {what}"), &imported);
        let path = dir.path().join("own");
        imported.save_snapshot(&path).unwrap();
        let own = dugite_ledger::LedgerState::load_snapshot(&path).unwrap();
        known(&format!("our snapshot, {what}"), &own);
    }
}

/// A rollback over more than k blocks is refused and changes nothing. The [`LedgerSeq`] no
/// longer has the block then. If it were longer than the UTxO diffs, those would be too few.
///
/// [`LedgerSeq`]: dugite_ledger::ledger_seq::LedgerSeq
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rollback_over_more_than_k_blocks_changes_nothing() {
    for longer in [0, 1] {
        let dir = real_snapshot(REAL[1]);
        let mut ledger = import(dir.path()).unwrap();
        let imported = ledger.tip.point.clone();
        let k = ledger.security_param;
        let mut seq = dugite_ledger::ledger_seq::LedgerSeq::with_defaults(
            ledger.clone_without_utxos(),
            k + longer,
        );
        let after = chain().into_iter().filter(|b| b.slot().0 > 1084);
        for block in after.take(k as usize + 1) {
            let delta = ledger
                .apply_block_with_delta(&block, dugite_ledger::BlockValidationMode::ApplyOnly)
                .unwrap();
            seq.push(delta);
        }
        let found = (longer == 1).then_some(k as usize + 1);
        assert_eq!(seq.find_rollback_n(&imported), found, "control");
        let state = |ledger: &LedgerState, seq: &dugite_ledger::ledger_seq::LedgerSeq| {
            let tip = ledger.tip.point.clone();
            (tip, ledger.utxo.diff_seq.len(), seq.len())
        };
        let before = state(&ledger, &seq);
        let reply = ask(ledger.clone_without_utxos(), DEBUG_NEW_EPOCH_STATE).await;

        assert_eq!(ledger.rollback_via_seq(&mut seq, &imported), None);
        assert_eq!(state(&ledger, &seq), before);
        let now = ask(ledger, DEBUG_NEW_EPOCH_STATE).await;
        assert_same("after the refused rollback", &now, &reply);
    }
}
