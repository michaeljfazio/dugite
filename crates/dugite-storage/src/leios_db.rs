//! Endorser blocks and their transactions, by the point of the announcement.
//!
//! An endorser block has a **body**, which names its transactions by hash and size, and a
//! **closure**, the bytes of these transactions in the same order. The body comes first and the
//! transactions after it, in any order and from several peers. A block with a certificate can be
//! applied once the closure of its predecessor's announcement is complete.
//!
//! [`EndorserBlocks`] is what the network side and the chain side share. Its contract is in
//! `contract_tests`, which every implementation has to pass.
//!
//! Every call can read or write files: call it where blocking is allowed. The exceptions are
//! [`EndorserBlocks::is_complete`] and [`EndorserBlocks::complete_points`], which chain selection
//! asks for every candidate.

use std::collections::BTreeMap;

use dugite_primitives::hash::blake2b_256;
use dugite_primitives::leios::{EbReference, LeiosPoint};
use dugite_primitives::time::SlotNo;
use dugite_serialization::decode_endorser_block;
use parking_lot::Mutex;

use crate::write_failure::WriteFailure;

/// Whether every transaction of an endorser block is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "chain selection has to be told of a complete one"]
pub enum Progress {
    /// All of them are. Whoever gets this tells chain selection, which may have blocks waiting.
    Complete,
    Incomplete,
}

/// Why something was not stored. Nothing of the call was, then.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EbStoreError {
    /// The sender is to blame.
    #[error("the body is not the one of this endorser block: its hash differs")]
    WrongBody,
    /// Its bytes have the announced hash, so whoever announced it is to blame, not the sender.
    #[error("the body does not decode: {0}")]
    Malformed(String),
    /// The sender is to blame.
    #[error("transaction {index} is not the one that the endorser block names there")]
    WrongTransaction { index: usize },
    #[error("the endorser block has no transaction {index}")]
    NoSuchTransaction { index: usize },
    #[error("its body is not stored")]
    NoBody,
    /// Announced before the last block that is final. Nothing will ask for it again.
    #[error("the endorser block is older than the immutable tip")]
    TooOld,
    /// There is no room, and everything stored is needed more.
    #[error("the store of endorser blocks is full")]
    Full,
    #[error("{0}")]
    Write(WriteFailure),
    #[error("{0}")]
    Read(String),
}

/// A complete endorser block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Closure {
    pub body: Vec<u8>,
    pub references: Vec<EbReference>,
    /// The transactions, one after the other.
    pub bytes: Vec<u8>,
}

impl Closure {
    /// The bytes of each transaction, in order.
    pub fn transactions(&self) -> impl Iterator<Item = &[u8]> {
        let mut rest = &self.bytes[..];
        self.references.iter().map(move |reference| {
            let (tx, after) = rest.split_at(reference.size as usize);
            rest = after;
            tx
        })
    }
}

/// The endorser blocks of the chains this node knows.
///
/// What is in it has been checked: a body has the hash of its point, and each transaction has the
/// hash and size that the body says. Nothing here judges whether a transaction is valid.
///
/// An endorser block can go away at any time while no stored block certifies it, if the space is
/// needed. It is fetched again when a block does.
pub trait EndorserBlocks: Send + Sync {
    /// Store a body. One that is there already stays, with its transactions.
    fn put_body(&self, point: LeiosPoint, body: &[u8]) -> Result<Progress, EbStoreError>;

    /// Store transactions, each with its position in the endorser block. Ones that are there
    /// already are no error.
    fn put_transactions(
        &self,
        point: LeiosPoint,
        transactions: &[(usize, &[u8])],
    ) -> Result<Progress, EbStoreError>;

    fn body(&self, point: LeiosPoint) -> Result<Option<Vec<u8>>, EbStoreError>;

    /// The transactions at these positions, in the order asked for. `None` unless all are there.
    fn transactions(
        &self,
        point: LeiosPoint,
        indices: &[usize],
    ) -> Result<Option<Vec<Vec<u8>>>, EbStoreError>;

    /// The positions of the transactions that are not there, ascending. `None` without a body.
    fn missing(&self, point: LeiosPoint) -> Option<Vec<usize>>;

