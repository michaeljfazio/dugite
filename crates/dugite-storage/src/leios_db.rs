//! Endorser blocks and their transactions, by the point of the announcement.
//!
//! An endorser block has a **body**, which names its transactions by hash and size, and a
//! **closure**, the bytes of these transactions in the same order. The body comes first and the
//! transactions after it, in any order and from several peers. A block with a certificate can be
//! applied once the closure of its predecessor's announcement is complete.
//!
//! [`EndorserBlocks`] is what the network side and the chain side share. Its contract is in
//! `contract_tests`, which every implementation has to pass. [`LeiosDb`] is the one of the node.
//!
//! Every call can read or write files: call it where blocking is allowed. The exceptions are
//! [`EndorserBlocks::is_complete`] and [`EndorserBlocks::complete_points`], which chain selection
//! asks for every candidate.

#[cfg(test)]
mod chain_tests;
mod immutable;
#[cfg(test)]
mod tests;
mod volatile;

use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dugite_primitives::hash::blake2b_256;
use dugite_primitives::leios::{EbReference, LeiosPoint};
use dugite_primitives::time::SlotNo;
use dugite_serialization::decode_endorser_block;
use parking_lot::Mutex;
use tracing::warn;

use crate::immutable_db::sync_dir;
use crate::stop::{StopCause, StopState};
#[cfg(test)]
use crate::write_failure::fault;
use crate::write_failure::WriteFailure;
use immutable::{Immutable, Located};
pub use volatile::Limits;
use volatile::Volatile;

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
    /// No protocol parameters allow it, as they have 32 bits.
    #[error("the endorser block is too large: {0} bytes of transactions")]
    TooLarge(u64),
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
    /// A write failed, this one or an earlier one of any database. The node has to stop.
    #[error("{0}")]
    Stopped(StopCause),
    #[error("{0}")]
    Read(String),
    /// Endorser blocks become final in the order of their slots.
    #[error("endorser block {0} is older than the last one that is final")]
    OutOfOrder(LeiosPoint),
    /// A final block certifies it, and it is not complete.
    #[error("endorser block {0} is not complete")]
    NotComplete(LeiosPoint),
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
    pub fn transactions(&self) -> impl ExactSizeIterator<Item = &[u8]> {
        let mut rest = &self.bytes[..];
        self.references.iter().map(move |reference| {
            let (tx, after) = rest.split_at(reference.size as usize);
            rest = after;
            tx
        })
    }

    /// The positions of the transactions that are not the ones the body names.
    fn damaged(&self) -> Vec<usize> {
        let transactions = self.transactions().zip(&self.references).enumerate();
        let damaged = transactions.filter(|(_, (tx, r))| blake2b_256(tx) != r.tx_hash);
        damaged.map(|(index, _)| index).collect()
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
    ///
    /// The caller has checked that the body, and the transactions that it names, are not larger
    /// than the protocol parameters allow (`maxEndorserBlockReferencesSize` and
    /// `maxEndorserBlockTxsSize`). The place that the body says is set aside at once. In
    /// cardano-node this is the duty of the caller as well (`writeEbBody`,
    /// ouroboros-consensus 12.0.1 `LeiosDB/API.hs`). The store only refuses what no value of the
    /// parameters allows.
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

    /// The complete endorser blocks announced at `from` or later, ascending. Ones older than the
    /// last final block can be left out.
    fn complete_points(&self, from: SlotNo) -> Vec<LeiosPoint>;
}

/// What the header of a block says about endorser blocks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct InHeader {
    pub announces: Option<LeiosPoint>,
    /// It certifies the one that its predecessor announces.
    pub certifies: bool,
}

