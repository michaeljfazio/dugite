use std::collections::BTreeMap;

use dugite_primitives::hash::Hash32;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use super::contract_tests::{example, keeps_the_contract, Example};
use super::*;
use crate::write_failure::fault::Step;

const CHUNK: u64 = 10;
const ROOM: Limits = Limits {
    bytes: 1 << 20,
    files: 100,
};

fn open_at(dir: &Path, tip: Option<u64>, limits: Limits) -> Arc<LeiosDb> {
    let tip = tip.map(SlotNo);
    let finals = Finals::open(dir, CHUNK).expect("opens");
    LeiosDb::open(dir, tip, finals, limits, StopState::new()).expect("opens")
}

fn open(dir: &Path, tip: u64) -> Arc<LeiosDb> {
    open_at(dir, Some(tip), ROOM)
}

fn volatile_file(dir: &Path, eb: &Example) -> PathBuf {
    let name = format!("{}-{}.eb", eb.point.slot.0, eb.point.hash.to_hex());
    dir.join("leios/volatile").join(name)
}

#[test]
fn the_one_in_files_keeps_the_contract() {
    let dirs = std::cell::RefCell::new(Vec::new());
    keeps_the_contract(&|| {
        let dir = tempfile::tempdir().unwrap();
        let db = open_at(dir.path(), None, ROOM);
        dirs.borrow_mut().push(dir);
        Box::new(Shared(db))
    });
}

/// [`LeiosDb::open`] gives an `Arc`.
struct Shared(Arc<LeiosDb>);

impl EndorserBlocks for Shared {
    fn put_body(&self, point: LeiosPoint, body: &[u8]) -> Result<Progress, EbStoreError> {
        self.0.put_body(point, body)
    }
    fn put_transactions(
        &self,
        point: LeiosPoint,
        transactions: &[(usize, &[u8])],
    ) -> Result<Progress, EbStoreError> {
        self.0.put_transactions(point, transactions)
    }
    fn body(&self, point: LeiosPoint) -> Result<Option<Vec<u8>>, EbStoreError> {
        self.0.body(point)
    }
    fn transactions(
        &self,
        point: LeiosPoint,
        indices: &[usize],
    ) -> Result<Option<Vec<Vec<u8>>>, EbStoreError> {
        self.0.transactions(point, indices)
    }
    fn missing(&self, point: LeiosPoint) -> Option<Vec<usize>> {
        self.0.missing(point)
    }
    fn closure(&self, point: LeiosPoint) -> Result<Option<Closure>, EbStoreError> {
        self.0.closure(point)
    }
    fn is_complete(&self, point: LeiosPoint) -> bool {
        self.0.is_complete(point)
    }
    fn complete_points(&self, from: SlotNo) -> Vec<LeiosPoint> {
        self.0.complete_points(from)
    }
}

/// On a network without Leios nothing is made in the database's directory.
#[test]
fn an_empty_store_has_no_files() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_at(dir.path(), None, ROOM);
    assert_eq!(db.collect(9), Ok(0));
    assert_eq!(db.promote(&[]), Ok(()));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