    /// `None` unless it is complete.
    fn closure(&self, point: LeiosPoint) -> Result<Option<Closure>, EbStoreError>;

    fn is_complete(&self, point: LeiosPoint) -> bool;

    /// The complete endorser blocks announced at `from` or later, ascending.
    fn complete_points(&self, from: SlotNo) -> Vec<LeiosPoint>;
}

/// The references of `body`, if it is the one of `point`.
pub(crate) fn check_body(point: LeiosPoint, body: &[u8]) -> Result<Vec<EbReference>, EbStoreError> {
    if blake2b_256(body) != point.hash {
        return Err(EbStoreError::WrongBody);
    }
    decode_endorser_block(body).map_err(|e| EbStoreError::Malformed(e.to_string()))
}

/// Whether each of `transactions` is the one that `references` has at its position.
pub(crate) fn check_transactions(
    references: &[EbReference],
    transactions: &[(usize, &[u8])],
) -> Result<(), EbStoreError> {
    for &(index, tx) in transactions {
        let reference = references
            .get(index)
            .ok_or(EbStoreError::NoSuchTransaction { index })?;
        if tx.len() != reference.size as usize || blake2b_256(tx) != reference.tx_hash {
            return Err(EbStoreError::WrongTransaction { index });
        }
    }
    Ok(())
}

/// [`EndorserBlocks`] without files and without a limit, for tests.
#[derive(Debug, Default)]
pub struct InMemoryEndorserBlocks(Mutex<BTreeMap<LeiosPoint, InMemory>>);

#[derive(Debug)]
struct InMemory {
    body: Vec<u8>,
    references: Vec<EbReference>,
    transactions: Vec<Option<Vec<u8>>>,
}

impl InMemory {
    fn progress(&self) -> Progress {
        match self.transactions.iter().all(Option::is_some) {
            true => Progress::Complete,
            false => Progress::Incomplete,
        }
    }
}

impl EndorserBlocks for InMemoryEndorserBlocks {
    fn put_body(&self, point: LeiosPoint, body: &[u8]) -> Result<Progress, EbStoreError> {
        let references = check_body(point, body)?;
        let mut stored = self.0.lock();
        let entry = stored.entry(point).or_insert_with(|| InMemory {
            body: body.to_vec(),
            transactions: vec![None; references.len()],
            references,
        });
        Ok(entry.progress())
    }

    fn put_transactions(
        &self,
        point: LeiosPoint,
        transactions: &[(usize, &[u8])],
    ) -> Result<Progress, EbStoreError> {
        let mut stored = self.0.lock();
        let entry = stored.get_mut(&point).ok_or(EbStoreError::NoBody)?;
        check_transactions(&entry.references, transactions)?;
        for &(index, tx) in transactions {
            entry.transactions[index] = Some(tx.to_vec());
        }
        Ok(entry.progress())
    }

    fn body(&self, point: LeiosPoint) -> Result<Option<Vec<u8>>, EbStoreError> {
        Ok(self.0.lock().get(&point).map(|entry| entry.body.clone()))
    }

    fn transactions(
        &self,
        point: LeiosPoint,
        indices: &[usize],
    ) -> Result<Option<Vec<Vec<u8>>>, EbStoreError> {
        let stored = self.0.lock();
        let Some(entry) = stored.get(&point) else {
            return Ok(None);
        };
        let wanted = indices
            .iter()
            .map(|&index| entry.transactions.get(index)?.clone());
        Ok(wanted.collect())
    }

    fn missing(&self, point: LeiosPoint) -> Option<Vec<usize>> {
        let stored = self.0.lock();
        let transactions = stored.get(&point)?.transactions.iter().enumerate();
        let missing = transactions.filter(|(_, tx)| tx.is_none());
        Some(missing.map(|(index, _)| index).collect())
    }

    fn closure(&self, point: LeiosPoint) -> Result<Option<Closure>, EbStoreError> {
        let stored = self.0.lock();
        let entry = stored.get(&point);
        let Some(entry) = entry.filter(|entry| entry.progress() == Progress::Complete) else {
            return Ok(None);
        };
        Ok(Some(Closure {
            body: entry.body.clone(),
            references: entry.references.clone(),
            bytes: entry
                .transactions
                .iter()
                .flatten()
                .flatten()
                .copied()
                .collect(),
        }))
    }

