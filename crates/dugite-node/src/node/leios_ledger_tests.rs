//! Certified endorser blocks applied to the ledger, on a chain of cardano-node 12.0.1
//! (`tests/fixtures/cardano-node-12.0.1-leios/README.md`).
//!
//! The chain announces endorser blocks at slots 40, 64 and 71, and the next blocks (51, 71 and 88)
//! certify them. The ledger states that dugite reaches from a state before them must be the bytes
//! that cardano-node has there.

use super::endorser_blocks::Stored;
use super::haskell_snapshot_import_tests::{
    assert_same, configuration_with, differences, import_of, praos_state_of, DEBUG_CHAIN_DEP_STATE,
};
use super::pulser_wire_tests::{ask, at, DEBUG_NEW_EPOCH_STATE};
use dugite_ledger::eras::endorser_block::EndorserBlockSource;
use dugite_ledger::state::LedgerError;
use dugite_ledger::{BlockValidationMode, LedgerState};
use dugite_primitives::block::{Block, Point};
use dugite_primitives::era::Era;
use dugite_primitives::genesis::DijkstraGenesis;
use dugite_primitives::leios::{EndorserBlock, LeiosPoint};
use dugite_primitives::time::SlotNo;
use dugite_primitives::transaction::{ExUnits, PlutusData, Redeemer, RedeemerTag};
use dugite_serialization::leios::{decode_endorsed, decode_endorser_block};
use dugite_serialization::supported::for_tests::support_dijkstra;
use dugite_storage::{ChainDB, EndorserBlocks, LeiosDb};
use std::collections::BTreeMap;
use std::sync::Arc;

macro_rules! real {
    ($file:expr) => {
        include_bytes!(concat!(
            "../../tests/fixtures/cardano-node-12.0.1-leios/",
            $file
        ))
        .as_slice()
    };
}
macro_rules! endorser_block {
    ($slot:literal) => {
        (
            include_bytes!(concat!(
                "../../../dugite-serialization/tests/fixtures/leios/",
                $slot,
                ".body"
            ))
            .as_slice(),
            include_bytes!(concat!(
                "../../../dugite-serialization/tests/fixtures/leios/",
                $slot,
                ".txs"
            ))
            .as_slice(),
        )
    };
}
macro_rules! snapshot {
    ($slot:literal) => {
        (
            $slot,
            real!(concat!($slot, "/state")),
            real!(concat!($slot, "/tables")),
            real!(concat!($slot, "/meta")),
        )
    };
}

/// The body and the transactions of an endorser block.
type Files = (&'static [u8], &'static [u8]);