/// Random calls, restarts among them, against what they should leave.
#[test]
fn any_order_of_calls_and_restarts_leaves_what_was_stored() {
    let mut finals = 0;
    for seed in 0..60 {
        let mut rng = StdRng::seed_from_u64(seed);
        let dir = tempfile::tempdir().unwrap();
        let ebs = Vec::from_iter((1..=12).map(|i| {
            let count = rng.random_range(1..6);
            let sizes = Vec::from_iter((0..count).map(|_| rng.random_range(1..200)));
            example(i * 3, i as u8, &sizes)
        }));
        let mut tip = 0;
        let mut db = open(dir.path(), tip);
        // Which transactions are stored; final ones have all.
        let mut stored: BTreeMap<usize, Vec<bool>> = BTreeMap::new();
        let mut promoted = std::collections::BTreeSet::new();
        for _ in 0..120 {
            let i = rng.random_range(0..ebs.len());
            let eb = &ebs[i];
            match rng.random_range(0..10) {
                0..=1 => {
                    let result = db.put_body(eb.point, &eb.body);
                    if !stored.contains_key(&i) && eb.point.slot.0 < tip {
                        assert_eq!(result, Err(EbStoreError::TooOld));
                    } else {
                        assert!(result.is_ok());
                        stored.entry(i).or_insert(vec![false; eb.txs.len()]);
                    }
                }
                2..=6 => {
                    let Some(marks) = stored.get_mut(&i) else {
                        continue;
                    };
                    let index = rng.random_range(0..eb.txs.len());
                    marks[index] = true;
                    let complete = eb.put(&*db, &[index]) == Progress::Complete;
                    assert_eq!(complete, marks.iter().all(|m| *m));
                }
                7 if promoted.last().is_none_or(|last| i > *last) => {
                    let result = db.promote(&[eb.point]);
                    if stored.get(&i).is_some_and(|marks| marks.iter().all(|m| *m)) {
                        assert_eq!(result, Ok(()));
                        promoted.insert(i);
                        tip = eb.point.slot.0 + 1;
                        db.set_final(SlotNo(tip));
                    } else {
                        assert_eq!(result, Err(EbStoreError::NotComplete(eb.point)));
                    }
                }
                8 => {
                    db.collect(100).unwrap();
                    stored.retain(|i, _| ebs[*i].point.slot.0 >= tip || promoted.contains(i));
                }
                9 => db = open(dir.path(), tip),
                _ => {}
            }
            for (i, eb) in ebs.iter().enumerate() {
                let missing = stored.get(&i).map(|marks| {
                    let missing = marks.iter().enumerate().filter(|(_, m)| !**m);
                    Vec::from_iter(missing.map(|(i, _)| i))
                });
                assert_eq!(db.missing(eb.point), missing, "seed {seed}, {i}");
                let complete = missing.is_some_and(|missing| missing.is_empty());
                assert_eq!(db.is_complete(eb.point), complete, "seed {seed}, {i}");
                if !promoted.contains(&i) {
                    let volatile = db.is_complete_and_volatile(eb.point);
                    assert_eq!(volatile, complete, "seed {seed}, {i}");
                }
                if complete {
                    eb.assert_is_in(&*db);
                }
            }
        }
        finals += promoted.len();
    }
    assert!(finals > 30, "control: {finals}");
}

/// Everything that writes, in two chunks.
fn story(db: &LeiosDb, ebs: &[Example]) -> Result<(), EbStoreError> {
    for eb in ebs {
        let _ = db.put_body(eb.point, &eb.body)?;
        let _ = db.put_transactions(eb.point, &[(1, &eb.txs[1])])?;
        let _ = db.put_transactions(eb.point, &[(0, &eb.txs[0]), (2, &eb.txs[2])])?;
    }
    let points = Vec::from_iter(ebs.iter().map(|eb| eb.point));
    db.promote(&points[..1])?;
    db.promote(&points[1..3])?;
    db.set_final(SlotNo(points[2].slot.0 + 1));
    while db.collect(2)? > 0 {}
    Ok(())
}

/// The process dies before, and in the middle of, each change to the files in turn. Afterwards
/// nothing wrong is there, what was final still is, and the same calls end as if nothing had been.
#[test]
fn a_kill_at_any_write_loses_nothing_that_is_final() {
    let ebs = [3, 5, 14, 17].map(|slot| example(slot, slot as u8, &[40, 90, 7]));
    let mut kills = 0;
    let mut kept = [false; 2];
    loop {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path(), 0);
        fault::arm_after(Step::Leios, libc::EIO, kills);
        let result = story(&db, &ebs);
        let (promoted, tip) = {
            let files = db.files.lock();
            let promoted = ebs
                .iter()
                .filter(|eb| files.immutable.holds(eb.point) == Ok(true));
            let promoted = Vec::from_iter(promoted.map(|eb| eb.point));
            (promoted, files.final_slot.0)
        };
        drop(db);
        fault::disarm();
        // The blocks that certify what was promoted had been written, or not one of them.
        for tip in [tip, promoted.last().map_or(0, |last| last.slot.0 + 1)] {
            let copy = tempfile::tempdir().unwrap();
            copy_all(dir.path(), copy.path());
            let db = open(copy.path(), tip);
            for eb in &ebs {
                if db.is_complete(eb.point) {
                    eb.assert_is_in(&*db);
                } else if let Some(body) = db.body(eb.point).unwrap() {
                    assert_eq!(body, eb.body);
                }
                let is_final = promoted.contains(&eb.point) && eb.point.slot.0 < tip;
                let files = db.files.lock();
                assert_eq!(
                    files.immutable.holds(eb.point),
                    Ok(is_final),
                    "kill {kills}"
                );
                kept[usize::from(is_final)] = true;
            }
            for (i, eb) in ebs.iter().enumerate() {
                // What the ImmutableDB has passed is gone or final.
                if eb.point.slot.0 >= tip {
                    eb.put_all(&*db);
                }
                if i < 3 && !db.is_complete(eb.point) {
                    panic!("kill {kills}: endorser block {i} is lost");
                }
            }
            let points = Vec::from_iter(ebs[..3].iter().map(|eb| eb.point));
            assert_eq!(db.promote(&points), Ok(()));
            db.set_final(SlotNo(15));
            db.collect(9).unwrap();
            drop(db);
            let db = open(copy.path(), 15);
            for eb in &ebs {
                eb.assert_is_in(&*db);
            }
            assert_eq!(db.files.lock().volatile.complete_points(SlotNo(0)).len(), 1);
        }
        match result {
            Ok(()) => break,
            Err(EbStoreError::Stopped(_)) => kills += 1,
            Err(e) => panic!("{e}"),
        }
    }
    assert!(kills > 50, "control: {kills}");
    assert_eq!(kept, [true; 2], "control");
}