    fn is_complete(&self, point: LeiosPoint) -> bool {
        let stored = self.0.lock();
        stored
            .get(&point)
            .is_some_and(|entry| entry.progress() == Progress::Complete)
    }

    fn complete_points(&self, from: SlotNo) -> Vec<LeiosPoint> {
        let stored = self.0.lock();
        let complete = stored
            .iter()
            .filter(|(point, entry)| point.slot >= from && entry.progress() == Progress::Complete);
        complete.map(|(point, _)| *point).collect()
    }
}

#[cfg(test)]
pub(crate) mod contract_tests {
    use super::*;
    use dugite_primitives::hash::Hash32;
    use dugite_serialization::encode_endorser_block;

    pub(crate) struct Example {
        pub point: LeiosPoint,
        pub body: Vec<u8>,
        pub txs: Vec<Vec<u8>>,
    }

    impl Example {
        pub(crate) fn put(&self, db: &dyn EndorserBlocks, indices: &[usize]) -> Progress {
            let txs = Vec::from_iter(indices.iter().map(|&i| (i, &self.txs[i][..])));
            db.put_transactions(self.point, &txs).expect("stored")
        }

        pub(crate) fn put_all(&self, db: &dyn EndorserBlocks) {
            let _ = db.put_body(self.point, &self.body).expect("the body");
            let all = Vec::from_iter(0..self.txs.len());
            assert_eq!(self.put(db, &all), Progress::Complete);
        }

        pub(crate) fn assert_is_in(&self, db: &dyn EndorserBlocks) {
            let closure = db.closure(self.point).unwrap().expect("complete");
            assert_eq!(closure.body, self.body);
            assert_eq!(closure.bytes, self.txs.concat());
            let txs = Vec::from_iter(closure.transactions());
            assert_eq!(txs, self.txs);
            assert!(db.is_complete(self.point));
            assert_eq!(db.missing(self.point), Some(vec![]));
        }
    }

    /// An endorser block with transactions of these sizes, their bytes different for each `seed`.
    pub(crate) fn example(slot: u64, seed: u8, sizes: &[usize]) -> Example {
        let txs = Vec::from_iter(sizes.iter().enumerate().map(|(i, &size)| {
            let block = blake2b_256(&[&[seed][..], &i.to_be_bytes()].concat());
            Vec::from_iter(block.as_bytes().iter().copied().cycle().take(size))
        }));
        let references = Vec::from_iter(txs.iter().map(|tx| EbReference {
            tx_hash: blake2b_256(tx),
            size: tx.len() as u32,
        }));
        let body = encode_endorser_block(&references);
        let point = LeiosPoint {
            slot: SlotNo(slot),
            hash: blake2b_256(&body),
        };
        Example { point, body, txs }
    }

    /// What every implementation does.
    pub(crate) fn keeps_the_contract(new: &dyn Fn() -> Box<dyn EndorserBlocks>) {
        a_closure_is_complete_with_its_last_transaction(&*new());
        only_what_the_point_and_the_body_name_is_stored(&*new());
        one_endorser_block_in_two_slots_is_two(&*new());
    }