/// `(slot, state, tables, meta)`: before the first announcement; after each of the certifying
/// blocks; after the epoch boundaries at slots 600 and 1200.
type Snapshot = (u64, &'static [u8], &'static [u8], &'static [u8]);
const SNAPSHOTS: [Snapshot; 6] = [
    snapshot!(31),
    snapshot!(51),
    snapshot!(71),
    snapshot!(88),
    snapshot!(618),
    snapshot!(1206),
];
/// The slots of the certifying blocks, and what they certify.
const CERTIFIED: [(u64, Files); 3] = [
    (51, endorser_block!("40")),
    (71, endorser_block!("64")),
    (88, endorser_block!("71")),
];
const BLOCKS: &[u8] = real!("blocks-34-1206.cbor");
const DIJKSTRA: usize = 7;

fn endorsed((body, txs): (&[u8], &[u8])) -> EndorserBlock {
    let mut rest = txs;
    let mut each = Vec::new();
    for reference in decode_endorser_block(body).unwrap() {
        let (tx, after) = rest.split_at(reference.size as usize);
        each.push(tx);
        rest = after;
    }
    assert!(rest.is_empty());
    decode_endorsed(body, each).unwrap()
}

fn chain() -> Vec<Block> {
    let mut d = minicbor::Decoder::new(BLOCKS);
    let mut blocks = Vec::new();
    while d.position() < BLOCKS.len() {
        let start = d.position();
        d.skip().unwrap();
        blocks.push(dugite_serialization::decode_block(&BLOCKS[start..d.position()]).unwrap());
    }
    assert_eq!(blocks.len(), 235);
    blocks
}

/// The endorser blocks that the ledger of a test finds.
#[derive(Debug, Default)]
struct Source(BTreeMap<LeiosPoint, Result<EndorserBlock, String>>);

impl EndorserBlockSource for Source {
    fn endorser_block(&self, point: LeiosPoint) -> Result<Option<EndorserBlock>, String> {
        self.0.get(&point).cloned().transpose()
    }
}

/// cardano-node made these. Of the same transactions we make the same bytes.
#[test]
fn we_make_the_endorser_blocks_of_cardano_node() {
    use super::leios::own::OwnEndorserBlock;
    for (slot, (body, transactions)) in CERTIFIED {
        let theirs = endorsed((body, transactions));
        let ours = OwnEndorserBlock::of(&theirs.transactions).expect("it is not empty");
        assert_eq!(ours.bytes(), (body, transactions.to_vec()), "slot {slot}");
        let announcement = ours.announcement();
        assert_eq!(announcement.hash, theirs.hash);
        assert_eq!(announcement.size, theirs.size);
    }
}

fn all_endorser_blocks() -> Arc<Source> {
    let all = [40, 64, 71].into_iter().zip(CERTIFIED);
    let all = all.map(|(slot, (_, files))| {
        let endorser_block = endorsed(files);
        let hash = endorser_block.hash;
        let slot = SlotNo(slot);
        (LeiosPoint { slot, hash }, Ok(endorser_block))
    });
    Arc::new(Source(all.collect()))
}

fn import((_, state, tables, meta): Snapshot) -> LedgerState {
    let dir = tempfile::tempdir().unwrap();
    for (name, bytes) in [("state", state), ("tables", tables), ("meta", meta)] {
        std::fs::write(dir.path().join(name), bytes).unwrap();
    }
    let mut configuration = configuration_with(
        real!("shelley-genesis.json"),
        super::era_tag_tests::triggers_up_to(Era::Dijkstra),
    );
    let dijkstra = std::str::from_utf8(real!("dijkstra-genesis.json")).unwrap();
    let dijkstra = DijkstraGenesis::from_json_str(dijkstra).unwrap();
    configuration.2.dijkstra_genesis = Some(Arc::new(dijkstra));
    let mut ledger = import_of(dir.path(), configuration).unwrap();
    ledger.set_endorser_blocks(all_endorser_blocks());
    ledger
}

fn apply_up_to(ledger: &mut LedgerState, blocks: &[Block], to: u64, mode: BlockValidationMode) {
    let from = ledger.tip.point.slot().unwrap().0;
    for block in blocks {
        if (from + 1..=to).contains(&block.slot().0) {
            let slot = block.slot();
            ledger
                .apply_block(block, mode)
                .unwrap_or_else(|e| panic!("slot {slot}: {e}"));
        }
    }
    assert_eq!(ledger.tip.point.slot().unwrap().0, to);
}

/// The outputs by input. An imported one does not know in which form it was on the wire.
fn outputs(ledger: &LedgerState) -> BTreeMap<String, String> {
    let entries = ledger.utxo.utxo_set.iter();
    entries
        .into_iter()
        .map(|(input, mut output)| {
            output.raw_cbor = None;
            output.is_legacy = false;
            (format!("{input:?}"), format!("{output:?}"))
        })
        .collect()
}

/// `utxosDeposited`. The accounts that the genesis registers have deposits, and cardano-node counts
/// them only from the first epoch boundary on. dugite always answers with the sum of all deposits.
/// Endorser blocks have no part in it.
fn known_difference(slot: u64) -> Vec<&'static str> {
    match slot < 600 {
        true => vec!["/4/1/1/1: dugite 1a00401640 cardano-node 00"],
        false => vec![],
    }
}

/// From each state to each later one, with and without the validation of the blocks'
/// transactions: the whole `NewEpochState`, the protocol state and the UTxO set.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn endorser_blocks_change_the_ledger_as_in_cardano_node() {
    let _support = support_dijkstra();
    let blocks = chain();
    for mode in [
        BlockValidationMode::ApplyOnly,
        BlockValidationMode::ValidateAll,
    ] {
        for (i, from) in SNAPSHOTS.into_iter().enumerate() {
            for to in &SNAPSHOTS[i + 1..] {
                let what = format!("{mode:?} from slot {} to slot {}", from.0, to.0);
                let ledger = || {
                    let mut ledger = import(from);
                    apply_up_to(&mut ledger, &blocks, to.0, mode);
                    ledger
                };
                assert_eq!(outputs(&ledger()), outputs(&import(*to)), "{what}");
                let reply = ask(ledger(), DEBUG_CHAIN_DEP_STATE).await;
                assert_same(&what, &reply, praos_state_of(to.1, DIJKSTRA));
                let reply = ask(ledger(), DEBUG_NEW_EPOCH_STATE).await;
                let differences = differences(&reply, at(to.1, &[1, 0, DIJKSTRA, 1, 1]));
                assert_eq!(differences, known_difference(to.0), "{what}");
            }
        }
    }
}

/// Control: the endorser blocks do change the outputs, by more than the blocks themselves.
#[test]
fn the_chain_does_depend_on_its_endorser_blocks() {
    let _support = support_dijkstra();
    let blocks = chain();
    let certifying = blocks.iter().find(|b| b.slot().0 == 51).unwrap();
    assert!(certifying.transactions.is_empty());
    assert!(blocks
        .iter()
        .all(|b| b.slot().0 <= 88 || b.transactions.is_empty()));
    let mut ledger = import(SNAPSHOTS[0]);
    apply_up_to(&mut ledger, &blocks, 40, BlockValidationMode::ApplyOnly);
    let before = outputs(&ledger);
    apply_up_to(&mut ledger, &blocks, 51, BlockValidationMode::ApplyOnly);
    assert_ne!(outputs(&ledger), before);

    // Without its endorser block the certifying block gets no verdict.
    let mut ledger = import(SNAPSHOTS[0]);
    ledger.set_endorser_blocks(Arc::new(Source::default()));
    apply_up_to(&mut ledger, &blocks, 40, BlockValidationMode::ApplyOnly);
    let error = ledger.apply_block(certifying, BlockValidationMode::ApplyOnly);
    assert!(matches!(
        error,
        Err(LedgerError::EndorserBlockMissing { slot: 51, .. })
    ));
    assert_eq!(outputs(&ledger), before);

    // The source stays with the ledger when it goes on from a snapshot.
    let mut snapshot = import(SNAPSHOTS[0]);
    snapshot.set_endorser_blocks(Arc::new(Source::default()));
    let mut ledger = import(SNAPSHOTS[1]);
    ledger.adopt_snapshot_state(snapshot);
    apply_up_to(&mut ledger, &blocks, 51, BlockValidationMode::ApplyOnly);
}

