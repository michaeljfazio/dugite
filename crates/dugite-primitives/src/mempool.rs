//! Trait abstraction for mempool operations.
//!
//! Defined in `dugite-primitives` so that both `dugite-mempool` (impl) and
//! `dugite-network` (consumer) can depend on it without creating a direct
//! coupling between the two crates.

use std::fmt;
use std::sync::Arc;

use crate::hash::TransactionHash;
use crate::transaction::Transaction;
use crate::value::Lovelace;

/// The mempool's validation timeouts: Haskell's `MempoolTimeoutConfig`
/// (ouroboros-consensus release-5.4.0.1 `Mempool/API.hs` L272-303).
///
/// - `soft`: "If the mempool takes longer than this to validate a tx, then it discards the tx
///   instead of adding it."
/// - `hard`: "If the mempool takes longer than this to validate a tx, then it disconnects from
///   the peer."
/// - `capacity`: "If the txs in the mempool took longer than this cumulatively to validate when
///   each entered the mempool, then the mempool is at capacity, ie it's full, ie no tx can be
///   added."
///
/// cardano-node 11.2.4 `Configuration/POM.hs` L943-946 defaults all three, when none is set, to
/// 1 s, 1.5 s and 5 s ([`MempoolTimeoutConfig::default`]); L402-404 reads them from the keys
/// `MempoolTimeoutSoft`, `MempoolTimeoutHard`, `MempoolTimeoutCapacity`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MempoolTimeoutConfig {
    /// `mempoolTimeoutSoft`.
    pub soft: DiffTime,
    /// `mempoolTimeoutHard`.
    pub hard: DiffTime,
    /// `mempoolTimeoutCapacity`.
    pub capacity: DiffTime,
}

impl Default for MempoolTimeoutConfig {
    /// `(Nothing, Nothing, Nothing) -> pure (1, 1.5, 5)` (cardano-node 11.2.4 `POM.hs` L946).
    fn default() -> Self {
        MempoolTimeoutConfig {
            soft: std::time::Duration::from_millis(1_000).into(),
            hard: std::time::Duration::from_millis(1_500).into(),
            capacity: std::time::Duration::from_millis(5_000).into(),
        }
    }
}

/// Haskell's `DiffTime`: a SIGNED number of seconds, which is what the three timeout keys are
/// parsed into (`POM.hs` L270-272; aeson's `FromJSON DiffTime` is `realToFrac` of a bounded
/// `Scientific`, so a negative or zero value parses and nothing in `POM.hs` L939-947 checks
/// it). Here nanoseconds, the clock's resolution.
///
/// The comparisons the mempool makes with a configured value are methods, so a negative one
/// behaves as it does in Haskell: [`Self::exceeded_by`] is `dur > soft`, [`Self::covers`] is
/// `mmDiffTime <= capacity`, and [`Self::timeout_micros`] is what `timeout` is given.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct DiffTime {
    nanos: i128,
}

impl DiffTime {
    /// From signed nanoseconds.
    pub const fn from_nanos(nanos: i128) -> Self {
        DiffTime { nanos }
    }

    /// From a number of seconds, as a JSON/YAML number gives it (floor to the nanosecond, as
    /// `realToFrac` into a fixed-point `DiffTime` floors to its resolution). `None` when the
    /// number is not finite, which a JSON number never is.
    ///
    /// aeson reads the number as the decimal it is written as, so it is the decimal that is
    /// floored: `1.001` is 1001000000 ns, where the product `1.001 * 1e9` is a little less. The
    /// shortest decimal that names an `f64` is the written one up to 15 digits.
    pub fn from_secs_f64(secs: f64) -> Option<Self> {
        if !secs.is_finite() {
            return None;
        }
        let decimal = secs.abs().to_string();
        let (whole, fraction) = decimal.split_once('.').unwrap_or((&decimal, ""));
        let (kept, cut) = fraction.split_at(fraction.len().min(9));
        // Only digits, so this fails on a number too large for the type alone.
        let magnitude = format!("{whole}{kept:0<9}")
            .parse::<i128>()
            .unwrap_or(i128::MAX);
        let nanos = if secs.is_sign_negative() {
            let rounded_away = i128::from(cut.bytes().any(|digit| digit != b'0'));
            (-magnitude).saturating_sub(rounded_away)
        } else {
            magnitude
        };
        Some(DiffTime { nanos })
    }

    /// The value in nanoseconds (negative for a negative `DiffTime`).
    pub const fn as_nanos(self) -> i128 {
        self.nanos
    }

    /// `dur > self`: a duration beyond this one (`Update.hs` L296, `dur > mempoolTimeoutSoft`).
    pub fn exceeded_by(self, dur: std::time::Duration) -> bool {
        (dur.as_nanos() as i128) > self.nanos
    }

    /// `total <= self` (`Update.hs` L426-428, `mmDiffTime <= mempoolTimeoutCapacity`): the
    /// durations summed so far fit within this one.
    pub fn covers(self, total: std::time::Duration) -> bool {
        (total.as_nanos() as i128) <= self.nanos
    }