fn copy_all(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for path in files_in(from).unwrap() {
        let to = to.join(path.file_name().unwrap());
        match path.is_dir() {
            true => copy_all(&path, &to),
            false => drop(std::fs::copy(&path, &to).unwrap()),
        }
    }
}

/// The kill is before the blocks are copied: the final endorser blocks without them go, and the
/// volatile ones are still there.
#[test]
fn a_final_endorser_block_without_its_block_goes_at_the_start() {
    let dir = tempfile::tempdir().unwrap();
    let ebs = [3, 5, 14].map(|slot| example(slot, slot as u8, &[40, 90, 7]));
    let db = open(dir.path(), 0);
    ebs.iter().for_each(|eb| eb.put_all(&*db));
    let points = Vec::from_iter(ebs.iter().map(|eb| eb.point));
    db.promote(&points).unwrap();
    drop(db);
    // At the slot of the tip too: the block there announces it, and none certifies it yet.
    let db = open(dir.path(), 5);
    let held = points.iter().map(|p| db.files.lock().immutable.holds(*p));
    assert_eq!(Vec::from_iter(held), [Ok(true), Ok(false), Ok(false)]);
    ebs.iter().for_each(|eb| eb.assert_is_in(&*db));
    db.promote(&points[1..]).unwrap();
    ebs.iter().for_each(|eb| eb.assert_is_in(&*db));
    // An empty ImmutableDB has none.
    drop(db);
    let db = open_at(dir.path(), None, ROOM);
    assert_eq!(db.files.lock().immutable.holds(points[0]), Ok(false));
}

#[test]
fn final_endorser_blocks_come_in_order_and_only_when_complete() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path(), 0);
    let [a, b, c, d] = [3, 5, 6, 7].map(|slot| example(slot, slot as u8, &[40, 90]));
    for eb in [&a, &b, &d] {
        eb.put_all(&*db);
    }
    let _ = db.put_body(c.point, &c.body).unwrap();
    let not_complete = Err(EbStoreError::NotComplete(c.point));
    assert_eq!(db.promote(&[b.point, c.point]), not_complete);
    assert_eq!(db.files.lock().immutable.holds(b.point), Ok(false), "none");
    assert_eq!(db.stop.cause(), None);
    assert_eq!(db.promote(&[b.point]), Ok(()));
    assert_eq!(db.promote(&[b.point, d.point]), Ok(()), "again is no error");
    assert_eq!(
        db.promote(&[a.point]),
        Err(EbStoreError::OutOfOrder(a.point))
    );
}