/// A switch to a fork undoes the endorser block with the block that certifies it, and the same
/// blocks then lead to the same state again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rollback_undoes_the_endorser_block_with_its_block() {
    let _support = support_dijkstra();
    let blocks = chain();
    let blocks = Vec::from_iter(blocks.iter().filter(|b| b.slot().0 <= 88));
    let mut ledger = import(SNAPSHOTS[0]);
    let mut seq = dugite_ledger::ledger_seq::LedgerSeq::with_defaults(import(SNAPSHOTS[0]), 40);
    let mut states = Vec::new();
    for block in &blocks {
        states.push((ledger.tip.point.clone(), outputs(&ledger)));
        let delta = ledger.apply_block_with_delta(block, BlockValidationMode::ValidateAll);
        seq.push(delta.unwrap());
    }
    let end = outputs(&ledger);
    // `k` is 5. Slots 71 and 88 certify.
    let last_k = blocks.len() - 5;
    for (n, (point, before)) in states.iter().enumerate().skip(last_k).rev() {
        let back = ledger.rollback_via_seq(&mut seq, point);
        assert_eq!(back, Some(blocks.len() - n));
        assert_eq!(&outputs(&ledger), before, "{point}");
        for block in &blocks[n..] {
            let delta = ledger.apply_block_with_delta(block, BlockValidationMode::ApplyOnly);
            seq.push(delta.unwrap());
        }
        assert_eq!(outputs(&ledger), end, "{point}");
    }
    let to = SNAPSHOTS[3];
    let reply = ask(ledger, DEBUG_NEW_EPOCH_STATE).await;
    let differences = differences(&reply, at(to.1, &[1, 0, DIJKSTRA, 1, 1]));
    assert_eq!(differences, known_difference(to.0));
}

/// The state after the announcing block of slot 40, and the endorser block it announces.
fn announced() -> (LedgerState, EndorserBlock) {
    let mut ledger = import(SNAPSHOTS[0]);
    apply_up_to(&mut ledger, &chain(), 40, BlockValidationMode::ApplyOnly);
    (ledger, endorsed(CERTIFIED[0].1))
}

/// The mempool has room for an endorser block beside that for a block, if the committee of the
/// epoch of the next slot can reach the quorum.
#[test]
fn the_mempool_has_room_for_an_endorser_block_if_a_quorum_is_possible() {
    use dugite_mempool::TxMeasure;
    let (mut ledger, _) = announced();
    let room = |ledger: &LedgerState| super::forge_snapshot::mempool_params(ledger, ledger.era).2;
    let params = dijkstra(&mut ledger).clone();
    let one = TxMeasure {
        bytes: u64::from(params.max_endorser_block_txs_size),
        ex_mem: params.max_endorser_block_ex_units.mem,
        ex_steps: params.max_endorser_block_ex_units.steps,
        ref_scripts_bytes: u64::from(params.max_ref_script_size_per_endorser_block),
    };
    assert!(one.bytes > 0 && one.ex_mem > 0 && one.ex_steps > 0 && one.ref_scripts_bytes > 0);
    assert_eq!(room(&ledger), one);

    let mut other = ledger.clone();
    dijkstra(&mut other).leios_quorum_stake_threshold.numerator = u64::MAX;
    assert_eq!(room(&other), TxMeasure::default(), "no quorum is possible");

    // From the last slot of an epoch on, `mark` counts: the next slot has it as its `set`.
    let without = |epochs: fn(&mut dugite_ledger::state::EpochSnapshots)| {
        let mut ledger = ledger.clone();
        epochs(&mut ledger.epochs.snapshots);
        let now = room(&ledger);
        let next_epoch = (ledger.tip.point.slot().unwrap().0..)
            .find(|slot| ledger.epoch_of_slot(*slot) > ledger.epoch.0);
        let hash = *ledger.tip.point.hash().unwrap();
        ledger.tip.point = Point::Specific(SlotNo(next_epoch.unwrap() - 1), hash);
        (now, room(&ledger))
    };
    assert_eq!(without(|s| s.set = None), (TxMeasure::default(), one));
    assert_eq!(without(|s| s.mark = None), (one, TxMeasure::default()));
}