impl InHeader {
    /// Of the stored block `cbor`. Blocks from before Dijkstra say nothing.
    pub(crate) fn of(cbor: &[u8]) -> Result<Self, EbStoreError> {
        // The era tag of the envelope.
        const DIJKSTRA: u8 = 8;
        if !matches!(cbor, [0x82, era, ..] if *era >= DIJKSTRA) {
            return Ok(Self::default());
        }
        let header = dugite_serialization::split_block(&cbor[2..])
            .map_err(|e| EbStoreError::Read(format!("a stored block does not decode: {e}")))?
            .header;
        let slot = header.slot;
        let leios = header.leios.as_ref();
        let announcement = leios.and_then(|leios| leios.eb_announcement);
        Ok(Self {
            announces: announcement.map(|a| LeiosPoint { slot, hash: a.hash }),
            certifies: leios.is_some_and(|leios| leios.contains_leios_cert),
        })
    }
}

/// The references of `body`, if it is the one of `point`.
pub(crate) fn check_body(point: LeiosPoint, body: &[u8]) -> Result<Vec<EbReference>, EbStoreError> {
    if blake2b_256(body) != point.hash {
        return Err(EbStoreError::WrongBody);
    }
    let references =
        decode_endorser_block(body).map_err(|e| EbStoreError::Malformed(e.to_string()))?;
    let size = references.iter().map(|r| u64::from(r.size)).sum();
    match size > u64::from(u32::MAX) {
        true => Err(EbStoreError::TooLarge(size)),
        false => Ok(references),
    }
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

/// The endorser blocks in files, below `leios/` in the database.
///
/// In `volatile/` is what arrives. When the block that certifies one is copied to the
/// ImmutableDB, [`Self::promote`] copies the endorser block to `immutable/` first. So a block in
/// the ImmutableDB always has its endorser block, whenever the process dies. A volatile one goes
/// when a block after its announcement is final, whether it was copied or not: no chain that this
/// node can still select certifies it (`ChainDB/Impl/Background.hs`, ouroboros-consensus 12.0.1).
///
/// A write that fails stops the node, as one of the ChainDB does, and as in cardano-node.
///
/// cardano-node does not limit the volatile part. Here [`Limits`] holds for those that no stored
/// block certifies.
#[derive(Debug)]
pub struct LeiosDb {
    files: Mutex<Files>,
    /// The complete ones of the volatile part.
    complete: volatile::Complete,
    stop: StopState,
    /// Marked changed whenever an endorser block becomes complete.
    completed: tokio::sync::watch::Sender<()>,
}

#[derive(Debug)]
struct Files {
    volatile: Volatile,
    immutable: Immutable,
    /// The slot of the ImmutableDB's tip.
    final_slot: SlotNo,
}

/// The final endorser blocks, before it is known where the ImmutableDB ends.
#[derive(Debug)]
pub(crate) struct Finals(Immutable);

impl Finals {
    /// Those of the database in `db_path`, which has `chunk_slots` slots per chunk.
    pub(crate) fn open(db_path: &Path, chunk_slots: u64) -> Result<Self, EbStoreError> {
        let dir = db_path.join("leios/immutable");
        Ok(Self(Immutable::open(&dir, chunk_slots)?))
    }

    pub(crate) fn holds(&self, point: LeiosPoint) -> Result<bool, EbStoreError> {
        self.0.holds(point)
    }
}

impl LeiosDb {
    /// Open the store in `db_path`, a copy of a database with `chunk_slots` slots per chunk that no
    /// node writes, to read what it has.
    pub fn open_copy(db_path: &Path, chunk_slots: u64) -> Result<Arc<Self>, EbStoreError> {
        // Nothing comes after this tip, so nothing is deleted.
        let tip = Some(SlotNo(u64::MAX));
        let finals = Finals::open(db_path, chunk_slots)?;
        Self::open(db_path, tip, finals, Limits::default(), StopState::new())
    }

    /// Open the store of the database in `db_path`, whose ImmutableDB ends at `immutable_tip`.
    ///
    /// A crash can leave final endorser blocks without the blocks that certify them. They are
    /// announced at the tip or later, and are deleted (`truncateImmutable`).
    pub(crate) fn open(
        db_path: &Path,
        immutable_tip: Option<SlotNo>,
        finals: Finals,
        limits: Limits,
        stop: StopState,
    ) -> Result<Arc<Self>, EbStoreError> {
        let dir = db_path.join("leios");
        let final_slot = immutable_tip.unwrap_or(SlotNo(0));
        let Finals(mut immutable) = finals;
        immutable.truncate(final_slot)?;
        let volatile = Volatile::open(&dir.join("volatile"), limits)?;
        Ok(Arc::new(Self {
            complete: volatile.complete(),
            files: Mutex::new(Files {
                volatile,
                immutable,
                final_slot,
            }),
            stop,
            completed: tokio::sync::watch::Sender::new(()),
        }))
    }

    /// Do `write`, unless the database is not written any more.
    fn write<T>(
        &self,
        write: impl FnOnce(&mut Files) -> Result<T, EbStoreError>,
    ) -> Result<T, EbStoreError> {
        self.read(|files| match self.stop.cause() {
            Some(cause) => Err(EbStoreError::Stopped(cause)),
            None => write(files),
        })
    }

    /// Do `read`. It can write as well, to note what is damaged.
    fn read<T>(
        &self,
        read: impl FnOnce(&mut Files) -> Result<T, EbStoreError>,
    ) -> Result<T, EbStoreError> {
        let result = read(&mut self.files.lock());
        if let Err(EbStoreError::Stopped(cause)) = &result {
            self.stop.set(cause.clone());
        }
        result
    }

    /// Whether a stored block is known to certify it, so that the limits do not hold for it.
    pub fn is_certified(&self, point: LeiosPoint) -> bool {
        self.files.lock().volatile.is_certified(point)
    }

    /// Whether all of it is here, and it is not final. The answer never waits for a write, so
    /// whoever makes a block can ask in time. The ledger's tip announces no final one: what
    /// certifies a final one is final too.
    pub fn is_complete_and_volatile(&self, point: LeiosPoint) -> bool {
        self.complete.lock().contains(&point)
    }

    /// Wakes when an endorser block has become complete. Several can be behind one wake.
    pub fn completions(&self) -> tokio::sync::watch::Receiver<()> {
        self.completed.subscribe()
    }

    /// Tell those who wait if a write ended with a complete one.
    fn tell(&self, written: Result<Progress, EbStoreError>) -> Result<Progress, EbStoreError> {
        if written == Ok(Progress::Complete) {
            self.completed.send_replace(());
        }
        written
    }

    /// A certificate of this endorser block, which may not be here yet, has been VERIFIED. That a
    /// header or a block claims one is not enough (`cdbLeiosValidClaims`, ouroboros-consensus
    /// 12.0.1 `ChainDB/Impl/ChainSel.hs`). From now on it is not deleted to make room. Not kept on
    /// disk: the ChainDB says it again for the selected chain when it opens.
    pub fn certify(&self, point: LeiosPoint) {
        self.files.lock().volatile.certify(point);
    }

    /// The ledger needs this endorser block for a block of the ImmutableDB, and it is not there.
    /// Nothing is written from here on, and the next start checks all blocks.
    pub fn is_missing_for_a_final_block(&self, point: LeiosPoint) {
        self.stop.set(StopCause::MissingEndorserBlock(point));
    }

    /// Copy endorser blocks, ascending, to those that are final. They are durable when this
    /// returns, and the blocks that certify them can be copied to the ImmutableDB.
    pub fn promote(&self, points: &[LeiosPoint]) -> Result<(), EbStoreError> {
        self.write(|files| {
            let volatile = &mut files.volatile;
            let mut new = Vec::new();
            for point in points {
                if !files.immutable.holds(*point)? {
                    new.push(*point);
                }
            }
            files.immutable.append(new.into_iter().map(|point| {
                let closure = volatile.closure(point)?;
                Ok((point, closure.ok_or(EbStoreError::NotComplete(point))?))
            }))
        })
    }

    /// The ImmutableDB ends at `slot` now.
    pub fn set_final(&self, slot: SlotNo) {
        let mut files = self.files.lock();
        files.final_slot = files.final_slot.max(slot);
    }

    /// Whether [`Self::collect`] has something to delete.
    pub(crate) fn has_old(&self) -> bool {
        let files = self.files.lock();
        files.volatile.has_before(files.final_slot)
    }

    /// Delete at most `max` of the volatile endorser blocks that are older than the ImmutableDB's
    /// tip. How many were. The caller has made the ImmutableDB durable up to this tip.
    pub fn collect(&self, max: usize) -> Result<usize, EbStoreError> {
        self.write(|files| files.volatile.collect(files.final_slot, max))
    }
}

/// What a reader found while it had the files to itself. A final one is read afterwards, so that
/// nobody waits for that.
enum Found<T> {
    Nothing,
    Read(T),
    Final(Located),
}

impl<T> Found<T> {
    fn or_read(
        self,
        read: impl FnOnce(&Located) -> Result<Option<T>, EbStoreError>,
    ) -> Result<Option<T>, EbStoreError> {
        match self {
            Self::Nothing => Ok(None),
            Self::Read(found) => Ok(Some(found)),
            Self::Final(final_one) => read(&final_one),
        }
    }
}

impl Files {
    fn locate<T>(&self, point: LeiosPoint) -> Result<Found<T>, EbStoreError> {
        let located = self.immutable.locate(point)?;
        Ok(located.map_or(Found::Nothing, Found::Final))
    }

    /// For those who can wait for it: it counts as not there while that cannot be read.
    fn is_final(&self, point: LeiosPoint) -> bool {
        self.immutable.holds(point).unwrap_or_else(|e| {
            warn!(endorser_block = %point, "It is not known whether an endorser block is stored: {e}");
            false
        })
    }

    /// `Err` for what nothing can ask for any more.
    fn check_age(&self, point: LeiosPoint) -> Result<(), EbStoreError> {
        match point.slot < self.final_slot && !self.volatile.holds(point) {
            true => Err(EbStoreError::TooOld),
            false => Ok(()),
        }
    }
}

#[cfg(feature = "test-support")]
impl LeiosDb {
    /// As during a long write: nobody gets anything from the store before the answer is dropped.
    pub fn hold(&self) -> impl Sized + '_ {
        self.files.lock()
    }

    /// Keep so many of those that no stored block certifies, and not the 4,096 of a node.
    pub fn limit_files(&self, files: usize) {
        self.files.lock().volatile.limits.files = files;
    }
}