/// `gcLeiosVolatileUpTo`, with the ImmutableDB's tip at slot 6.
#[test]
fn an_endorser_block_that_no_block_certifies_expires() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path(), 0);
    let ebs = [2, 3, 5, 6, 9].map(|slot| example(slot, slot as u8, &[40, 90]));
    ebs.iter().for_each(|eb| eb.put_all(&*db));
    db.certify(ebs[1].point);
    db.promote(&[ebs[1].point]).unwrap();
    assert_eq!(db.collect(9), Ok(0), "nothing is final");
    db.set_final(SlotNo(6));
    assert_eq!(db.collect(2), Ok(2));
    assert_eq!(db.collect(2), Ok(1));
    assert_eq!(db.collect(2), Ok(0));
    for db in [db, open(dir.path(), 6)] {
        let there = ebs.iter().map(|eb| db.is_complete(eb.point));
        assert_eq!(Vec::from_iter(there), [false, true, false, true, true]);
        ebs[1].assert_is_in(&*db);
        // It does not come back.
        let late = db.put_body(ebs[2].point, &ebs[2].body);
        assert_eq!(late, Err(EbStoreError::TooOld));
        assert_eq!(
            db.put_body(ebs[1].point, &ebs[1].body),
            Ok(Progress::Complete)
        );
        assert_eq!(
            db.put_body(ebs[3].point, &ebs[3].body),
            Ok(Progress::Complete)
        );
    }
}

#[test]
fn what_no_block_certifies_is_limited_and_the_oldest_goes() {
    let ebs = [2, 3, 5, 6, 9].map(|slot| example(slot, slot as u8, &[1000]));
    let size = 24 + ebs[0].body.len() as u64 + 1 + 1000;
    let (bytes, files) = (3 * size, 3);
    for limits in [
        Limits { bytes, files: 100 },
        Limits {
            bytes: 1 << 30,
            files,
        },
    ] {
        let dir = tempfile::tempdir().unwrap();
        let db = open_at(dir.path(), None, limits);
        ebs[1..4].iter().for_each(|eb| eb.put_all(&*db));
        assert_eq!(
            db.put_body(ebs[0].point, &ebs[0].body),
            Err(EbStoreError::Full)
        );
        let there = |db: &LeiosDb| Vec::from_iter(ebs.iter().map(|eb| db.is_complete(eb.point)));
        assert_eq!(there(&db), [false, true, true, true, false], "nothing went");
        ebs[4].put_all(&*db);
        assert_eq!(there(&db), [false, false, true, true, true]);
        // There is always room for one that a block certifies, and it stays.
        for eb in [&ebs[0], &ebs[2]] {
            db.certify(eb.point);
            eb.put_all(&*db);
        }
        ebs[1].put_all(&*db);
        assert_eq!(there(&db), [true; 5]);
        let newer = [20, 21, 22].map(|slot| example(slot, slot as u8, &[1000]));
        newer.iter().for_each(|eb| eb.put_all(&*db));
        assert_eq!(there(&db), [true, false, true, false, false]);
        // The limit holds after a restart, too.
        let db = open_at(dir.path(), None, limits);
        example(23, 23, &[1000]).put_all(&*db);
        assert_eq!(there(&db), [false; 5]);
    }
    // Larger than the whole room, and nothing goes for it.
    let dir = tempfile::tempdir().unwrap();
    let db = open_at(dir.path(), None, Limits { bytes, files });
    ebs[4].put_all(&*db);
    let large = example(10, 1, &[4000]);
    assert_eq!(
        db.put_body(large.point, &large.body),
        Err(EbStoreError::Full)
    );
    assert!(db.is_complete(ebs[4].point));
}

/// The failure stops every other write, and names itself. What was stored is still there.
/// Also one that a stored block certifies, for which the limits do not hold.
#[test]
fn what_no_protocol_parameters_allow_is_refused() {
    let body = |last: u32| {
        let references = [(1, u32::MAX - 9), (2, last)].map(|(i, size)| EbReference {
            tx_hash: Hash32::from_bytes([i; 32]),
            size,
        });
        let body = dugite_serialization::leios::encode_endorser_block(&references);
        let (slot, hash) = (SlotNo(5), blake2b_256(&body));
        (LeiosPoint { slot, hash }, body)
    };
    let (point, large) = body(9);
    assert_eq!(check_body(point, &large).unwrap().len(), 2);
    let (point, too_large) = body(10);
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path(), 0);
    db.certify(point);
    let refused = Err(EbStoreError::TooLarge(1 << 32));
    assert_eq!(db.put_body(point, &too_large), refused);
    assert!(!dir.path().join("leios").exists());
}