    /// `diffTimeToMicrosecondsAsInt`, the number `timeout` is called with: whole microseconds,
    /// rounded down (si-timers 1.5.0.0 `MonadTimer/SI.hs` L49-55 and L268).
    pub fn timeout_micros(self) -> i128 {
        self.nanos.div_euclid(1_000)
    }
}

impl From<std::time::Duration> for DiffTime {
    fn from(d: std::time::Duration) -> Self {
        DiffTime {
            nanos: d.as_nanos() as i128,
        }
    }
}

impl fmt::Display for DiffTime {
    /// The `time` package's `show` of a `DiffTime`: seconds with trailing zeros chopped, `s`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.nanos < 0 { "-" } else { "" };
        let abs = self.nanos.unsigned_abs();
        let (secs, nanos) = (abs / 1_000_000_000, (abs % 1_000_000_000) as u32);
        if nanos == 0 {
            write!(f, "{sign}{secs}s")
        } else {
            let frac = format!("{nanos:09}");
            write!(f, "{sign}{secs}.{}s", frac.trim_end_matches('0'))
        }
    }
}

impl fmt::Debug for DiffTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Result of adding a transaction to the mempool.
#[derive(Debug)]
pub enum MempoolAddResult {
    /// Transaction was added successfully.
    Added,
    /// Transaction already exists in the mempool.
    AlreadyExists,
}

/// Error adding a transaction to the mempool.
#[derive(Debug)]
pub struct MempoolAddError(pub String);

impl fmt::Display for MempoolAddError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Snapshot of the mempool state for queries.
#[derive(Debug, Clone)]
pub struct MempoolSnapshot {
    pub tx_count: usize,
    /// Sum of the transactions' wire lengths.
    pub total_bytes: usize,
    /// Haskell's `msNumBytes`: the sum of every transaction's charge (`sizeTxF` + 4), the
    /// `sizeInBytes` of LocalTxMonitor's `MsgReplyGetSizes`.
    pub charged_bytes: usize,
    /// Haskell's `txMeasureByteSize capacity`: the byte capacity of the mempool when the
    /// snapshot was taken, the `capacityInBytes` of `MsgReplyGetSizes`.
    pub capacity_bytes: usize,
    /// Haskell's `snapshotSlotNo`: the slot the mempool judges txs at, the one after the tip of
    /// the ledger it is synced with (0 at the origin). LocalTxMonitor's `MsgAcquired` gives it.
    pub slot: u64,
    pub tx_hashes: Vec<TransactionHash>,
    /// The transactions of `tx_hashes`, in the same order. They are the pool's own objects, so
    /// a snapshot costs a reference per tx, and it keeps a tx that has left the pool since, as
    /// Haskell's `snapshotTxs` does.
    pub txs: Vec<Arc<Transaction>>,
}

