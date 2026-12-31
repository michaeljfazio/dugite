//! The store beside the blocks of a chain that 12.0.1 nodes made, with the certificates and the
//! endorser blocks of that chain.

use std::collections::HashSet;
use std::path::Path;

use dugite_primitives::hash::Hash32;
use dugite_serialization::supported::for_tests::support_dijkstra;

use super::*;
use crate::chain_db::{ChainDB, ChainDBError};
use crate::write_failure::fault::Step;
use crate::ImmutableConfig;

macro_rules! real {
    ($file:literal) => {
        include_bytes!(concat!(
            "../../../dugite-serialization/tests/fixtures/leios/",
            $file
        ))
        .as_slice()
    };
}

const K: usize = 5;
/// The announcing slot, the certifying slot, the body and the transactions.
const CERTIFIED: [(u64, u64, &[u8], &[u8]); 3] = [
    (40, 51, real!("40.body"), real!("40.txs")),
    (64, 71, real!("64.body"), real!("64.txs")),
    (71, 88, real!("71.body"), real!("71.txs")),
];

struct Stored {
    hash: Hash32,
    prev: Hash32,
    slot: SlotNo,
    number: dugite_primitives::time::BlockNo,
    cbor: &'static [u8],
}

/// The blocks up to slot 200.
fn chain() -> Vec<Stored> {
    let mut rest = include_bytes!(
        "../../../dugite-node/tests/fixtures/cardano-node-12.0.1-leios/blocks-34-1206.cbor"
    )
    .as_slice();
    let mut chain = Vec::new();
    while !rest.is_empty() {
        let mut decoder = minicbor::Decoder::new(rest);
        decoder.skip().unwrap();
        let (cbor, after) = rest.split_at(decoder.position());
        rest = after;
        let block = dugite_serialization::decode_block_minimal(cbor).unwrap();
        if block.slot().0 > 200 {
            break;
        }
        chain.push(Stored {
            hash: *block.hash(),
            prev: *block.prev_hash(),
            slot: block.slot(),
            number: block.block_number(),
            cbor,
        });
    }
    assert!(chain.len() > 25, "control: {}", chain.len());
    chain
}

fn open(dir: &Path, chain: &[Stored]) -> ChainDB {
    let config = ImmutableConfig::default();
    let parents = [chain[0].prev];
    ChainDB::open_with_genesis_parents(dir, &config, K, 10 * K as u64, &parents, |_, _| true)
        .unwrap()
}

fn point((slot, _, body, _): (u64, u64, &[u8], &[u8])) -> LeiosPoint {
    LeiosPoint {
        slot: SlotNo(slot),
        hash: blake2b_256(body),
    }
}

fn put(db: &ChainDB, certified: &[(u64, u64, &[u8], &[u8])]) {
    let store = db.endorser_blocks().unwrap();
    for &eb in certified {
        // One that the ImmutableDB has passed is final.
        if store.is_complete(point(eb)) {
            continue;
        }
        let _ = store.put_body(point(eb), eb.2).unwrap();
        let mut rest = eb.3;
        for (i, reference) in check_body(point(eb), eb.2).unwrap().iter().enumerate() {
            let (tx, after) = rest.split_at(reference.size as usize);
            let _ = store.put_transactions(point(eb), &[(i, tx)]).unwrap();
            rest = after;
        }
    }
}

