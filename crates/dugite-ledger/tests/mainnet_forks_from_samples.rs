//! The hard-fork rule on real mainnet blocks: k blocks after the voting deadline and a
//! voted protocol version, both read from the chain.
//!
//! Needs a directory of ImmutableDB pieces, `<name>/db/immutable/NNNNN.{chunk,secondary}`:
//!
//! ```text
//! DUGITE_MAINNET_SAMPLES=<dir> cargo nextest run -p dugite-ledger \
//!     --test mainnet_forks_from_samples --run-ignored only
//! ```
//!
//! What is real: every header (slot, block number, parent, era tag) and every update
//! proposal. What is not: the ledger state the piece starts from, which has the parameters
//! named below and no UTxO; the other transactions are left out. Only the hard forks to
//! Alonzo and to Babbage have their voting window in the pieces.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use dugite_ledger::state::{BlockValidationMode, LedgerState};
use dugite_primitives::block::{Block, Point, Tip};
use dugite_primitives::era::Era;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::time::{BlockNo, EpochNo, SlotNo};

const K: u64 = 2160;
/// `2 * 3k/f` slots before the next epoch: the voting deadline.
const WINDOW: u64 = 2 * 129_600;

fn first_slot(epoch: u64) -> u64 {
    208 * 21_600 + (epoch - 208) * 432_000
}

fn samples() -> PathBuf {
    std::env::var_os("DUGITE_MAINNET_SAMPLES")
        .expect("DUGITE_MAINNET_SAMPLES names the directory of the pieces")
        .into()
}

/// The blocks of one piece in chain order, with their update proposals and no other
/// transaction.
fn blocks(piece: &Path) -> Vec<Block> {
    let dir = piece.join("db/immutable");
    let mut chunks: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|f| f.expect("directory entry").path())
        .filter(|p| p.extension().is_some_and(|e| e == "chunk"))
        .collect();
    chunks.sort();
    let mut out = Vec::new();
    for path in chunks {
        let chunk = std::fs::read(&path).expect("chunk");
        let index = std::fs::read(path.with_extension("secondary")).expect("secondary index");
        assert_eq!(index.len() % 56, 0, "{}", path.display());
        let mut offsets: Vec<usize> = index
            .chunks(56)
            .map(|e| u64::from_be_bytes(e[..8].try_into().unwrap()) as usize)
            .collect();
        offsets.push(chunk.len());
        for range in offsets.windows(2) {
            let mut block = dugite_serialization::decode_block(&chunk[range[0]..range[1]])
                .unwrap_or_else(|e| panic!("{} at {}: {e}", path.display(), range[0]));
            block.transactions.retain(|tx| tx.body.update.is_some());
            out.push(block);
        }
    }
    out
}

/// The state before `first`: mainnet's epochs, era and version, no votes, and a count that
/// is not known.
fn ledger_before(first: &Block, major: u64) -> LedgerState {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.protocol_version_major = major;
    let mut ls = LedgerState::new(params);
    ls.set_epoch_length(432_000, K);
    ls.set_shelley_transition(208, 21_600, 764_824_073);
    ls.set_update_quorum(5);
    ls.era = first.era;
    ls.epoch = EpochNo(ls.epoch_of_slot(first.header.slot.0));
    ls.tip = Tip {
        point: Point::Specific(SlotNo(first.header.slot.0 - 1), *first.prev_hash()),
        block_number: BlockNo(first.header.block_number.0 - 1),
    };
    ls.blocks_after_voting = None;
    assert_eq!(ls.stability_window_3kf * 2, WINDOW);
    ls
}

/// `piece` brings the hard fork whose voting window it has, and no other. `major` is the
/// version at its start; `fork` is the epoch and era of the fork and the piece after it.
fn a_piece_brings_its_fork(piece: &str, major: u64, fork: Option<(u64, Era, &str)>) {
    let root = samples();
    let chain = blocks(&root.join(piece));
    let mut ls = ledger_before(&chain[0], major);
    let first_epoch = ls.epoch.0;
    // The test's own count, per epoch.
    let mut after: BTreeMap<u64, u64> = BTreeMap::new();
    let mut known_from = None;
    let mut votes = 0;
    for block in &chain {
        let slot = block.header.slot.0;
        let at = format!("{piece}, slot {slot}");
        ls.check_block_era(block)
            .unwrap_or_else(|e| panic!("{at}: a block of mainnet is refused: {e}"));
        ls.apply_block(block, BlockValidationMode::ApplyOnly)
            .unwrap_or_else(|e| panic!("{at}: {e}"));
        let updates = block
            .transactions
            .iter()
            .filter_map(|tx| tx.body.update.as_ref());
        votes += updates.map(|u| u.proposed_updates.len()).sum::<usize>();
        let epoch = ls.epoch.0;
        let count = after.entry(epoch).or_default();
        *count += u64::from(slot >= first_slot(epoch + 1) - WINDOW);
        if epoch == first_epoch {
            assert_eq!(
                ls.blocks_after_voting, None,
                "{at}: the piece starts inside"
            );
            continue;
        }
        assert_eq!(ls.blocks_after_voting.map(u64::from), Some(*count), "{at}");
        match fork {
            Some((at_epoch, ..)) if epoch + 1 == at_epoch && *count >= K => {
                assert_eq!(ls.known_hard_fork(), Some(at_epoch), "{at}");
                known_from.get_or_insert(*count);
            }
            _ => assert_eq!(ls.known_hard_fork(), None, "{at}, {count} blocks"),
        }
    }
    assert_eq!(dugite_ledger::era_rule_disagreements(), 0, "{piece}");
    println!(
        "{piece}: {} blocks, {votes} votes, after the deadline {after:?}",
        chain.len()
    );
    let Some((_, era, next)) = fork else {
        return;
    };
    assert_eq!(known_from, Some(K), "{piece}: known with the k-th block");
    assert!(votes >= 5, "{piece}: the votes are the chain's");
    // The first block we have of the new era is in the epoch of the fork.
    let first = &blocks(&root.join(next))[0];
    assert_eq!(first.era, era, "{next}");
    assert!(ls.check_block_era(first).is_ok(), "{next}");
    let mut old = first.clone();
    old.era = chain[0].era;
    assert!(ls.check_block_era(&old).is_err(), "{next}: the old era");
    ls.blocks_after_voting = Some(K as u32 - 1);
    assert!(ls.check_block_era(first).is_err(), "{next}: k - 1 blocks");
    assert!(ls.check_block_era(&old).is_ok(), "{next}: k - 1 blocks");
    assert_eq!(dugite_ledger::era_rule_disagreements(), 0, "{piece}");
}

macro_rules! pieces {
    ($($test:ident: $piece:literal, $major:literal, $fork:expr;)*) => {$(
        #[test]
        #[ignore = "needs DUGITE_MAINNET_SAMPLES, pieces of mainnet's ImmutableDB"]
        fn $test() {
            a_piece_brings_its_fork($piece, $major, $fork);
        }
    )*};
}

// One test a piece: a debug build takes minutes for all of them.
pieces! {
    allegra: "allegra", 3, None;
    mary_early: "mary-early", 4, None;
    mary_late_votes_for_alonzo: "mary-late", 4, Some((290, Era::Alonzo, "alonzo-early"));
    alonzo_early: "alonzo-early", 5, None;
    alonzo_a: "alonzo-a", 6, None;
    alonzo_b: "alonzo-b", 6, None;
    alonzo_c: "alonzo-c", 6, None;
    alonzo_late_votes_for_babbage: "alonzo-late", 6, Some((365, Era::Babbage, "babbage-early"));
    babbage_early: "babbage-early", 7, None;
}