impl EndorserBlocks for LeiosDb {
    fn put_body(&self, point: LeiosPoint, body: &[u8]) -> Result<Progress, EbStoreError> {
        let written = self.write(|files| {
            if files.immutable.holds(point)? {
                return Ok(Progress::Complete);
            }
            files.check_age(point)?;
            files.volatile.put_body(point, body)
        });
        self.tell(written)
    }

    fn put_transactions(
        &self,
        point: LeiosPoint,
        transactions: &[(usize, &[u8])],
    ) -> Result<Progress, EbStoreError> {
        let written = self.write(|files| {
            if files.immutable.holds(point)? {
                return Ok(Progress::Complete);
            }
            files.volatile.put_transactions(point, transactions)
        });
        self.tell(written)
    }

    fn body(&self, point: LeiosPoint) -> Result<Option<Vec<u8>>, EbStoreError> {
        let open = self.files.lock().volatile.open_one(point, &[]);
        if let Some((body, _)) = open.and_then(|open| open.body()) {
            return Ok(Some(body));
        }
        let found = self.read(|files| match files.volatile.read_body(point)? {
            Some((body, _)) => Ok(Found::Read(body)),
            None => files.locate(point),
        })?;
        found.or_read(|final_one| final_one.body().map(Some))
    }

    fn transactions(
        &self,
        point: LeiosPoint,
        indices: &[usize],
    ) -> Result<Option<Vec<Vec<u8>>>, EbStoreError> {
        let open = self.files.lock().volatile.open_one(point, indices);
        if let Some(transactions) = open.and_then(|open| open.transactions(indices)) {
            return Ok(Some(transactions));
        }
        // Not there, or not right. That is judged while nobody writes.
        let found = self.read(|files| {
            if !files.volatile.holds(point) {
                return files.locate(point);
            }
            let transactions = files.volatile.transactions(point, indices)?;
            Ok(transactions.map_or(Found::Nothing, Found::Read))
        })?;
        found.or_read(|final_one| final_one.transactions(indices))
    }