#[test]
fn a_full_disk_stops_the_node_and_loses_nothing() {
    let ebs = [3, 5].map(|slot| example(slot, slot as u8, &[40, 90]));
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path(), 0);
    ebs[0].put_all(&*db);
    fault::arm(Step::Leios, libc::ENOSPC);
    let failed = db.put_body(ebs[1].point, &ebs[1].body);
    fault::disarm();
    let Err(EbStoreError::Stopped(cause)) = failed else {
        panic!("{failed:?}");
    };
    assert!(cause.write_failure().unwrap().disk_full());
    assert!(!cause.requires_recovery());
    assert_eq!(db.stop.cause(), Some(cause.clone()));
    let stopped = Err(EbStoreError::Stopped(cause));
    assert_eq!(db.put_body(ebs[1].point, &ebs[1].body), stopped);
    assert_eq!(
        db.promote(&[ebs[0].point]).map(|()| Progress::Complete),
        stopped
    );
    assert_eq!(db.collect(1).map(|_| Progress::Complete), stopped);
    ebs[0].assert_is_in(&*db);
    let db = open(dir.path(), 0);
    ebs[0].assert_is_in(&*db);
    ebs[1].put_all(&*db);
}

fn flip(path: &Path, at: usize) {
    let mut bytes = std::fs::read(path).unwrap();
    bytes[at] ^= 1;
    std::fs::write(path, bytes).unwrap();
}

#[test]
fn a_damaged_volatile_file_is_noticed_and_fetched_again() {
    let eb = example(3, 1, &[40, 90, 7]);
    let marks = 24 + eb.body.len();
    let dir = tempfile::tempdir().unwrap();
    let path = volatile_file(dir.path(), &eb);
    // The second transaction.
    for read_all in [true, false] {
        let db = open(dir.path(), 0);
        eb.put_all(&*db);
        flip(&path, marks + 3 + 40 + 5);
        if read_all {
            assert_eq!(db.closure(eb.point), Ok(None));
        } else {
            assert_eq!(db.transactions(eb.point, &[0, 1]), Ok(None));
        }
        for db in [db, open(dir.path(), 0)] {
            assert_eq!(db.missing(eb.point), Some(vec![1]));
            assert!(!db.is_complete(eb.point));
        }
        let db = open(dir.path(), 0);
        assert_eq!(eb.put(&*db, &[1]), Progress::Complete);
        eb.assert_is_in(&*db);
    }
    // The body, the header, and the length.
    let db = open(dir.path(), 0);
    flip(&path, 30);
    assert_eq!(db.closure(eb.point), Ok(None));
    assert_eq!(db.missing(eb.point), None);
    assert!(!path.exists());
    for at in [0, 9, 14, 20] {
        eb.put_all(&*open(dir.path(), 0));
        flip(&path, at);
        assert_eq!(open(dir.path(), 0).missing(eb.point), None, "{at}");
        assert!(!path.exists());
    }
    eb.put_all(&*open(dir.path(), 0));
    let bytes = std::fs::read(&path).unwrap();
    std::fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
    assert_eq!(open(dir.path(), 0).missing(eb.point), None);
}

/// While something is written. If this asks for the files, it never ends.
#[test]
fn whoever_makes_a_block_does_not_wait_for_the_files() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path(), 0);
    let [whole, part] = [3, 4].map(|slot| example(slot, slot as u8, &[40, 90]));
    whole.put_all(&*db);
    let _ = db.put_body(part.point, &part.body).unwrap();
    let _ = part.put(&*db, &[0]);
    let files = db.files.lock();
    assert!(db.is_complete_and_volatile(whole.point));
    assert!(!db.is_complete_and_volatile(part.point));
    drop(files);
}

/// The blocks that certify it are final, so there is nothing to fall back to.
#[test]
fn a_damaged_final_endorser_block_is_an_error() {
    let eb = example(13, 1, &[40, 90, 7]);
    for at in [3, eb.body.len() + 50] {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path(), 0);
        eb.put_all(&*db);
        db.promote(&[eb.point]).unwrap();
        db.set_final(SlotNo(14));
        db.collect(1).unwrap();
        eb.assert_is_in(&*db);
        let all = Ok(Some(eb.txs.clone()));
        assert_eq!(db.transactions(eb.point, &[0, 1, 2]), all);
        assert_eq!(db.transactions(eb.point, &[3]), Ok(None));
        let path = dir.path().join("leios/immutable/00001.eb");
        flip(&path, at);
        let Err(EbStoreError::Read(error)) = db.closure(eb.point) else {
            panic!("not noticed");
        };
        assert!(error.contains("00001.eb is damaged"), "{error}");
        assert!(error.contains(&eb.point.to_string()), "{error}");
    }
}