    fn a_closure_is_complete_with_its_last_transaction(db: &dyn EndorserBlocks) {
        let eb = example(7, 1, &[40, 1, 300, 33]);
        let point = eb.point;
        assert_eq!(db.missing(point), None);
        assert_eq!(db.body(point), Ok(None));
        assert_eq!(db.transactions(point, &[]), Ok(None));
        assert_eq!(db.closure(point), Ok(None));
        let first = [(0, &eb.txs[0][..])];
        assert_eq!(
            db.put_transactions(point, &first),
            Err(EbStoreError::NoBody)
        );

        assert_eq!(db.put_body(point, &eb.body), Ok(Progress::Incomplete));
        assert_eq!(db.body(point), Ok(Some(eb.body.clone())));
        assert_eq!(db.missing(point), Some(vec![0, 1, 2, 3]));
        assert_eq!(db.transactions(point, &[]), Ok(Some(vec![])));
        assert_eq!(eb.put(db, &[]), Progress::Incomplete);
        assert_eq!(eb.put(db, &[2, 0]), Progress::Incomplete);
        assert_eq!(db.missing(point), Some(vec![1, 3]));
        let two = Some(vec![eb.txs[2].clone(), eb.txs[0].clone()]);
        assert_eq!(db.transactions(point, &[2, 0]), Ok(two));
        assert_eq!(db.transactions(point, &[2, 1]), Ok(None));
        // Again, and the body again: nothing is lost.
        assert_eq!(eb.put(db, &[3, 0]), Progress::Incomplete);
        assert_eq!(db.put_body(point, &eb.body), Ok(Progress::Incomplete));
        assert_eq!(db.missing(point), Some(vec![1]));
        assert!(!db.is_complete(point));
        assert_eq!(db.closure(point), Ok(None));
        assert_eq!(db.complete_points(SlotNo(0)), []);

        assert_eq!(eb.put(db, &[1]), Progress::Complete);
        eb.assert_is_in(db);
        assert_eq!(db.transactions(point, &[4]), Ok(None));
        assert_eq!(eb.put(db, &[1]), Progress::Complete);
        assert_eq!(db.put_body(point, &eb.body), Ok(Progress::Complete));
        assert_eq!(db.complete_points(SlotNo(7)), [point]);
        assert_eq!(db.complete_points(SlotNo(8)), []);
    }

    fn only_what_the_point_and_the_body_name_is_stored(db: &dyn EndorserBlocks) {
        let eb = example(7, 1, &[40, 1, 300]);
        let other = example(7, 2, &[40, 1, 300]);
        let point = eb.point;
        assert_eq!(
            db.put_body(point, &other.body),
            Err(EbStoreError::WrongBody)
        );
        let empty = LeiosPoint {
            slot: SlotNo(7),
            hash: blake2b_256(&[0xa0]),
        };
        assert!(matches!(
            db.put_body(empty, &[0xa0]),
            Err(EbStoreError::Malformed(_))
        ));
        assert_eq!((db.missing(point), db.missing(empty)), (None, None));

        assert_eq!(db.put_body(point, &eb.body), Ok(Progress::Incomplete));
        let longer = [&eb.txs[2][..], &[0]].concat();
        for (index, tx, error) in [
            (
                0,
                &other.txs[0][..],
                EbStoreError::WrongTransaction { index: 0 },
            ),
            (
                0,
                &eb.txs[1][..],
                EbStoreError::WrongTransaction { index: 0 },
            ),
            (
                2,
                &eb.txs[2][..299],
                EbStoreError::WrongTransaction { index: 2 },
            ),
            (2, &longer, EbStoreError::WrongTransaction { index: 2 }),
            (3, &eb.txs[0], EbStoreError::NoSuchTransaction { index: 3 }),
        ] {
            // Nothing of the call is stored, not the good one either.
            let good = (1, &eb.txs[1][..]);
            assert_eq!(db.put_transactions(point, &[good, (index, tx)]), Err(error));
            assert_eq!(db.missing(point), Some(vec![0, 1, 2]));
        }
        eb.put_all(db);
        eb.assert_is_in(db);
    }

    /// Two blocks can announce the same endorser block, on two forks for example.
    fn one_endorser_block_in_two_slots_is_two(db: &dyn EndorserBlocks) {
        let eb = example(9, 1, &[40, 50]);
        let at = |slot: u64, hash: Hash32| LeiosPoint {
            slot: SlotNo(slot),
            hash,
        };
        let earlier = at(3, eb.point.hash);
        eb.put_all(db);
        assert_eq!(db.missing(earlier), None);
        assert_eq!(db.put_body(earlier, &eb.body), Ok(Progress::Incomplete));
        assert!(db.is_complete(eb.point) && !db.is_complete(earlier));
        let other = example(3, 2, &[7]);
        other.put_all(db);
        assert_eq!(db.complete_points(SlotNo(3)), [other.point, eb.point]);
        assert_eq!(db.complete_points(SlotNo(4)), [eb.point]);
    }

    #[test]
    fn the_one_in_memory_keeps_the_contract() {
        keeps_the_contract(&|| Box::<InMemoryEndorserBlocks>::default());
    }
}