    fn missing(&self, point: LeiosPoint) -> Option<Vec<usize>> {
        let files = self.files.lock();
        let volatile = files.volatile.missing(point);
        volatile.or_else(|| files.is_final(point).then(Vec::new))
    }

    fn closure(&self, point: LeiosPoint) -> Result<Option<Closure>, EbStoreError> {
        let found = self.read(|files| match files.volatile.closure(point)? {
            Some(closure) => Ok(Found::Read(closure)),
            None => files.locate(point),
        })?;
        found.or_read(|final_one| final_one.closure().map(Some))
    }

    fn is_complete(&self, point: LeiosPoint) -> bool {
        let files = self.files.lock();
        files.volatile.is_complete(point) || files.is_final(point)
    }

    fn complete_points(&self, from: SlotNo) -> Vec<LeiosPoint> {
        self.files.lock().volatile.complete_points(from)
    }
}

fn write_error(operation: &'static str, path: &Path, error: &io::Error) -> EbStoreError {
    EbStoreError::Stopped(StopCause::WriteFailed(WriteFailure {
        database: "store of endorser blocks",
        operation,
        path: PathBuf::from(path),
        reason: error.to_string(),
        kind: error.kind(),
        os_error: error.raw_os_error(),
    }))
}

fn read_error(path: &Path, error: &io::Error) -> EbStoreError {
    let path = path.display();
    EbStoreError::Read(format!(
        "the endorser blocks in {path} cannot be read: {error}"
    ))
}