/// Blocks of cardano-node that certify, forged again with their certificates: the body is the same,
/// and so is what the header says of it.
#[test]
fn a_certifying_block_has_the_body_that_cardano_node_makes() {
    use crate::forge::{forge_announcing_block, BlockProducerConfig};
    use dugite_primitives::transaction::Transaction;
    let (creds, _) = super::era_tag_tests::pool_credentials();
    let forge = |real: &Block, era, transactions: Vec<Transaction>| {
        let config = BlockProducerConfig {
            protocol_version: real.header.protocol_version,
            oldest_header_major: 12,
            era,
            ..Default::default()
        };
        forge_announcing_block(
            &creds,
            &config,
            real.slot(),
            real.block_number(),
            *real.prev_hash(),
            &dugite_primitives::hash::Hash32::ZERO,
            transactions,
            real.dijkstra.as_ref().unwrap().leios.clone(),
            real.header.leios.as_ref().unwrap().eb_announcement,
        )
    };
    let chain = chain();
    for (slot, _) in CERTIFIED {
        let real = chain.iter().find(|block| block.slot().0 == slot).unwrap();
        let (ours, cbor) = forge(real, Era::Dijkstra, Vec::new()).unwrap();
        let read = dugite_serialization::decode_block(&cbor).unwrap();
        assert!(read.dijkstra.as_ref().unwrap().leios.is_some(), "control");
        assert_eq!(read.dijkstra, real.dijkstra);
        assert_eq!(ours.header.body_hash, real.header.body_hash);
        assert_eq!(ours.header.body_size, real.header.body_size);
        let said = |block: &Block| {
            let leios = block.header.leios.as_ref().unwrap();
            (leios.contains_leios_cert, leios.eb_announcement)
        };
        assert_eq!(said(&read), said(real));
        dugite_consensus::leios::block_matches_header(&read, &cbor).unwrap();

        let own = vec![Transaction::empty_with_hash(real.header.body_hash)];
        forge(real, Era::Dijkstra, own).expect_err("a certificate and transactions");
        forge(real, Era::Conway, Vec::new()).expect_err("no certificate before Dijkstra");
    }
}

/// The forger's copy of the ledger with an endorser block is the ledger with it, from a UTxO set in
/// memory and from one in a store. The ledger itself stays as it is.
#[test]
fn a_copy_with_an_endorser_block_is_the_ledger_with_it() {
    use dugite_ledger::state::ledger_view::{EndorsedState, LedgerView};
    use dugite_ledger::UtxoLookup;
    let _support = support_dijkstra();
    let mut ledger = import(SNAPSHOTS[0]);
    let chain = chain();
    // The store does not keep the bytes of an output.
    let plain = |mut output: dugite_primitives::transaction::TransactionOutput| {
        output.raw_cbor = None;
        output
    };
    for ((_, files), announced_at) in CERTIFIED.into_iter().zip([40, 64, 71]) {
        apply_up_to(
            &mut ledger,
            &chain,
            announced_at,
            BlockValidationMode::ApplyOnly,
        );
        let endorser_block = endorsed(files);
        let mut stored = ledger.clone();
        let dir = tempfile::tempdir().unwrap();
        let store = dugite_ledger::utxo_store::UtxoStore::open(dir.path().join("utxo")).unwrap();
        stored.attach_utxo_store(store).unwrap();
        let before = outputs(&ledger);

        let mut after = ledger.clone();
        let mode = BlockValidationMode::ApplyOnly;
        let diff = after.apply_endorser_block(&endorser_block, mode).unwrap();
        assert!(
            !diff.inserts.is_empty() && !diff.deletes.is_empty(),
            "control"
        );
        let inputs: Vec<_> = ledger.utxo.utxo_set.iter().into_iter().collect();
        let inputs = inputs.into_iter().map(|(input, _)| input);
        let inputs = inputs.chain(diff.inserts.iter().map(|(input, _)| input.clone()));
        let inputs: Vec<_> = inputs.collect();
        for of in [&ledger, &stored] {
            let of = of.clone_for_mempool();
            let endorsed = EndorsedState::of(&of, &endorser_block).unwrap();
            let view = LedgerView::endorsed(&of, &endorsed).expect("it is of this ledger");
            assert!(!view.is_parent());
            for input in &inputs {
                let output = after.utxo.utxo_set.lookup(input);
                assert_eq!(view.contains(input), output.is_some(), "{input:?}");
                assert_eq!(
                    view.lookup(input).map(plain),
                    output.map(plain),
                    "{input:?}"
                );
            }
            let (state, after) = (view.state(), after.clone_for_mempool());
            assert_eq!(format!("{:?}", state.certs), format!("{:?}", after.certs));
            assert_eq!(format!("{:?}", state.gov), format!("{:?}", after.gov));
            assert_eq!(state.last_eb_announcement, after.last_eb_announcement);
            assert!(LedgerView::endorsed(&import(SNAPSHOTS[0]), &endorsed).is_none());
        }
        assert_eq!(outputs(&ledger), before);
        assert_eq!(outputs(&stored), before);
    }
}

type Change = fn(&mut LedgerState, &mut EndorserBlock);

fn dijkstra(ledger: &mut LedgerState) -> &mut dugite_primitives::dijkstra_params::DijkstraPParams {
    ledger.epochs.protocol_params.dijkstra.as_mut().unwrap()
}

fn validate(change: Change) -> Result<(), String> {
    let (mut ledger, mut endorser_block) = announced();
    change(&mut ledger, &mut endorser_block);
    judge(&mut ledger, &endorser_block)
}

