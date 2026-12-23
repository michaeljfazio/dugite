//! Every header of a real chain, judged as a ChainSync client would judge it:
//! before our ledger has applied its block.
//!
//! The ledger is built by replay from genesis, and three peers serve the same
//! chain at different distances ahead of it. No header may be refused, and the
//! header state each peer's chain builds by itself must be the ledger's own when
//! the ledger gets there.
//!
//! This needs a preprod ImmutableDB, which is not in the repository, so the test
//! is `#[ignore]`d: a normal run reports it as ignored, not as passed. To run it:
//!
//! ```text
//! DUGITE_PREPROD_DB=<dir with immutable/> [DUGITE_PREPROD_LAST_EPOCH=n] \
//!   [DUGITE_PREPROD_SAMPLE=n] cargo nextest run --release -p dugite-node --run-ignored only \
//!   --no-capture -E 'test(real_preprod_headers)'
//! ```
//!
//! The database is only read.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};

use rayon::prelude::*;

use dugite_consensus::praos::OuroborosPraos;
use dugite_ledger::state::header_state::{HeaderClock, HeaderHistory, HeaderViews};
use dugite_ledger::{BlockValidationMode, LedgerState};
use dugite_primitives::block::{Block, BlockHeader};
use dugite_primitives::era::Era;
use dugite_primitives::time::{EpochNo, SlotNo};

use super::era_tag_tests::try_build_node_with_config;
use super::header_check::{
    extra_entropy, prepare, Arrived, Chain, CryptoCheck, KnownProofs, Prepared, Wait,
};

/// Preprod's, and mainnet's too.
pub(super) const BYRON_EPOCH_SLOTS: u64 = 21_600;
/// Headers after each epoch boundary that are verified in full, and of the others
/// one in `DUGITE_PREPROD_SAMPLE`.
const FULL_AFTER_BOUNDARY: u64 = 300;
const SAMPLE: u64 = 50;

pub(super) fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |s| {
        s.parse().unwrap_or_else(|_| panic!("{name} is a number"))
    })
}

pub(super) fn database() -> PathBuf {
    let dir = std::env::var_os("DUGITE_PREPROD_DB").map(PathBuf::from);
    match dir.map(|d| d.join("immutable")) {
        Some(d) if d.is_dir() => d,
        Some(d) => panic!("NOT RUN: {} is not a directory", d.display()),
        None => panic!("NOT RUN: set DUGITE_PREPROD_DB to a directory with a preprod immutable/"),
    }
}

/// Decode the chain on a thread of its own, in order.
pub(super) fn blocks_of(immutable: PathBuf) -> std::sync::mpsc::Receiver<Block> {
    let (tx, rx) = std::sync::mpsc::sync_channel(4_096);
    std::thread::spawn(move || {
        // An error here is the receiver having gone; a short chain is noticed by
        // the counts the test asserts.
        let _ = crate::mithril::replay_from_chunk_files(&immutable, 0, BYRON_EPOCH_SLOTS, |cbor| {
            let block = dugite_serialization::decode_block_minimal_with_byron_epoch_length(
                cbor,
                BYRON_EPOCH_SLOTS,
            )
            .unwrap_or_else(|e| panic!("a block of the chain does not decode: {e}"));
            tx.send(block).map_err(|_| anyhow::anyhow!("done"))
        });
    });
    rx
}

/// How far a peer's headers may be ahead of our ledger.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Lead {
    Headers(u64),
    /// Until the forecast range ends.
    Range,
}

#[derive(Default, Debug)]
struct Counts {
    judged: u64,
    older_era: u64,
    verified: u64,
    forgeries_refused: u64,
    /// The same per era: judged, and verified in full.
    per_era: BTreeMap<Era, (u64, u64)>,
    range_waits: u64,
    most_ahead: u64,
}

struct Peer {
    lead: Lead,
    chain: HeaderHistory,
    /// Headers judged so far.
    next: u64,
    counts: Counts,
}

/// A check to run, and whether it must fail.
struct Pending {
    slot: u64,
    check: Box<CryptoCheck>,
    forged: bool,
}

/// The consensus engine and a ledger at genesis, from the shipped preprod files.
fn preprod_node(dir: &Path) -> super::Node {
    node_of("preprod", dir)
}