/// The disk kept less than it said, or something else: what is not damaged stays, and what is
/// missing at the end is promoted again.
#[test]
fn a_damaged_index_or_a_short_chunk_costs_only_what_is_damaged() {
    let ebs = [3, 5, 7].map(|slot| example(slot, slot as u8, &[40, 90, 7]));
    let points = ebs.each_ref().map(|eb| eb.point);
    type Damage = (&'static str, [bool; 3], fn(&Path));
    let damage: [Damage; 6] = [
        ("the first in the index", [false, true, true], |leios| {
            flip(&leios.join("00000.index"), 10)
        }),
        ("the second in the index", [true, false, true], |leios| {
            flip(&leios.join("00000.index"), 64 + 10)
        }),
        ("the last in the index", [true, true, false], |leios| {
            flip(&leios.join("00000.index"), 128 + 10)
        }),
        ("the end of the index", [true, true, false], |leios| {
            shorten(&leios.join("00000.index"))
        }),
        ("the end of the data", [true, true, false], |leios| {
            shorten(&leios.join("00000.eb"))
        }),
        ("all data", [false; 3], |leios| {
            std::fs::remove_file(leios.join("00000.eb")).unwrap()
        }),
    ];
    for (what, kept, damage) in damage {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path(), 0);
        ebs.iter().for_each(|eb| eb.put_all(&*db));
        db.promote(&points).unwrap();
        drop(db);
        damage(&dir.path().join("leios/immutable"));
        let held =
            |db: &LeiosDb| points.map(|point| db.files.lock().immutable.holds(point) == Ok(true));
        let mut db = open(dir.path(), 9);
        assert_eq!(held(&db), kept, "{what}");
        // One in the middle has no place until the ones after it are gone, with their blocks.
        if let Some(gap) = (0..2).find(|&i| !kept[i] && kept[i + 1]) {
            let out_of_order = Err(EbStoreError::OutOfOrder(points[gap]));
            assert_eq!(db.promote(&points[gap..]), out_of_order, "{what}");
            assert_eq!(held(&db), kept, "{what}");
            drop(db);
            db = open(dir.path(), points[gap].slot.0);
            assert_eq!(held(&db), [0, 1, 2].map(|i| i < gap), "{what}");
        }
        db.promote(&points).unwrap();
        drop(db);
        let db = open(dir.path(), 9);
        db.collect(9).unwrap();
        ebs.iter().for_each(|eb| eb.assert_is_in(&*db));
    }
}

/// A file that is not to be read now, for whatever reason: a link to itself.
fn make_unreadable(path: &Path) {
    std::fs::rename(path, path.with_extension("aside")).unwrap();
    std::os::unix::fs::symlink(path, path).unwrap();
    let error = std::fs::metadata(path).unwrap_err();
    assert_ne!(error.kind(), io::ErrorKind::NotFound, "control");
}

fn make_readable(path: &Path) {
    std::fs::rename(path.with_extension("aside"), path).unwrap();
}

/// Only a file that is not there holds nothing. Any other error says nothing about it, and stops
/// the start before it changes a file.
#[test]
fn a_file_that_cannot_be_read_now_costs_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let ebs = [3, 5, 14].map(|slot| example(slot, slot as u8, &[40, 90, 7]));
    let volatile = example(30, 30, &[8]);
    let db = open(dir.path(), 0);
    ebs.iter().for_each(|eb| eb.put_all(&*db));
    db.promote(&ebs.each_ref().map(|eb| eb.point)).unwrap();
    volatile.put_all(&*db);
    drop(db);
    let finals = dir.path().join("leios/immutable");
    // What the start would cut in the newest chunk, had it not to stop at the one before.
    std::fs::remove_file(finals.join("00001.eb")).unwrap();
    let first = ["00000.eb", "00000.index"].map(|name| finals.join(name));
    for path in first {
        make_unreadable(&path);
        let error = Finals::open(dir.path(), CHUNK).unwrap_err();
        assert!(matches!(error, EbStoreError::Read(_)), "{error}");
        assert!(finals.join("00001.index").exists(), "{}", path.display());
        make_readable(&path);
    }
    let path = volatile_file(dir.path(), &volatile);
    make_unreadable(&path);
    let opened = Finals::open(dir.path(), CHUNK).unwrap();
    let error = LeiosDb::open(dir.path(), Some(SlotNo(9)), opened, ROOM, StopState::new());
    let error = error.unwrap_err();
    assert!(matches!(error, EbStoreError::Read(_)), "{error}");
    make_readable(&path);

    let db = open(dir.path(), 9);
    ebs[..2].iter().for_each(|eb| eb.assert_is_in(&*db));
    volatile.assert_is_in(&*db);
}