/// With every check, on a copy as before a vote, from a UTxO set in memory and from one in a store,
/// and on the ledger itself: always the same verdict.
fn judge(ledger: &mut LedgerState, endorser_block: &EndorserBlock) -> Result<(), String> {
    use dugite_ledger::eras::endorser_block::{BeforeVote, NotValid};
    let horizon = ledger.phase2_apply_horizon;
    let before_vote = |ledger: &LedgerState, stop: bool| {
        let copy = BeforeVote(ledger.clone_for_mempool());
        copy.validate(endorser_block, horizon, &|| stop)
    };
    let result = before_vote(ledger, false);
    if result.is_ok() {
        assert_eq!(before_vote(ledger, true), Err(NotValid::Stopped));
    }
    let mut stored = ledger.clone();
    let dir = tempfile::tempdir().unwrap();
    let store = dugite_ledger::utxo_store::UtxoStore::open(dir.path().join("utxo")).unwrap();
    stored.attach_utxo_store(store).unwrap();
    assert!(stored.utxo.utxo_set.read_view().is_some(), "control");
    assert_eq!(before_vote(&stored, false), result);
    let outputs_before = outputs(ledger);
    assert_eq!(
        outputs(&stored),
        outputs_before,
        "the ledger stays as it is"
    );

    let mode = BlockValidationMode::ValidateAll;
    let applied = ledger.apply_endorser_block(endorser_block, mode).map(drop);
    match &result {
        // What the scripts say is told in other words.
        Err(NotValid::Invalid(why)) if why.starts_with("transaction ") => {
            assert!(applied.is_err(), "{why}")
        }
        _ => assert_eq!(result, applied.clone().map_err(NotValid::Invalid)),
    }
    applied
}

/// The rules EB and EBLEDGERS, each failure alone, and each limit at the last value that passes.
#[test]
fn an_endorser_block_is_validated_as_in_cardano_node() {
    let _support = support_dijkstra();
    assert_eq!(validate(|_, _| ()), Ok(()));
    let refused: [(&str, Change); 10] = [
        ("EbWasNotAnnounced", |l, _| l.last_eb_announcement = None),
        ("EbReferencesSizeTooBig", |l, eb| {
            dijkstra(l).max_endorser_block_references_size = eb.size - 1
        }),
        ("EbAnnouncementHashMismatch", |_, eb| {
            eb.hash = dugite_primitives::hash::Hash32::ZERO
        }),
        ("EbAnnouncementSizeMismatch", |_, eb| eb.size += 1),
        ("EbAlreadyApplied", |l, _| {
            l.last_eb_announcement.as_mut().unwrap().is_applied = true
        }),
        ("EbAnnouncementSlotMismatch", |l, _| {
            l.last_eb_announcement.as_mut().unwrap().slot.0 -= 1
        }),
        ("BadInputsUTxO", |_, eb| {
            let first = eb.transactions[0].clone();
            eb.transactions.push(first);
        }),
        ("EbTxsSizeTooBig", |l, eb| {
            dijkstra(l).max_endorser_block_txs_size = eb.transactions_size as u32 - 1
        }),
        ("BlockExUnitsExceeded", |l, eb| {
            let limit = &mut dijkstra(l).max_endorser_block_ex_units;
            let ex_units = ExUnits {
                mem: limit.mem + 1,
                steps: 0,
            };
            eb.transactions[0].witness_set.redeemers = vec![Redeemer {
                tag: RedeemerTag::Spend,
                index: 0,
                data: PlutusData::Integer(0.into()),
                ex_units,
            }];
        }),
        ("BodyRefScriptsSizeTooBig", |l, _| {
            dijkstra(l).max_ref_script_size_per_endorser_block = 0;
            put_a_reference_script(l)
        }),
    ];
    for (why, change) in refused {
        let error = validate(change).expect_err(why);
        assert!(error.contains(why), "{why}: {error}");
    }
    // Its transactions are judged in the slot of the announcement, 40.
    let valid = |from: u64, before: u64| {
        let (mut ledger, mut endorser_block) = announced();
        let body = &mut endorser_block.transactions[0].body;
        body.validity_interval_start = Some(SlotNo(from));
        body.ttl = Some(SlotNo(before));
        judge(&mut ledger, &endorser_block).is_ok()
    };
    let intervals = [(40, 41), (41, 50), (30, 40)];
    let judged = intervals.map(|(from, before)| valid(from, before));
    assert_eq!(judged, [true, false, false]);
    let (mut ledger, endorser_block) = announced();
    let own = dijkstra(&mut ledger);
    own.max_endorser_block_references_size = endorser_block.size;
    own.max_endorser_block_txs_size = endorser_block.transactions_size as u32;
    own.max_ref_script_size_per_endorser_block = 0;
    let result = judge(&mut ledger, &endorser_block);
    assert!(result.is_ok(), "{result:?}");
    assert!(ledger.last_eb_announcement.unwrap().is_applied);
}