/// Trait abstracting mempool operations.
///
/// This allows crates like `dugite-network` to interact with a mempool without
/// depending on the concrete `dugite-mempool` crate, keeping the coupling loose.
pub trait MempoolProvider: Send + Sync + 'static {
    /// Add a transaction to the mempool.
    fn add_tx(
        &self,
        tx_hash: TransactionHash,
        tx: Transaction,
        size_bytes: usize,
    ) -> Result<MempoolAddResult, MempoolAddError>;

    /// Add a transaction with explicit fee for priority ordering.
    fn add_tx_with_fee(
        &self,
        tx_hash: TransactionHash,
        tx: Transaction,
        size_bytes: usize,
        fee: Lovelace,
    ) -> Result<MempoolAddResult, MempoolAddError>;

    /// Check if a transaction is in the mempool.
    fn contains(&self, tx_hash: &TransactionHash) -> bool;

    /// Get a transaction by hash.
    fn get_tx(&self, tx_hash: &TransactionHash) -> Option<Transaction>;

    /// Get a transaction's size in bytes.
    fn get_tx_size(&self, tx_hash: &TransactionHash) -> Option<usize>;

    /// Get a transaction's raw CBOR bytes.
    fn get_tx_cbor(&self, tx_hash: &TransactionHash) -> Option<Vec<u8>>;

    /// Get all transaction hashes in FIFO order.
    fn tx_hashes_ordered(&self) -> Vec<TransactionHash>;

    /// Number of transactions in the mempool.
    fn len(&self) -> usize;

    /// Whether the mempool is empty.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Total bytes used by transactions in the mempool.
    fn total_bytes(&self) -> usize;

    /// Maximum number of transactions the mempool can hold.
    fn capacity(&self) -> usize;

    /// Haskell's `msNumBytes`: the sum of every pooled transaction's charge, `sizeTxF` plus
    /// 4 bytes of per-transaction overhead (as opposed to [`total_bytes`](Self::total_bytes),
    /// the wire lengths).
    fn charged_bytes(&self) -> usize;

    /// Haskell's `txMeasureByteSize capacity`: the byte capacity, twice the ledger's block
    /// body capacity (`maxBlockBodySize - 1024`) under the current protocol parameters.
    fn capacity_bytes(&self) -> usize;

    /// Snapshot of current mempool state.
    fn snapshot(&self) -> MempoolSnapshot;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::Hash;

    #[test]
    fn test_mempool_add_error_display() {
        let err = MempoolAddError("tx too large".to_string());
        assert_eq!(err.to_string(), "tx too large");
    }

    #[test]
    fn test_mempool_add_error_display_empty() {
        let err = MempoolAddError(String::new());
        assert_eq!(err.to_string(), "");
    }

    #[test]
    fn test_mempool_snapshot_construction() {
        let hashes = vec![Hash::from_bytes([0x01; 32]), Hash::from_bytes([0x02; 32])];
        let snap = MempoolSnapshot {
            tx_count: 2,
            total_bytes: 1024,
            charged_bytes: 1032,
            capacity_bytes: 178_176,
            slot: 7,
            tx_hashes: hashes.clone(),
            txs: hashes
                .iter()
                .map(|h| Arc::new(Transaction::empty_with_hash(*h)))
                .collect(),
        };
        assert_eq!(snap.tx_count, 2);
        assert_eq!(snap.total_bytes, 1024);
        assert_eq!(snap.tx_hashes.len(), 2);
    }

    #[test]
    fn test_mempool_snapshot_empty() {
        let snap = MempoolSnapshot {
            tx_count: 0,
            total_bytes: 0,
            charged_bytes: 0,
            capacity_bytes: 0,
            slot: 0,
            tx_hashes: vec![],
            txs: vec![],
        };
        assert_eq!(snap.tx_count, 0);
        assert!(snap.tx_hashes.is_empty());
    }

    // Test the default is_empty() implementation via a mock
    struct MockMempool {
        count: usize,
    }

    impl MempoolProvider for MockMempool {
        fn add_tx(
            &self,
            _: TransactionHash,
            _: Transaction,
            _: usize,
        ) -> Result<MempoolAddResult, MempoolAddError> {
            Ok(MempoolAddResult::Added)
        }
        fn add_tx_with_fee(
            &self,
            _: TransactionHash,
            _: Transaction,
            _: usize,
            _: Lovelace,
        ) -> Result<MempoolAddResult, MempoolAddError> {
            Ok(MempoolAddResult::Added)
        }
        fn contains(&self, _: &TransactionHash) -> bool {
            false
        }
        fn get_tx(&self, _: &TransactionHash) -> Option<Transaction> {
            None
        }
        fn get_tx_size(&self, _: &TransactionHash) -> Option<usize> {
            None
        }
        fn get_tx_cbor(&self, _: &TransactionHash) -> Option<Vec<u8>> {
            None
        }
        fn tx_hashes_ordered(&self) -> Vec<TransactionHash> {
            vec![]
        }
        fn len(&self) -> usize {
            self.count
        }
        fn total_bytes(&self) -> usize {
            0
        }
        fn capacity(&self) -> usize {
            100
        }
        fn charged_bytes(&self) -> usize {
            0
        }
        fn capacity_bytes(&self) -> usize {
            0
        }
        fn snapshot(&self) -> MempoolSnapshot {
            MempoolSnapshot {
                tx_count: self.count,
                total_bytes: 0,
                charged_bytes: 0,
                capacity_bytes: 0,
                slot: 0,
                tx_hashes: vec![],
                txs: vec![],
            }
        }
    }

    /// The written decimal is floored to the nanosecond, not its product with 10^9.
    #[test]
    fn diff_time_reads_the_decimal_as_written() {
        for (secs, nanos) in [
            (1.001, 1_001_000_000),
            (1.005, 1_005_000_000),
            (4.35, 4_350_000_000),
            (-0.067, -67_000_000),
            (0.0, 0),
            (-0.0, 0),
            (5.0, 5_000_000_000),
            (1e21, 1_000_000_000_000_000_000_000_000_000_000),
            // Below a nanosecond: towards minus infinity.
            (0.000_000_001_9, 1),
            (-0.000_000_001_9, -2),
            (-1e-10, -1),
            (1e300, i128::MAX),
        ] {
            assert_eq!(
                DiffTime::from_secs_f64(secs).map(DiffTime::as_nanos),
                Some(nanos),
                "{secs}"
            );
        }
        // Every millisecond of the usual range comes out whole, either side of zero.
        for ms in -5_000_i32..=5_000 {
            let secs: f64 = format!("{:.3}", f64::from(ms) / 1000.0).parse().unwrap();
            let read = DiffTime::from_secs_f64(secs).unwrap().as_nanos();
            assert_eq!(read, i128::from(ms) * 1_000_000, "{secs}");
        }
        assert!(DiffTime::from_secs_f64(f64::NAN).is_none());
        assert!(DiffTime::from_secs_f64(f64::INFINITY).is_none());
    }

    #[test]
    fn test_mempool_provider_is_empty_true() {
        let mp = MockMempool { count: 0 };
        assert!(mp.is_empty());
    }

    #[test]
    fn test_mempool_provider_is_empty_false() {
        let mp = MockMempool { count: 5 };
        assert!(!mp.is_empty());
    }
}