/// What a promotion that failed has left cannot be cut either: the ones before it are still there,
/// and none of its own.
#[test]
fn a_cut_that_fails_forgets_nothing() {
    let [a, b, c] = [3, 5, 14].map(|slot| example(slot, slot as u8, &[40, 90]));
    let mut failed = 0;
    for steps in 0.. {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path(), 0);
        [&a, &b, &c].iter().for_each(|eb| eb.put_all(&*db));
        db.promote(&[a.point]).unwrap();
        fault::arm_after(Step::Leios, libc::EIO, steps);
        let promoted = db.promote(&[b.point, c.point]);
        let truncated = db.files.lock().immutable.truncate(SlotNo(0));
        fault::disarm();
        if promoted.is_ok() {
            break;
        }
        failed += 1;
        assert!(matches!(promoted, Err(EbStoreError::Stopped(_))));
        assert!(matches!(truncated, Err(EbStoreError::Stopped(_))));
        let files = db.files.lock();
        let held = [&a, &b, &c].map(|eb| files.immutable.holds(eb.point));
        assert_eq!(held, [Ok(true), Ok(false), Ok(false)], "{steps}");
    }
    assert!(failed > 8, "control: {failed}");
}

fn shorten(path: &Path) {
    let bytes = std::fs::read(path).unwrap();
    std::fs::write(path, &bytes[..bytes.len() - 1]).unwrap();
}

/// The first one is in a chunk of its own, which was finished before the last one failed.
#[test]
fn a_promotion_that_fails_leaves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path(), 0);
    let [a, b, c] = [5, 14, 24].map(|slot| example(slot, slot as u8, &[40, 90]));
    a.put_all(&*db);
    b.put_all(&*db);
    let _ = db.put_body(c.point, &c.body).unwrap();
    let not_complete = Err(EbStoreError::NotComplete(c.point));
    let points = [a.point, b.point, c.point];
    assert_eq!(db.promote(&points), not_complete);
    for point in points {
        assert_eq!(db.files.lock().immutable.holds(point), Ok(false));
    }
    c.put_all(&*db);
    assert_eq!(db.promote(&points), Ok(()));
}

/// The newest one is announced by the last final block.
#[test]
fn the_endorser_block_of_the_last_final_block_goes_at_the_start() {
    let dir = tempfile::tempdir().unwrap();
    let ebs = [3, 5].map(|slot| example(slot, slot as u8, &[40, 90]));
    let db = open(dir.path(), 0);
    ebs.iter().for_each(|eb| eb.put_all(&*db));
    db.promote(&[ebs[0].point, ebs[1].point]).unwrap();
    drop(db);
    let db = open(dir.path(), 5);
    let held = ebs
        .each_ref()
        .map(|eb| db.files.lock().immutable.holds(eb.point));
    assert_eq!(held, [Ok(true), Ok(false)]);
}

/// Final and volatile ones, whatever the tip was.
#[test]
fn a_copy_has_every_endorser_block() {
    let ebs = [3, 5, 14, 17].map(|slot| example(slot, slot as u8, &[40, 90, 7]));
    let dir = tempfile::tempdir().unwrap();
    story(&open(dir.path(), 0), &ebs).unwrap();
    for _ in 0..2 {
        let copy = LeiosDb::open_copy(dir.path(), CHUNK).unwrap();
        for eb in &ebs {
            eb.assert_is_in(&*copy);
        }
    }
}