/// A transaction with a script, whose verdict its flag has to tell. The time that the script is
/// given has to be before the horizon.
#[test]
fn an_endorser_block_with_a_script_that_does_what_its_flag_says_is_valid() {
    use super::mempool_capacity_tests::{
        always_fails, always_succeeds, key_address, output, tx_bytes_until, tx_bytes_with_script,
        txin, Shape, CONWAY, FUND,
    };
    use dugite_primitives::value::Value;
    let shape = Shape {
        fee: 2_000_000,
        ex_units: Some(ExUnits {
            mem: 1_000,
            steps: 500_000,
        }),
        reference_inputs: 0,
        datum_len: 0,
    };
    let valid = |fail: bool, is_valid: bool, ttl: Option<u64>| {
        let (mut ledger, mut endorser_block) = announced();
        let params = &ledger.epochs.protocol_params;
        let script = if fail {
            always_fails()
        } else {
            always_succeeds()
        };
        let bytes = match ttl {
            Some(ttl) => tx_bytes_until(0, shape, params, ttl),
            None => tx_bytes_with_script(0, shape, params, script),
        };
        let mut tx = dugite_serialization::decode_transaction(CONWAY, &bytes).unwrap();
        tx.era = Era::Dijkstra;
        tx.is_valid = is_valid;
        endorser_block.transactions.push(tx);
        for tag in [0x10, 0x11] {
            let funds = output(key_address(), Value::lovelace(FUND));
            ledger.utxo.utxo_set.insert(txin(0, tag), funds);
        }
        ledger.phase2_apply_horizon = Some(1_000);
        judge(&mut ledger, &endorser_block)
    };
    let judged = [(false, true), (false, false), (true, true), (true, false)]
        .map(|(fail, is_valid)| valid(fail, is_valid, None));
    let is_ok = judged.each_ref().map(Result::is_ok);
    assert_eq!(is_ok, [true, false, false, true], "{judged:?}");
    let judged = [999, 1_000].map(|ttl| valid(false, true, Some(ttl)));
    let is_ok = judged.each_ref().map(Result::is_ok);
    assert_eq!(is_ok, [true, false], "{judged:?}");
}

/// The output that the first transaction spends gets a reference script.
fn put_a_reference_script(ledger: &mut LedgerState) {
    let first = &endorsed(CERTIFIED[0].1).transactions[0];
    let input = &first.body.inputs[0];
    let mut output = ledger.utxo.utxo_set.lookup(input).expect("unspent");
    let script =
        dugite_primitives::transaction::ScriptRef::PlutusV3(vec![0x46, 1, 0, 0, 0x22, 0x20, 1]);
    output.script_ref = Some(script);
    ledger.utxo.utxo_set.insert(input.clone(), output);
}

/// A certified endorser block that is not the announced one stops the node: an error of its own,
/// which names the block. What only validation looks at does not matter after a certificate.
#[test]
fn a_certified_endorser_block_is_applied_or_is_an_error_that_names_the_block() {
    let _support = support_dijkstra();
    let certifying = || {
        let blocks = chain();
        blocks.into_iter().find(|b| b.slot().0 == 51).unwrap()
    };
    let apply = |change: Change| {
        let (mut ledger, mut endorser_block) = announced();
        let (slot, hash) = (SlotNo(40), endorser_block.hash);
        change(&mut ledger, &mut endorser_block);
        let found = [(LeiosPoint { slot, hash }, Ok(endorser_block))];
        ledger.set_endorser_blocks(Arc::new(Source(found.into())));
        ledger.apply_block(&certifying(), BlockValidationMode::ApplyOnly)
    };
    let refused: [(&str, Change); 3] = [
        ("EbReferencesSizeTooBig", |l, eb| {
            dijkstra(l).max_endorser_block_references_size = eb.size - 1
        }),
        ("EbAnnouncementHashMismatch", |_, eb| {
            eb.hash = dugite_primitives::hash::Hash32::ZERO
        }),
        ("EbAnnouncementSizeMismatch", |_, eb| eb.size += 1),
    ];
    for (why, change) in refused {
        let error = apply(change).expect_err(why);
        assert!(
            matches!(
                &error,
                LedgerError::EndorserBlockDoesNotApply { slot: 51, .. }
            ),
            "{why}: {error}"
        );
        let text = error.to_string();
        assert!(text.contains(why), "{text}");
        assert!(text.contains(&certifying().hash().to_hex()), "{text}");
    }
    assert!(apply(|l, _| dijkstra(l).max_endorser_block_txs_size = 0).is_ok());

    // One that cannot be decoded.
    let (mut ledger, endorser_block) = announced();
    let point = LeiosPoint {
        slot: SlotNo(40),
        hash: endorser_block.hash,
    };
    let found = [(point, Err("transaction 3: not CBOR".into()))];
    ledger.set_endorser_blocks(Arc::new(Source(found.into())));
    let error = ledger.apply_block(&certifying(), BlockValidationMode::ApplyOnly);
    let text = error.unwrap_err().to_string();
    assert!(
        text.ends_with("cannot be applied: transaction 3: not CBOR"),
        "{text}"
    );
}