/// The consensus engine and a ledger at genesis, from the shipped files of `network`.
pub(super) fn node_of(network: &str, dir: &Path) -> super::Node {
    let shipped = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../config")
        .join(network);
    for f in std::fs::read_dir(shipped).expect("the shipped files of the network") {
        let f = f.expect("a directory entry").path();
        if f.is_file() {
            std::fs::copy(&f, dir.join(f.file_name().expect("a name"))).expect("copy a file");
        }
    }
    let config = crate::config::NodeConfig::load(&dir.join("config.json")).expect("the config");
    try_build_node_with_config(dir, dugite_storage::StorageConfig::default(), config)
        .expect("a node on an empty database")
}

struct Ahead {
    header: BlockHeader,
    era: Era,
    size: u64,
}

fn run_checks(pending: &mut Vec<Pending>, consensus: &OuroborosPraos) {
    let wrong: Vec<String> = pending
        .par_iter()
        .filter_map(
            |p| match (p.check.run(consensus, &KnownProofs::default()), p.forged) {
                (Ok(()), false) | (Err(_), true) => None,
                (Err(e), false) => Some(format!("slot {}: refused: {e}", p.slot)),
                (Ok(()), true) => Some(format!("slot {}: a forged header is accepted", p.slot)),
            },
        )
        .collect();
    assert!(wrong.is_empty(), "{} wrong: {wrong:#?}", wrong.len());
    pending.clear();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a preprod ImmutableDB: set DUGITE_PREPROD_DB"]
async fn real_preprod_headers_are_accepted_at_every_distance() {
    let immutable = database();
    let last_epoch = setting("DUGITE_PREPROD_LAST_EPOCH", 13);
    let sample = setting("DUGITE_PREPROD_SAMPLE", SAMPLE);

    let dir = tempfile::tempdir().expect("tempdir");
    let node = preprod_node(dir.path());
    let mut guard = node.ledger_state.write().await;
    let ledger: &mut LedgerState = &mut guard;
    let consensus = &node.consensus;
    let clock = HeaderClock::of(ledger);
    let k = ledger.security_param;
    assert_eq!(
        (k, clock.forecast_end(Some(SlotNo(86_400)), SlotNo(86_401))),
        (2160, 216_001),
        "preprod's own"
    );

    let mut views = HeaderViews::default();
    let mut peers: Vec<Peer> = [Lead::Headers(1), Lead::Headers(2), Lead::Range]
        .into_iter()
        .map(|lead| Peer {
            lead,
            chain: ledger.header_history(),
            next: 0,
            counts: Counts::default(),
        })
        .collect();

    let stored = dugite_storage::ImmutableDB::open(&immutable).expect("the ImmutableDB opens");
    let mut votes_compared = 0u64;
    let source = blocks_of(immutable);
    // The blocks our ledger has not applied, and their headers: the first is
    // number `applied` of the chain.
    let mut blocks: VecDeque<Block> = VecDeque::new();
    let mut ahead: VecDeque<Ahead> = VecDeque::new();
    let mut applied: u64 = 0;
    let mut ended = false;
    let mut pending: Vec<Pending> = Vec::new();
    // The first epoch and slot of each era, and the blocks after the voting
    // deadline at the intersection its first header was judged from.
    let mut eras: BTreeMap<Era, (u64, u64)> = BTreeMap::new();
    let mut era_seen_from: BTreeMap<Era, (u64, bool)> = BTreeMap::new();
    let mut versions: BTreeMap<u64, u64> = BTreeMap::new();
    let mut states_compared = 0u64;
    let mut since_boundary = 0u64;
    let mut epoch = ledger.epoch.0;
    let started = std::time::Instant::now();

    'chain: loop {
        views.update(ledger, EpochNo(ledger.epoch.0.saturating_sub(1)));
        let intersection = ledger.header_history().current().mark();

        for peer in &mut peers {
            loop {
                if let Lead::Headers(n) = peer.lead {
                    if peer.next >= applied + n {
                        break;
                    }
                }
                let at = usize::try_from(peer.next - applied).expect("an index");
                while !ended && ahead.len() <= at {
                    match source.recv() {
                        Ok(b) => {
                            let size = super::block_header_wire_size(&b)
                                .expect("a header of the chain")
                                .unwrap_or(0);
                            ahead.push_back(Ahead {
                                header: b.header.clone(),
                                era: b.era,
                                size,
                            });
                            blocks.push_back(b);
                        }
                        Err(_) => ended = true,
                    }
                }
                let Some(a) = ahead.get(at) else { break };
                let arrived = Arrived {
                    header: &a.header,
                    era: a.era,
                    size: a.size,
                };
                let slot = a.header.slot;
                let judge = |arrived: &Arrived<'_>| {
                    prepare(
                        &clock,
                        &views,
                        k,
                        consensus,
                        &Chain {
                            intersection,
                            parent: peer.chain.current(),
                        },
                        arrived,
                    )
                };
                let place = || {
                    format!(
                        "{:?} header {} at slot {} (epoch {}, {:?}), ledger at {:?}, {:?}",
                        peer.lead,
                        a.header.block_number.0,
                        slot.0,
                        clock.epoch_of_slot(slot).0,
                        a.era,
                        intersection.tip,
                        intersection.after_voting,
                    )
                };
                let new_epoch = peer.chain.current().epoch(&clock) != clock.epoch_of_slot(slot);
                match judge(&arrived) {
                    Prepared::Wait(Wait::ForecastRange) if peer.lead == Lead::Range => {
                        peer.counts.range_waits += 1;
                        break;
                    }
                    // The chain itself can have a gap longer than the range: then
                    // Haskell waits as well, but only for a header with blocks of
                    // ours still to come before it.
                    Prepared::Wait(w) => {
                        assert!(w == Wait::ForecastRange && at > 0, "{w:?}: {}", place());
                        break;
                    }
                    Prepared::Bad(e) => panic!("refused, {e}: {}", place()),
                    Prepared::OlderEra => peer.counts.older_era += 1,
                    Prepared::Check(check) => {
                        let n = since_boundary + at as u64;
                        if new_epoch
                            || n <= FULL_AFTER_BOUNDARY
                            || a.header.block_number.0.is_multiple_of(sample)
                        {
                            peer.counts.verified += 1;
                            peer.counts.per_era.entry(a.era).or_default().1 += 1;
                            pending.push(Pending {
                                slot: slot.0,
                                check,
                                forged: false,
                            });
                        }
                        // The same header with one bit of its opcert signature
                        // changed, and with one of its KES signature.
                        if new_epoch || a.header.block_number.0 % 1_000 == 0 {
                            for part in 0..2 {
                                let mut header = a.header.clone();
                                let sig = match part {
                                    0 => &mut header.operational_cert.sigma,
                                    _ => &mut header.kes_signature,
                                };
                                sig[0] ^= 1;
                                let forged = Arrived {
                                    header: &header,
                                    era: a.era,
                                    size: a.size,
                                };
                                let Prepared::Check(check) = judge(&forged) else {
                                    panic!("only its signature differs: {}", place());
                                };
                                peer.counts.forgeries_refused += 1;
                                pending.push(Pending {
                                    slot: slot.0,
                                    check,
                                    forged: true,
                                });
                            }
                        }
                    }
                }
                // Its era tag is not in its hash: the same header, tagged with
                // another era, is refused.
                if new_epoch && intersection.tip.is_some() {
                    for era in [Era::Shelley, Era::Alonzo, Era::Babbage, Era::Conway] {
                        if era == a.era {
                            continue;
                        }
                        let tagged = Arrived {
                            header: &a.header,
                            era,
                            size: a.size,
                        };
                        assert!(
                            matches!(judge(&tagged), Prepared::Bad(_)),
                            "accepted with the tag of {era:?}: {}",
                            place()
                        );
                    }
                }
                if peer.lead == Lead::Range {
                    let av = intersection.after_voting;
                    era_seen_from
                        .entry(a.era)
                        .or_insert((av.blocks, av.uncounted.is_none()));
                }
                let extra = extra_entropy(
                    &clock,
                    &views,
                    intersection,
                    peer.chain.current().mark(),
                    slot,
                );
                peer.chain.follow(&clock, a.era, extra, &a.header);
                peer.counts.judged += 1;
                peer.counts.per_era.entry(a.era).or_default().0 += 1;
                peer.next += 1;
                peer.counts.most_ahead = peer.counts.most_ahead.max(peer.next - applied);
            }
        }
        if pending.len() >= 2_000 {
            run_checks(&mut pending, consensus);
        }

        let Some(block) = blocks.pop_front() else {
            assert!(ended);
            break 'chain;
        };
        ahead.pop_front();
        ledger
            .apply_block(&block, BlockValidationMode::ApplyOnly)
            .unwrap_or_else(|e| panic!("slot {}: the ledger refuses it: {e}", block.slot().0));
        applied += 1;
        since_boundary += 1;
        eras.entry(block.era)
            .or_insert((ledger.epoch.0, block.slot().0));
        versions
            .entry(ledger.epochs.protocol_params.protocol_version_major)
            .or_insert(ledger.epoch.0);

        let boundary = ledger.epoch.0 != epoch;
        if boundary {
            epoch = ledger.epoch.0;
            since_boundary = 0;
            eprintln!(
                "epoch {epoch}: {applied} blocks, {:.0} s, range peer {} ahead",
                started.elapsed().as_secs_f64(),
                peers[2].next - applied,
            );
            if epoch > last_epoch {
                break 'chain;
            }
        }
        // The ledger is where the peers' headers already were. The states they
        // built must be its own: nonces, counters, and blocks after the deadline.
        if boundary || since_boundary <= 3 || applied.is_multiple_of(500) {
            let own = ledger.header_history();
            let point = own.current().point();
            // Counted from the store, the blocks after the deadline are the same.
            // A Byron boundary block has no slot of its own there, and no use here.
            if block.era != Era::Byron {
                let mark = own.current().mark();
                let (slot, votes) = (block.slot(), mark.after_voting);
                let counted = stored
                    .count_blocks_in_slot_range(clock.voting_deadline(slot), slot.0)
                    .expect("the index is readable");
                assert_eq!(
                    (votes.blocks, votes.uncounted),
                    (counted as u64, None),
                    "{point}"
                );
                votes_compared += u64::from(counted > 0);
            }
            for peer in &peers {
                let mut chain = peer.chain.clone();
                assert!(
                    chain.rewind(&point),
                    "{:?}: {point} is not in the peer's history",
                    peer.lead
                );
                assert!(
                    chain.current() == own.current(),
                    "{:?} at {point} (epoch {epoch}): the peer's header state\n{:?}\n\
                     is not the ledger's\n{:?}",
                    peer.lead,
                    chain.current(),
                    own.current()
                );
                states_compared += 1;
            }
        }
        for peer in &mut peers {
            peer.chain.trim_before(block.slot());
        }
    }
    run_checks(&mut pending, consensus);

    eprintln!("first epoch and slot of each era: {eras:?}");
    eprintln!("first epoch of each protocol version: {versions:?}");
    eprintln!(
        "blocks after the voting deadline where an era was first judged from: {era_seen_from:?}"
    );
    eprintln!("{states_compared} header states compared with the ledger's");
    for p in &peers {
        eprintln!("{:?}: {:?}", p.lead, p.counts);
        // A run that measured nothing is a failure, for each era of the blocks the
        // ledger applied. Before Babbage a header is held to its envelope and era
        // only.
        assert!(p.counts.judged >= applied, "{:?}", p.lead);
        for era in eras.keys() {
            let (judged, verified) = p.counts.per_era.get(era).copied().unwrap_or_default();
            eprintln!(
                "{:?}, {era}: {judged} headers judged, {verified} verified in full",
                p.lead
            );
            assert!(judged > 0, "{:?}: no {era} header was judged", p.lead);
            assert!(
                *era < Era::Babbage || verified > 0,
                "{:?}: no {era} header was verified in full",
                p.lead
            );
        }
        if eras.keys().any(|e| *e >= Era::Babbage) {
            assert!(p.counts.forgeries_refused > 0, "{:?}", p.lead);
        }
    }
    assert!(epoch > last_epoch, "the database ends in epoch {epoch}");
    assert!(states_compared > 0 && votes_compared > 0);
    assert!(peers[2].counts.range_waits > 0 && peers[2].counts.most_ahead > 1_000);
}
