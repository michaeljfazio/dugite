//! LSM-tree configuration with sensible defaults.
//!
//! Defaults are tuned for Cardano UTxO workloads (~36-byte keys, ~200-byte values,
//! ~20M entries on mainnet). The size ratio of 4 matches the Haskell cardano-node's
//! lsm-tree library.

/// Configuration for an LSM-tree instance.
#[derive(Debug, Clone)]
pub struct LsmConfig {
    /// Maximum memtable size in bytes before flushing to disk.
    /// Default: 64 MB.
    pub memtable_size: usize,

    /// Block cache size in bytes for SSTable page caching.
    /// Default: 256 MB.
    pub block_cache_size: usize,

    /// Bloom filter bits per key. 10 bits gives ~1% false positive rate.
    /// Default: 10.
    pub bloom_filter_bits_per_key: usize,

    /// Size ratio between levels (T). Each level is T times larger than the
    /// previous. Matches Haskell's lsm-tree default of 4.
    /// Default: 4.
    pub size_ratio: usize,

    /// SSTable page size in bytes. Should be a power of 2.
    /// Default: 65536 (64KB). Large enough for Cardano UTxO values with
    /// inline datums (max ~16KB). Oversized entries that exceed the page
    /// capacity are automatically placed in jumbo pages.
    pub page_size: usize,

    /// How much of a merge one write does, in bytes of entries merged, besides 16
    /// bytes for each byte written. Runs are merged by the writes that follow, so
    /// no write waits for a whole merge. A write is an insert, a delete or an
    /// operation of a batch; a flush does as much as 64 of them. `usize::MAX`: the
    /// flush that fills a level does all of the merge.
    /// Default: 4 KB.
    pub merge_work_per_write: usize,

    /// fsync new runs and the manifest before anything they replace is
    /// deleted, so a power loss cannot leave a manifest that names a run
    /// whose bytes never reached the disk. Disable only for throwaway stores
    /// (tests, benchmarks).
    /// Default: true.
    pub fsync: bool,
}

impl Default for LsmConfig {
    fn default() -> Self {
        LsmConfig {
            memtable_size: 64 * 1024 * 1024,     // 64 MB
            block_cache_size: 256 * 1024 * 1024, // 256 MB
            bloom_filter_bits_per_key: 10,
            size_ratio: 4,
            page_size: 65536,
            merge_work_per_write: 4 * 1024,
            fsync: true,
        }
    }
}

impl LsmConfig {
    /// Maximum entry size (key + value) that fits in a single normal page.
    /// Accounts for page header (10 bytes) and entry overhead (7 bytes per entry).
    /// Entries exceeding this size are handled via jumbo pages.
    pub fn max_entry_size(&self) -> usize {
        // page_header(10) + key_len(2) + key + tag(1) + value_len(4) + value
        self.page_size.saturating_sub(10 + 7)
    }

    /// Maximum number of pages in the block cache.
    pub fn cache_capacity(&self) -> usize {
        self.block_cache_size / self.page_size
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config() {
        let config = LsmConfig::default();
        assert_eq!(config.memtable_size, 64 * 1024 * 1024);
        assert_eq!(config.block_cache_size, 256 * 1024 * 1024);
        assert_eq!(config.bloom_filter_bits_per_key, 10);
        assert_eq!(config.size_ratio, 4);
        assert_eq!(config.page_size, 65536);
    }

    #[test]
    fn test_max_entry_size() {
        let config = LsmConfig::default();
        assert_eq!(config.max_entry_size(), 65536 - 10 - 7);
    }

    #[test]
    fn test_cache_capacity() {
        let config = LsmConfig::default();
        assert_eq!(config.cache_capacity(), 256 * 1024 * 1024 / 65536);
    }
}