/// An endorser block that the state has already is not applied again, nor looked for. For the block
/// itself cardano-node only demands that it is applied (`checkLeiosCertEbApplied`,
/// ouroboros-consensus 12.0.1 `Shelley/Ledger/Ledger.hs`).
#[test]
fn an_endorser_block_that_is_applied_already_is_not_applied_again() {
    let _support = support_dijkstra();
    let (mut ledger, endorser_block) = announced();
    let mode = BlockValidationMode::ValidateAll;
    // Its outputs come from here, and not from the block's diff.
    let _ = ledger.apply_endorser_block(&endorser_block, mode).unwrap();
    ledger.set_endorser_blocks(Arc::new(Source::default()));
    let blocks = chain();
    let certifying = blocks.iter().find(|block| block.slot().0 == 51).unwrap();
    ledger.apply_block(certifying, mode).unwrap();
    assert_eq!(outputs(&ledger), outputs(&import(SNAPSHOTS[1])));
}

/// Follow the chain with the real store: each block is stored, applied and, when k follow it, made
/// final with the endorser block that it certifies. Then, in a new run, a ledger that is behind
/// reads all from the disk, and reaches the state of cardano-node too.
#[test]
fn the_ledger_follows_the_chain_with_the_stored_endorser_blocks() {
    const K: usize = 5;
    let _support = support_dijkstra();
    let blocks = chain();
    let (from, to) = (SNAPSHOTS[0], SNAPSHOTS[5]);
    let dir = tempfile::tempdir().unwrap();
    let open = || {
        let config = dugite_storage::ImmutableConfig::default();
        let parents = [*blocks[0].prev_hash()];
        let chunk = 10 * K as u64;
        ChainDB::open_with_genesis_parents(dir.path(), &config, K, chunk, &parents, |_, _| true)
            .unwrap()
    };
    let start = |db: &ChainDB| {
        let mut ledger = import(from);
        let store = db.endorser_blocks().unwrap().clone();
        ledger.set_endorser_blocks(Arc::new(Stored(store)));
        ledger
    };
    let apply = |ledger: &mut LedgerState, cbor: &[u8]| {
        let block = dugite_serialization::decode_block(cbor).unwrap();
        ledger.apply_block(&block, BlockValidationMode::ValidateAll)
    };

    let mut db = open();
    let mut ledger = start(&db);
    for block in &blocks {
        let cbor = block.raw_cbor.as_ref().unwrap();
        let announced = CERTIFIED.into_iter().zip([40, 64, 71]);
        for ((_, files), slot) in announced.filter(|(certified, _)| certified.0 == block.slot().0) {
            let error = apply(&mut ledger, cbor).unwrap_err();
            let missing = matches!(error, LedgerError::EndorserBlockMissing { .. });
            assert!(missing, "{error}");
            store(db.endorser_blocks().unwrap(), slot, files);
        }
        let (slot, number) = (block.slot(), block.block_number());
        db.add_block(
            *block.hash(),
            slot,
            number,
            *block.prev_hash(),
            cbor.to_vec(),
        )
        .unwrap();
        apply(&mut ledger, cbor).unwrap();
        while db.shown().flush_to_immutable_batch(100).unwrap() > 0 {}
        db.gc_volatile();
    }
    let expected = import(to);
    assert_eq!(ledger.tip, expected.tip);
    assert_eq!(outputs(&ledger), outputs(&expected));
    drop((ledger, db));

    let db = open();
    let mut ledger = start(&db);
    let final_tip = db.get_immutable_tip_point().unwrap().slot().unwrap().0;
    assert!(final_tip > 1100, "control: {final_tip}");
    while let Some((_, _, cbor)) = db
        .get_next_block_after_slot(ledger.tip.point.slot().unwrap())
        .unwrap()
    {
        apply(&mut ledger, &cbor).unwrap();
    }
    assert_eq!(ledger.tip, expected.tip);
    assert_eq!(outputs(&ledger), outputs(&expected));
}

/// The ledger comes to a block of the ImmutableDB whose endorser block is not there, as after a
/// Mithril import. The node stops and leaves no clean marker, so the next start checks all blocks,
/// cuts the chain there and goes on (`ChainDbMissingEndorserBlock` in `toExitReason`,
/// ouroboros-consensus 12.0.1 `Node/Exit.hs`, and `Node/Recovery.hs`).
#[tokio::test(flavor = "multi_thread")]
async fn a_final_block_without_its_endorser_block_makes_the_next_start_check_all_blocks() {
    let _support = support_dijkstra();
    let chunks = tempfile::tempdir().unwrap();
    let cbor = Vec::from_iter(chain().into_iter().map(|b| b.raw_cbor.unwrap()));
    std::fs::create_dir_all(chunks.path().join("db/immutable")).unwrap();
    super::start_sequence_tests::append_to_the_immutable_db(chunks.path(), &cbor);
    for by_the_chunks in [true, false] {
        let storage = dugite_storage::StorageConfig::default();
        let h = super::era_tag_tests::Harness::new_with(12, 5, storage).await;
        let store = h.node.endorser_blocks.clone().unwrap();
        let mut ledger = import(SNAPSHOTS[0]);
        ledger.set_endorser_blocks(Arc::new(Stored(store)));
        *h.node.ledger_state.write().await = ledger;
        h.node.chain_db.write().await.persist().unwrap();
        let marker = h.node.database_path.join("immutable/clean");
        assert!(marker.exists(), "control");

        if by_the_chunks {
            let (_stop, run) = tokio::sync::watch::channel(false);
            let immutable = chunks.path().join("db/immutable");
            let replayed = h.node.replay_from_chunk_files(&immutable, run).await;
            // Those at slots 34 to 40.
            assert!(replayed.applied > 0, "control");
        } else {
            let mut ledger = h.node.ledger_state.write().await;
            let error = chain().iter().find_map(|block| {
                let applied = ledger.apply_block(block, BlockValidationMode::ApplyOnly);
                applied.err()
            });
            assert!(h.node.halt_without_a_verdict(&error.unwrap()));
        }
        let halted = h.node.ledger_halted().expect("the node stops");
        assert!(halted.contains("Restart the node"), "{halted}");
        assert!(!marker.exists(), "{halted}");
        assert!(h.node.chain_db.write().await.persist().is_err());
        assert!(!marker.exists(), "the orderly stop does not vouch for it");
    }
}