/// Damage in one transaction says nothing about the others, which are read without it.
#[test]
fn of_a_final_one_only_what_is_asked_for_is_read() {
    let eb = example(3, 3, &[40, 90, 7, 60]);
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path(), 0);
    let all: Vec<(usize, &[u8])> = eb.txs.iter().map(|tx| &tx[..]).enumerate().collect();
    let _ = db.put_body(eb.point, &eb.body).unwrap();
    let _ = db.put_transactions(eb.point, &all).unwrap();
    db.promote(&[eb.point]).unwrap();
    db.set_final(SlotNo(4));
    while db.collect(2).unwrap() > 0 {}
    let file = dir.path().join("leios/immutable/00000.eb");
    let mut bytes = std::fs::read(&file).unwrap();
    bytes[eb.body.len() + 40] ^= 1;
    std::fs::write(&file, bytes).unwrap();
    let asked = |indices: &[usize]| db.transactions(eb.point, indices);
    let got = asked(&[0, 2, 3]).unwrap();
    assert_eq!(got, Some([0, 2, 3].map(|i| eb.txs[i].clone()).to_vec()));
    assert_eq!(db.body(eb.point), Ok(Some(eb.body.clone())));
    assert_eq!(asked(&[0, 4]), Ok(None));
    assert!(matches!(asked(&[0, 1]), Err(EbStoreError::Read(_))));
}

thread_local! {
    static BEFORE_A_READ: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
}

/// Transactions are about to be read for somebody who asked for some of them.
pub(super) fn before_a_read() {
    BEFORE_A_READ.with_borrow(|act| act.iter().for_each(|act| act()));
}

/// A peer can ask for thousands of small ones, which are as many reads.
#[test]
fn a_long_read_does_not_hold_up_a_store() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path(), 0);
    let [eb, other] = [3, 5].map(|slot| example(slot, slot as u8, &[40, 90, 7, 60, 9]));
    eb.put_all(&*db);
    let _ = db.put_body(other.point, &other.body).unwrap();
    let reads = std::rc::Rc::new(std::cell::Cell::new(0));
    let (store, tx, seen) = (Arc::clone(&db), other.txs[0].clone(), reads.clone());
    let store_one = move || {
        assert!(!store.files.is_locked(), "a store would wait");
        let put = store.put_transactions(other.point, &[(0, &tx)]);
        assert_eq!(put, Ok(Progress::Incomplete));
        seen.set(seen.get() + 1);
    };
    BEFORE_A_READ.set(Some(Box::new(store_one)));
    let got = db.transactions(eb.point, &[0, 2, 4]);
    BEFORE_A_READ.set(None);
    assert_eq!(got, Ok(Some([0, 2, 4].map(|i| eb.txs[i].clone()).to_vec())));
    assert_eq!(reads.get(), 3);
}

/// It was opened, and then became final or was deleted.
#[test]
fn an_open_one_is_read_to_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path(), 0);
    let eb = example(3, 3, &[40, 90, 7]);
    eb.put_all(&*db);
    let open = db.files.lock().volatile.open_one(eb.point, &[0, 2]);
    db.set_final(SlotNo(4));
    assert_eq!(db.collect(2), Ok(1));
    assert_eq!(db.transactions(eb.point, &[0, 2]), Ok(None));
    let got = open.unwrap().transactions(&[0, 2]);
    assert_eq!(got, Some([0, 2].map(|i| eb.txs[i].clone()).to_vec()));
}

/// Not a test of anything: prints what a request costs that a peer makes in groups or at once.
#[test]
#[ignore = "a measurement"]
fn the_cost_of_a_request_of_a_final_one() {
    let eb = example(3, 3, &[6_000; 1_800]);
    let dir = tempfile::tempdir().unwrap();
    let db = open_at(
        dir.path(),
        Some(0),
        Limits {
            bytes: 1 << 30,
            files: 9,
        },
    );
    let all: Vec<(usize, &[u8])> = eb.txs.iter().map(|tx| &tx[..]).enumerate().collect();
    let _ = db.put_body(eb.point, &eb.body).unwrap();
    let _ = db.put_transactions(eb.point, &all).unwrap();
    db.promote(&[eb.point]).unwrap();
    db.set_final(SlotNo(4));
    while db.collect(2).unwrap() > 0 {}
    let indices: Vec<usize> = (0..83).map(|i| i * 21).collect();
    for part in [32, 83] {
        let start = std::time::Instant::now();
        for _ in 0..10 {
            for part in indices.chunks(part) {
                db.transactions(eb.point, part).unwrap().unwrap();
            }
        }
        println!("83 of 1800, {part} at a time: {:?}", start.elapsed() / 10);
    }
}