/// Before every change to the files: where a test makes it fail.
fn step() -> io::Result<()> {
    #[cfg(test)]
    fault::point(fault::Step::Leios)?;
    Ok(())
}

/// Write all of `bytes` at `offset`. A test can cut it off half-way.
fn write_at(file: &File, bytes: &[u8], offset: u64) -> io::Result<()> {
    #[cfg(test)]
    if let Err(e) = step() {
        file.write_all_at(&bytes[..bytes.len() / 2], offset)?;
        return Err(e);
    }
    file.write_all_at(bytes, offset)
}

/// Make `dir`, below the database's directory, if it is not there.
fn create_dir(dir: &Path) -> io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    step()?;
    std::fs::create_dir_all(dir)?;
    for parent in dir.ancestors().skip(1).take(2) {
        sync_dir(parent)?;
    }
    Ok(())
}

/// The transactions at `indices` of a closure of which `read` reads what is at an offset, in this
/// length. `None` if one is damaged. Each run of consecutive ones is one read, and nothing else is
/// read (`readTxBytes`, ouroboros-consensus 12.0.1 `LeiosDB/Impl/SQLite/Read.hs`).
fn read_transactions(
    references: &[EbReference],
    indices: &[usize],
    read: impl Fn(u64, u64) -> Result<Vec<u8>, EbStoreError>,
) -> Result<Option<Vec<Vec<u8>>>, EbStoreError> {
    let offsets = volatile::offsets(references);
    let mut transactions = Vec::with_capacity(indices.len());
    for run in indices.chunk_by(|a, b| a + 1 == *b) {
        #[cfg(test)]
        tests::before_a_read();
        let sizes = run.iter().map(|&index| references[index].size);
        let bytes = read(offsets[run[0]], sizes.map(u64::from).sum())?;
        let mut rest = &bytes[..];
        for &index in run {
            let (tx, after) = rest.split_at(references[index].size as usize);
            if blake2b_256(tx) != references[index].tx_hash {
                return Ok(None);
            }
            transactions.push(tx.to_vec());
            rest = after;
        }
    }
    Ok(Some(transactions))
}

/// What is in `dir`. Nothing, if it does not exist.
fn files_in(dir: &Path) -> io::Result<Vec<PathBuf>> {
    match std::fs::read_dir(dir) {
        Ok(files) => files.map(|file| Ok(file?.path())).collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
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