fn store(store: &LeiosDb, slot: u64, (body, txs): Files) {
    let slot = SlotNo(slot);
    let hash = dugite_primitives::hash::blake2b_256(body);
    let point = LeiosPoint { slot, hash };
    let _ = store.put_body(point, body).unwrap();
    let mut rest = txs;
    for (i, reference) in decode_endorser_block(body).unwrap().iter().enumerate() {
        let (tx, after) = rest.split_at(reference.size as usize);
        let _ = store.put_transactions(point, &[(i, tx)]).unwrap();
        rest = after;
    }
}

/// The servers for clients of this node see the transactions of the endorser blocks: the
/// node-to-client ChainSync, for which the bytes are compared in dugite-storage, and gRPC.
#[tokio::test(flavor = "multi_thread")]
async fn clients_find_the_transactions_of_an_endorser_block() {
    use dugite_network::BlockProvider;
    let _support = support_dijkstra();
    let blocks = chain();
    let dir = tempfile::tempdir().unwrap();
    let config = dugite_storage::ImmutableConfig::default();
    let parents = [*blocks[0].prev_hash()];
    let mut db =
        ChainDB::open_with_genesis_parents(dir.path(), &config, 5, 50, &parents, |_, _| true)
            .unwrap();
    for ((_, files), slot) in CERTIFIED.into_iter().zip([40, 64]) {
        store(db.endorser_blocks().unwrap(), slot, files);
    }
    for b in blocks.iter().take_while(|b| b.slot().0 <= 88) {
        let cbor = b.raw_cbor.clone().unwrap();
        let (slot, number) = (b.slot(), b.block_number());
        db.add_block(*b.hash(), slot, number, *b.prev_hash(), cbor)
            .unwrap();
    }
    let stored = |slot| {
        let block = blocks.iter().find(|b| b.slot().0 == slot).unwrap();
        block.raw_cbor.clone().unwrap()
    };
    for ((slot, files), transactions) in CERTIFIED.into_iter().zip([11, 79]) {
        let endorser_block = endorsed(files);
        assert_eq!(endorser_block.transactions.len(), transactions, "control");
        for tx in endorser_block.transactions {
            let found = crate::rpc_adapter::tx_in_block(&db, stored(slot), &tx.hash).unwrap();
            assert_eq!(found.hash, tx.hash);
            let decoded = dugite_serialization::decode_transaction(7, &found.cbor).unwrap();
            assert_eq!(decoded.hash, tx.hash);
            assert_eq!(decoded.raw_witness_cbor, tx.raw_witness_cbor);
        }
        let none = crate::rpc_adapter::tx_in_block(&db, stored(slot), &parents[0]);
        assert!(none.is_none());
        let raw = crate::rpc_adapter::NodeRpcAdapter::raw_block_from_cbor(&db, stored(slot));
        assert_eq!(raw.unwrap().cbor, db.for_clients(stored(slot)).unwrap());
    }
    // A real Conway block of preview: the transactions have the other form.
    let conway = include_bytes!(
        "../../../dugite-serialization/tests/fixtures/dijkstra/conway_131759954.cbor"
    );
    let transactions = dugite_serialization::decode_block(conway)
        .unwrap()
        .transactions;
    assert!(!transactions.is_empty(), "control");
    for tx in transactions {
        let found = crate::rpc_adapter::tx_in_block(&db, conway.to_vec(), &tx.hash).unwrap();
        let decoded = dugite_serialization::decode_transaction(6, &found.cbor).unwrap();
        assert_eq!((decoded.hash, decoded.is_valid), (tx.hash, tx.is_valid));
    }
    let missing = crate::rpc_adapter::NodeRpcAdapter::raw_block_from_cbor(&db, stored(88));
    assert!(missing.is_err());
    let inlined = db.for_clients(stored(71)).unwrap();
    let chain_db = Arc::new(dugite_storage::SharedChainDb::new(db));
    let provider = super::serve::ChainDBBlockProvider { chain_db };
    assert_eq!(provider.for_clients(stored(71)), Ok(inlined));
    assert!(provider.for_clients(stored(88)).is_err());
}