fn add(db: &mut ChainDB, chain: &[Stored]) {
    for b in chain {
        if !db.has_block(&b.hash) {
            db.add_block(b.hash, b.slot, b.number, b.prev, b.cbor.to_vec())
                .unwrap();
        }
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// Which of [`CERTIFIED`] are final.
fn finals(db: &ChainDB) -> [bool; 3] {
    let files = db.endorser_blocks().unwrap().files.lock();
    CERTIFIED.map(|eb| files.immutable.holds(point(eb)).unwrap())
}

fn final_slot(db: &ChainDB) -> u64 {
    let tip = db.get_immutable_tip_point();
    tip.and_then(|tip| tip.slot()).map_or(0, |slot| slot.0)
}

fn copy(db: &mut ChainDB) -> Result<(), ChainDBError> {
    while db.shown().flush_to_immutable_batch(3)? > 0 {}
    Ok(())
}

#[test]
fn headers_say_what_they_announce_and_certify() {
    let _support = support_dijkstra();
    let mut certified = Vec::new();
    let mut before = InHeader::default();
    for block in chain() {
        let says = InHeader::of(block.cbor).unwrap();
        if says.certifies {
            certified.push((before.announces.unwrap(), block.slot.0));
        }
        before = says;
    }
    assert_eq!(certified, CERTIFIED.map(|eb| (point(eb), eb.1)));
    assert_eq!(InHeader::of(&[0x82, 0x07, 0xff]), Ok(InHeader::default()));
    assert!(InHeader::of(&[0x82, 0x08, 0xff]).is_err());
}

/// The blocks that are copied to the ImmutableDB have their endorser blocks there. The volatile
/// ones go with the garbage collection.
#[test]
fn an_endorser_block_becomes_final_with_the_block_that_certifies_it() {
    let _support = support_dijkstra();
    let chain = chain();
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(dir.path(), &chain);
    put(&db, &CERTIFIED);
    for block in &chain {
        add(&mut db, std::slice::from_ref(block));
        copy(&mut db).unwrap();
        let tip = final_slot(&db);
        assert_eq!(finals(&db), CERTIFIED.map(|eb| eb.1 <= tip), "{tip}");
    }
    assert!(final_slot(&db) > 100, "control");
    let volatile = |db: &ChainDB| {
        let files = db.endorser_blocks().unwrap().files.lock();
        files.volatile.complete_points(SlotNo(0)).len()
    };
    db.gc_volatile();
    assert_eq!(volatile(&db), 0, "expired");
    drop(db);
    let db = open(dir.path(), &chain);
    assert_eq!((finals(&db), volatile(&db)), ([true; 3], 0));
}

/// A power cut takes what is not synced. So a volatile endorser block stays until the blocks after
/// it are durable in the ImmutableDB.
#[test]
fn an_old_endorser_block_goes_only_when_the_final_blocks_are_durable() {
    let _support = support_dijkstra();
    let chain = chain();
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(dir.path(), &chain);
    put(&db, &CERTIFIED);
    add(&mut db, &chain);
    copy(&mut db).unwrap();
    let volatile = |db: &ChainDB| {
        let files = db.endorser_blocks().unwrap().files.lock();
        CERTIFIED.map(|eb| files.volatile.holds(point(eb)))
    };
    fault::arm(Step::ImmutableSync, libc::EIO);
    db.gc_volatile();
    fault::disarm();
    assert_eq!(volatile(&db), [true; 3]);
    assert!(db.storage_failure().borrow().is_some(), "control");
    drop(db);
    let mut db = open(dir.path(), &chain);
    db.gc_volatile();
    assert_eq!(volatile(&db), [false; 3]);
}

/// As cardano-node: at the start the stored chain is cut before the first block whose endorser
/// block is not there, and goes on from there. After a clean stop only the last chunk is looked
/// at, and not its first block.
#[test]
fn a_start_cuts_the_chain_before_a_block_without_its_endorser_block() {
    let _support = support_dijkstra();
    let chain = chain();
    let filled = tempfile::tempdir().unwrap();
    let mut db = open(filled.path(), &chain);
    put(&db, &CERTIFIED);
    add(&mut db, &chain);
    copy(&mut db).unwrap();
    let end = final_slot(&db);
    db.persist().unwrap();
    drop(db);
    let before = |slot: u64| {
        let blocks = chain.iter().map(|b| b.slot.0);
        blocks.filter(|s| *s < slot).max().unwrap()
    };
    // The chunks have 50 slots.
    assert!(end >= 100, "control: {end}");
    let deleted = |leios: &Path| std::fs::remove_dir_all(leios.join("immutable")).unwrap();
    let third = |leios: &Path| {
        let path = leios.join("immutable/00001.index");
        let mut index = std::fs::read(&path).unwrap();
        assert_eq!(index.len(), 128, "control");
        index[64 + 20] ^= 1;
        std::fs::write(path, index).unwrap();
    };
    type Damage<'a> = &'a dyn Fn(&Path);
    let cases: [(Damage, bool, bool, u64); 5] = [
        // The last chunk certifies nothing.
        (&deleted, true, false, end),
        // The chain ends in the chunk with two certificates.
        (&deleted, true, true, before(71)),
        (&third, true, true, before(88)),
        (&deleted, false, false, before(51)),
        (&third, false, false, before(88)),
    ];
    for (n, (damage, clean, shorter, ends)) in cases.into_iter().enumerate() {
        let dir = tempfile::tempdir().unwrap();
        copy_dir(filled.path(), dir.path());
        let immutable = dir.path().join("immutable");
        if shorter {
            for entry in std::fs::read_dir(&immutable).unwrap() {
                let path = entry.unwrap().path();
                let stem = path.file_stem().unwrap().to_str().unwrap();
                if stem.parse::<u64>().is_ok_and(|chunk| chunk > 1) {
                    std::fs::remove_file(path).unwrap();
                }
            }
        }
        let marker = immutable.join("clean");
        assert!(marker.exists(), "control");
        if !clean {
            std::fs::remove_file(marker).unwrap();
        }
        damage(&dir.path().join("leios"));
        let mut db = open(dir.path(), &chain);
        assert_eq!(final_slot(&db), ends, "case {n}");
        // The next blocks come again with their endorser blocks.
        if ends < end {
            put(&db, &CERTIFIED);
            add(&mut db, &chain);
            copy(&mut db).unwrap();
            assert_eq!(final_slot(&db), end, "case {n}");
            assert!(finals(&db)[2], "case {n}");
        }
    }
}

/// An endorser block that cannot be looked for now is not missing: the start stops, and neither the
/// chain nor the endorser blocks lose anything.
#[test]
fn a_start_that_cannot_look_for_an_endorser_block_cuts_nothing() {
    let _support = support_dijkstra();
    let chain = chain();
    for clean in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut db = open(dir.path(), &chain);
        put(&db, &CERTIFIED);
        add(&mut db, &chain);
        copy(&mut db).unwrap();
        let end = final_slot(&db);
        db.persist().unwrap();
        drop(db);
        if !clean {
            std::fs::remove_file(dir.path().join("immutable/clean")).unwrap();
        }
        let data = dir.path().join("leios/immutable/00001.eb");
        let aside = data.with_extension("aside");
        std::fs::rename(&data, &aside).unwrap();
        std::os::unix::fs::symlink(&data, &data).unwrap();
        let config = ImmutableConfig::default();
        let parents = [chain[0].prev];
        let error =
            ChainDB::open_with_genesis_parents(dir.path(), &config, K, 50, &parents, |_, _| true);
        let error = error.err().expect("the start stops").to_string();
        assert!(error.contains("cannot be read"), "{error}");
        std::fs::rename(&aside, &data).unwrap();
        let db = open(dir.path(), &chain);
        assert_eq!((final_slot(&db), finals(&db)), (end, [true; 3]));
    }
}

/// Which of [`CERTIFIED`] are not deleted to make room.
fn certified(db: &ChainDB) -> [bool; 3] {
    let files = db.endorser_blocks().unwrap().files.lock();
    CERTIFIED.map(|eb| files.volatile.is_certified(point(eb)))
}

/// That a stored block claims a certificate certifies nothing: somebody has to verify it. The
/// blocks of the selected chain are validated, so a start need not.
#[test]
fn only_the_selected_chain_certifies_at_a_start() {
    let _support = support_dijkstra();
    let chain = chain();
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(dir.path(), &chain);
    put(&db, &CERTIFIED[..2]);
    add(&mut db, &chain);
    assert_eq!(certified(&db), [false; 3]);
    drop(db);
    let db = open(dir.path(), &chain);
    assert_eq!(db.get_tip_info().unwrap().0 .0, 71, "control");
    assert_eq!(certified(&db), [true, true, false]);
}

/// Nothing is copied from the first block on that lacks its endorser block, and nothing after it
/// ever can be: the ChainDB is not written any more, and says why.
#[test]
fn a_block_without_its_endorser_block_does_not_become_final() {
    let _support = support_dijkstra();
    let chain = chain();
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(dir.path(), &chain);
    put(&db, &CERTIFIED);
    add(&mut db, &chain);
    let store = db.endorser_blocks().unwrap().clone();
    let lost = point(CERTIFIED[1]);
    store.files.lock().volatile.delete(lost).unwrap();
    let error = copy(&mut db).unwrap_err().to_string();
    assert!(error.contains("is not complete"), "{error}");
    assert!(!finals(&db)[1]);
    assert!(final_slot(&db) < 71);
    let stopped = db.storage_failure().borrow().clone().unwrap().to_string();
    let hash = point(CERTIFIED[1]).hash.to_hex();
    assert!(stopped.contains(&hash), "{stopped}");
}

/// The stored chain is selected up to the first block that waits. So a block becomes final only
/// when k blocks after it can be applied.
#[test]
fn a_start_selects_the_stored_chain_up_to_the_first_block_that_waits() {
    let _support = support_dijkstra();
    let chain = chain();
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(dir.path(), &chain);
    add(&mut db, &chain);
    let last = chain.last().unwrap().hash;
    for (n, eb) in CERTIFIED.into_iter().enumerate() {
        drop(db);
        db = open(dir.path(), &chain);
        assert!(db.has_block(&last));
        let (tip, _, _) = db.get_tip_info().unwrap();
        assert_eq!(tip.0, eb.0, "the announcing block");
        assert_eq!(
            certified(&db),
            [0, 1, 2].map(|i| i < n),
            "of the selected chain"
        );
        copy(&mut db).unwrap();
        assert!(final_slot(&db) < eb.0);
        put(&db, &CERTIFIED[n..=n]);
    }
    drop(db);
    let mut db = open(dir.path(), &chain);
    assert_eq!(db.get_tip_info().unwrap().1, last);
    copy(&mut db).unwrap();
    assert_eq!(finals(&db), [true; 3]);
}

/// The bytes that cardano-node 12.0.1 sends to a client over LocalChainSync, for each block that
/// certifies an endorser block. The others are sent as they are stored.
#[test]
fn a_client_gets_the_transactions_of_the_endorser_block_in_the_block() {
    let _support = support_dijkstra();
    let chain = chain();
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(dir.path(), &chain);
    let sent = [real!("51.client"), real!("71.client"), real!("88.client")];
    for part in 0..3 {
        add(&mut db, &chain);
        for (eb, sent) in CERTIFIED.into_iter().zip(sent).skip(part) {
            let block = chain.iter().find(|b| b.slot.0 == eb.1).unwrap();
            let missing = db.for_clients(block.cbor.to_vec()).unwrap_err().to_string();
            assert!(missing.contains("is not complete"), "{missing}");
            assert_ne!(sent, block.cbor);
        }
        put(&db, &CERTIFIED[part..=part]);
    }
    for block in &chain {
        let certified = CERTIFIED.iter().position(|eb| eb.1 == block.slot.0);
        let sent = certified.map_or(block.cbor, |n| sent[n]);
        let ours = db.for_clients(block.cbor.to_vec()).unwrap();
        assert!(ours == sent, "slot {}", block.slot);
    }
}

/// The endorser blocks of the certificates that are to be verified.
fn uncertain(db: &ChainDB) -> HashSet<LeiosPoint> {
    let blocks = db.uncertain_certificates();
    blocks.iter().map(|b| b.certifies).collect()
}

/// Also a block that extends the selected chain.
#[test]
fn a_block_that_waits_is_stored_and_not_selected() {
    let _support = support_dijkstra();
    let chain = chain();
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(dir.path(), &chain);
    let hashes = |slot| chain.iter().find(|b| b.slot.0 == slot).unwrap().hash;
    let certifying = CERTIFIED.map(|eb| hashes(eb.1));
    add(&mut db, &chain);
    assert_eq!(db.parked(), HashSet::from(certifying));
    let awaited = CERTIFIED.map(point);
    assert_eq!(uncertain(&db), HashSet::from(awaited));
    assert_eq!(db.get_tip_info().unwrap().0 .0, 40);
    assert!(!db.has_unselected_certifying_block());
    put(&db, &CERTIFIED[..1]);
    assert_eq!(db.parked(), HashSet::from([certifying[1], certifying[2]]));
    // The first one is complete, and nobody has verified its certificate.
    assert_eq!(uncertain(&db), HashSet::from(awaited));
    let store = Arc::clone(db.endorser_blocks().unwrap());
    store.certify(awaited[0]);
    let awaited = [awaited[1], awaited[2]];
    assert_eq!(uncertain(&db), HashSet::from(awaited));
    assert!(db.has_unselected_certifying_block());
    drop(db);
    let db = open(dir.path(), &chain);
    assert_eq!(db.get_tip_info().unwrap().0 .0, 64);
    assert!(!db.has_unselected_certifying_block());
}

/// The first block after the ImmutableDB waits, so nothing after it is selected.
#[test]
fn a_start_selects_nothing_if_the_first_block_waits() {
    let _support = support_dijkstra();
    let chain = chain();
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(dir.path(), &chain);
    put(&db, &CERTIFIED);
    for block in &chain {
        add(&mut db, std::slice::from_ref(block));
        copy(&mut db).unwrap();
        if final_slot(&db) == 40 {
            break;
        }
    }
    assert_eq!(final_slot(&db), 40, "control");
    let store = db.endorser_blocks().unwrap().clone();
    store
        .files
        .lock()
        .volatile
        .delete(point(CERTIFIED[0]))
        .unwrap();
    drop((store, db));
    let db = open(dir.path(), &chain);
    assert_eq!(db.get_tip_info().unwrap().0 .0, 40);
    assert_eq!(db.volatile_selected_chain_count(), 0);
}

/// The announcement is not known without the predecessor.
#[test]
fn a_block_without_its_predecessor_waits() {
    let _support = support_dijkstra();
    let chain = chain();
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(dir.path(), &chain);
    put(&db, &CERTIFIED);
    let at = |slot| chain.iter().position(|b| b.slot.0 == slot).unwrap();
    add(&mut db, &chain[at(51)..=at(51)]);
    assert_eq!(db.parked(), HashSet::from([chain[at(51)].hash]));
    add(&mut db, &chain[..at(51)]);
    assert_eq!(db.parked(), HashSet::new());
}

/// The node dies at each write of the copy in turn. A final block always has its endorser block,
/// and the next run ends as if nothing had been.
#[test]
fn a_kill_while_blocks_become_final_leaves_none_without_its_endorser_block() {
    let _support = support_dijkstra();
    let chain = chain();
    let filled = tempfile::tempdir().unwrap();
    let mut db = open(filled.path(), &chain);
    put(&db, &CERTIFIED);
    add(&mut db, &chain);
    drop(db);
    for step in [Step::Leios, Step::ImmutableAppend, Step::ImmutableSync] {
        let mut kills = 0;
        loop {
            let dir = tempfile::tempdir().unwrap();
            copy_dir(filled.path(), dir.path());
            let mut db = open(dir.path(), &chain);
            fault::arm_after(step, libc::EIO, kills);
            let result = copy(&mut db);
            db.gc_volatile();
            drop(db);
            fault::disarm();

            let mut db = open(dir.path(), &chain);
            let tip = final_slot(&db);
            let expected = CERTIFIED.map(|eb| eb.1 <= tip);
            assert_eq!(finals(&db), expected, "{step:?} {kills}, tip {tip}");
            put(&db, &CERTIFIED);
            add(&mut db, &chain);
            copy(&mut db).unwrap();
            assert_eq!(finals(&db), [true; 3], "{step:?} {kills}");
            if result.is_ok() {
                break;
            }
            kills += 1;
        }
        assert!(kills > 0, "control: {step:?}");
    }
}
