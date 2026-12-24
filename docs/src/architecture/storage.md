# Storage

Dugite's storage layer is implemented in the `dugite-storage` and `dugite-ledger` crates. It closely mirrors the cardano-node architecture with three distinct storage subsystems coordinated by ChainDB.

## Storage Architecture

```mermaid
flowchart TD
    CDB[ChainDB] --> VOL[VolatileDB<br/>In-Memory HashMap<br/>Recent blocks, forks too]
    CDB --> IMM[ImmutableDB<br/>Append-Only Chunk Files<br/>Finalized blocks]

    NEW[New Block] -->|add_block| VOL
    VOL -->|copy, more than k blocks deep| IMM

    READ[Block Query] -->|1. check volatile| VOL
    READ -->|2. fallback to immutable| IMM

    ROLL[Rollback] -->|select an earlier block| VOL

    LS[LedgerState] --> UTXO[UtxoStore<br/>dugite-lsm LSM tree<br/>On-disk UTxO set]
    LS --> DIFF[DiffSeq<br/>Last k UTxO diffs<br/>For rollback]
```

## Block Storage

### ImmutableDB (Append-Only Chunk Files)

The ImmutableDB stores finalized blocks in append-only chunk files on disk. This matches cardano-node's ImmutableDB design — blocks are simply appended to files and are inherently durable without any snapshot mechanism.

Properties:
- **Always durable** — append-only writes survive process crashes without special persistence logic
- **No LSM tree** — plain chunk files, no compaction or memtable overhead
- **Sequential access** — optimized for the append-heavy, read-sequential block storage workload
- **Secondary indexes** — slot-to-offset and hash-to-slot mappings for efficient lookups
- **The chunk being written is part of the chain** — every appended block is visible to every
  lookup (by hash, slot, point or range) at once, in chain order. A lookup that cannot read a chunk
  is an error, never a skipped block: the ChainSync and BlockFetch servers end the session on it, and
  the node stops, as cardano-node does
  (see [Stored blocks cannot be read](../reference/troubleshooting.md#stored-blocks-cannot-be-read))
- **Memory-mapped block index** — on-disk open-addressing hash table (`hash_index.dat`) provides 3-5x faster lookups than in-memory HashMap while using near-zero RSS

### Crash Recovery & Integrity

A 2026-07-28 preprod incident (a hard stop that lost the active chunk's secondary index and
wedged sync for every peer) drove a durability hardening pass across the ImmutableDB, shipped in
v2.4.0 (#926-#929):

- **Per-append secondary-index writes** — each block's secondary-index entry is written to disk
  as it is appended (`active.secondary_file.write_all(...)` per block), not buffered in memory
  until a clean shutdown. Previously a hard stop lost every index entry written since the node
  started, even though the block data itself was already durable.
- **Open-time reconciliation in both open paths** — `ImmutableDB::open()` (read-only) and
  `open_for_writing()` both run `reconcile_chunks_on_disk()` before any other file is touched.
  Older versions only validated on the read-only path, so the node's own write-mode startup never
  checked for damage.
- **Tail-chunk CRC verification and truncation** — every block in the highest-numbered
  ("tail") chunk is CRC32-verified; a chunk's true recoverable end is recovered by scanning for
  the last CRC-matching `0x82`-envelope boundary, and the file is truncated to that verified
  prefix. Damage strictly below the tail is refused with a hard `InconsistentChunk` error rather
  than silently repaired.
- **`.chunk.orphaned` quarantine** — a non-empty tail chunk with no matching secondary index is
  renamed to `<num>.chunk.orphaned` and excluded from the chain, preserved on disk for manual
  inspection instead of being silently skipped or overwritten.
- **Cross-chunk boundary linkage** — adjacent chunks are checked so the first block of a chunk
  correctly chains onto the previous chunk's tip (`prev_hash`), the dugite equivalent of
  Haskell's `ChunkFileDoesntFit`. Per-chunk CRC checks alone are not sufficient to catch this — an
  internally-valid orphan island can still pass every per-chunk check while being disconnected
  from the canonical chain.
- **`tip.meta` clamping** — the cached tip metadata is only trusted when it matches the last
  indexed entry's `(slot, hash)`; otherwise it is clamped to the true indexed tip (recovering the
  correct block number by decoding the tip block) and rewritten.
- **`immutable/clean` marker** — a small `clean` marker file is written by the shutdown flush
  and removed, durably, before the first change to the stored blocks after that. Its presence gates whether the
  memory-mapped `hash_index.dat` can be reused as-is; its absence (an unclean stop) forces a
  rebuild, since mmap pages may have reached disk in an order that leaves stale offsets behind.
  An empty marker is one of v2.8.0 or older. Those versions could leave blocks out of the stored chain,
  so it does not vouch for the blocks: the first start checks every one of them.
- **Exclusive directory lock** — `ChainDB::open` takes an advisory `flock(2)` on `<database-path>/lock`
  before touching any other file (the dugite equivalent of Haskell's `withLockDB`). A second
  process opening the same `--database-path` fails fast, naming the holder's pid, instead of both
  processes silently interleaving writes into the same chunk files.

**Operational consequence:** always stop dugite-node with `SIGTERM`, never `SIGKILL`. A graceful
stop runs the shutdown flush (writes the `clean` marker, fsyncs the tail chunk's index); a killed
process leaves `clean` absent and relies entirely on the open-time reconciliation above to recover
— safe, but strictly more expensive and unnecessary to trigger routinely.

### VolatileDB (In-Memory HashMap)

The VolatileDB stores recent blocks in an in-memory `HashMap`: the newest k blocks of the selected chain (2,160 on mainnet) and a few more between two copies, or as many as `DUGITE_VOLATILE_RETAIN` says if that is more than k, and the blocks of every fork from the same slots. This enables:

- **Fast reads** — no disk I/O for recent blocks
- **Efficient rollback** — another chain is selected without touching disk; the blocks left behind stay stored
- **Simple eviction** — when a block becomes k-deep, it is flushed to the ImmutableDB

The VolatileDB is held in memory and backed by a write-ahead log (`volatile/`). On restart the WAL is replayed, blocks that do not connect to the ImmutableDB tip stay stored but are not selected, and the selection is rebuilt from what remains, anchored at the ImmutableDB tip, as Haskell's `initialChainSelection` does. The last k blocks are therefore still volatile, and can still be rolled back, after a restart.

**Blocks of forks.** A fork is not deleted for having lost, because it can win again. All blocks from before the slot of the ImmutableDB tip, of any fork, are deleted 60 to 70 seconds after the copy that moved the tip there. There is no limit on the number of fork blocks or on their size, neither here nor in cardano-node. In practice they are few: a block is only fetched if its chain is better than the selected one at that moment and leaves it at most k blocks from the tip, and a block at or below the block number of the ImmutableDB tip is not stored. While the selected chain does not grow, nothing is copied and nothing is deleted. The log on disk (`volatile/`) holds the same blocks, and up to 400 MiB of blocks that are already copied or deleted, or as much again as the stored blocks if those are more than 400 MiB.

### ChainDB

ChainDB is the unified interface for block storage. It coordinates the ImmutableDB and VolatileDB:

1. New blocks arrive from peers and are added to the **VolatileDB**
2. Once a block on the selected chain is more than **k** blocks deep, it may be flushed from the VolatileDB to the **ImmutableDB**. k is consensus's security parameter, the Shelley genesis `securityParam` (2160 on mainnet). The Byron genesis k fixes only the ImmutableDB chunk size (`10 * k` slots). At runtime the copy runs at least every 256 applied blocks, so somewhat more than k blocks can be volatile for a short time. `DUGITE_VOLATILE_RETAIN` keeps a wider window while the node runs, as a number of blocks; a value below k counts as k. More blocks volatile means more blocks validated again after a crash. On a graceful shutdown it flushes down to exactly k blocks below the tip (or k below the ledger tip when the ledger lags). It does so for 5 seconds at most, and the next session copies what is left. So no block within k of the tip ever reaches the ImmutableDB.
3. Flushed blocks are removed from the VolatileDB

The ChainDB write for a new block always happens **before** that block is applied to the ledger
state — never the reverse. If the node crashes between the two steps, the block is durably stored
but not yet reflected in the ledger, so recovery simply re-applies it; the opposite ordering could
leave the ledger ahead of durable storage with no way to recover the block that produced that
state.

When querying for a block:
1. The VolatileDB is checked first (fast, in-memory)
2. If not found, the ImmutableDB is consulted (disk-based)

### Block Range Queries

ChainDB supports querying blocks by slot range:
- VolatileDB scans its HashMap for matching slots
- ImmutableDB uses secondary indexes for slot range scanning
- Results from both databases are merged

## UTxO Storage (UTxO-HD)

The UTxO set is stored on disk using `dugite-lsm`, a pure Rust LSM tree. This matches Haskell cardano-node's UTxO-HD architecture, where the UTxO set lives in an LSM-backed on-disk store rather than entirely in memory.

### UtxoStore

The `UtxoStore` (in `dugite-ledger`) wraps a dugite-lsm `LsmTree` and provides:

- **Disk-backed UTxO set** — the full UTxO set lives on disk, not in memory
- **Efficient point lookups** — bloom filters for fast negative lookups
- **Batch writes** — UTxO inserts and deletes are batched per block
- **Snapshots** — periodic snapshots for crash recovery

dugite-lsm is configured via storage profiles that maximize available system memory:

| Profile | Target System | Memtable | Block Cache | Expected RSS |
|---------|--------------|----------|-------------|-------------|
| `ultra-memory` | 32GB | 2GB | 16GB | ~24GB |
| `high-memory` (default) | 16GB | 1GB | 8GB | ~14GB |
| `low-memory` | 8GB | 512MB | 4GB | ~7GB |
| `minimal` | 4GB | 256MB | 1.5GB | ~3GB |

The expected RSS is an estimate. For what has been measured, and for mainnet, see
[Memory](../running/mithril.md#memory).

All profiles use 10 bits per key bloom filters and hybrid compaction (tiered L0, leveled L1+).

### DiffSeq (Rollback Support)

The `DiffSeq` (in `dugite-ledger`) maintains the last k blocks of UTxO diffs, enabling rollback without replaying blocks:

- Each block produces a `UtxoDiff` recording which UTxOs were added and removed
- The `DiffSeq` holds the last k=2160 diffs
- On rollback, diffs are applied in reverse to restore the UTxO set

### io_uring Support (Linux)

On Linux with kernel 5.1+, enable io_uring for async I/O in the UTxO LSM tree:

```bash
cargo build --release --features io-uring
```

On other platforms (macOS, Windows), the feature flag is accepted but falls back to synchronous I/O automatically.

## Snapshot Policy

- **At the tip**: a snapshot at every multiple of 40k slots, the default of ouroboros-consensus: once a day on mainnet (86,400 slots) and every 4.8 hours on preview, 5 minutes to 6 hours after the slot so that nodes do not write at the same time. Also one soon after each start, one at each epoch boundary (on the public networks a multiple of 40k slots anyway), and one at a clean stop.
- **Bulk sync**: a snapshot at an epoch boundary, at most every 30 minutes (`SnapshotMinIntervalBulkSync`). This is dugite's own rule.
- **After a crash**: the node goes on from the newest snapshot that is k blocks deep. On mainnet it replays between about 2,160 and 7,600 blocks. It validates the last 2,160 in full and reapplies the others, which is much faster. With `DUGITE_VOLATILE_RETAIN` above k it validates more of them.
- **Retention**: the newest 2 ledger snapshots (`--snapshot-max-retained`) are always kept. So are the snapshot a restart would start from (the newest one at least k blocks deep on the selected chain, or on the immutable chain) and every snapshot newer than it, each with its UTxO store snapshot. Two more are kept for a chain switch at the start: the newest one at or below the ImmutableDB tip, which every stored fork branches off at or above, and the oldest one above that tip, which takes its place later. Another two are kept in the same way one chunk (10k slots, 6 hours on mainnet) below the ImmutableDB tip: if a start finds damage in the last chunk and cuts it off, the ledger goes on from there instead of from genesis. That needs a snapshot older than the damage. After a Mithril import there is none older than the import, so damage in the last chunk soon after it still means a replay from genesis or a new import; a database synced from genesis has none either until the ImmutableDB tip is a chunk past its oldest kept snapshot. This is a minimum, not a cap. At nominal density there is at most one periodic snapshot above the start point, and the four older ones, each with its UTxO store snapshot. Restarts, shutdown snapshots, and a chain below nominal density add to that; k + 1 is the only hard bound.

Ledger snapshots include the full ledger state (stake distribution, protocol parameters, governance state, etc.). The UTxO set is persisted separately via the UtxoStore's LSM snapshots.

## Tip Recovery

When the node restarts:
1. The ImmutableDB tip is read from the chunk files (always durable)
2. The VolatileDB starts empty (in-memory state is rebuilt)
3. The ledger state is restored from the most recent snapshot
4. The UTxO set is restored from the UtxoStore's LSM snapshot
5. The node resumes syncing from the recovered tip

## Disk Layout

```
database-path/
  lock                # Advisory flock held for the ChainDB's lifetime (#929)
  immutable/          # ImmutableDB — chunk and index files live flat, not nested
    00000.chunk       # Block data, one file per chunk
    00000.secondary   # Per-chunk secondary index (slot/hash -> offset), written per block append
    00001.chunk
    00001.secondary
    ...
    tip.meta          # Cached (slot, hash, block_no) tip — clamped to the indexed chain if stale
    clean             # Zero-byte marker written on graceful shutdown; absent after a hard stop
    hash_index.dat    # Mmap block index (open-addressing hash table)
  utxo-store/         # dugite-lsm database (UTxO set)
    active/           # Current SSTables
    snapshots/        # Durable snapshots
  ledger/             # Ledger state snapshots
```

## Performance Considerations

- **Block writes** — append-only chunk files provide consistent write performance without compaction pauses
- **UTxO lookups** — LSM tree with bloom filters provides efficient point lookups for transaction validation
- **Memory usage** — the VolatileDB holds the newest k blocks of the selected chain in memory (2,160 on mainnet, with full 90 KB blocks about 200 MB), and the blocks of forks from the same slots. The UTxO set lives on disk, significantly reducing memory pressure compared to an all-in-memory approach
- **Batch size** — the flush batch size balances memory usage against write efficiency

## Storage Profiles

Dugite provides four storage profiles sized to maximize available system memory:

```bash
# Select a profile via CLI
./dugite-node run --storage-profile high-memory ...

# Override individual parameters
./dugite-node run --storage-profile low-memory --utxo-block-cache-size-mb 4096 ...
```

Profiles can also be set in the node configuration file:

```json
{
  "storage": {
    "profile": "high-memory",
    "utxoBlockCacheSizeMb": 8192
  }
}
```

Resolution order: profile defaults < config file overrides < CLI overrides.

## Fork Recovery & ImmutableDB Contamination

### Background

Early versions flushed the **whole** VolatileDB to the ImmutableDB on graceful shutdown. A forged block that had lost a slot battle could then be persisted permanently, contaminating the append-only ImmutableDB and breaking intersection on reconnect. That is no longer the case. The shutdown flush moves only selected-chain blocks more than k deep, as Haskell's `copyToImmutableDB` does, and Haskell's `closeDB` copies nothing at all. Fork blocks and the last k selected blocks stay in the VolatileDB across the restart. `restart_rollback_tests` in `dugite-node` pins this: after a stop the ImmutableDB ends exactly k blocks below the tip, a longer fork up to k deep is adopted after the restart, a deeper one is refused, and a kill -9 during the shutdown flush loses no block.

The detection and recovery paths below still guard databases written by those early versions, and Mithril imports.

### Detection

- The ChainSync client offers each peer a selection of the last k blocks of our chain and the block before them, and nothing older, as cardano-node does. A peer that has none of them is given up and asked again later.
- If the ImmutableDB holds a block that the network does not have, every peer is given up that way. The node goes on, and logs a warning for each such peer with our immutable tip and the peer's tip (no warning when the peer is behind us), and an error when no peer has shared our chain for five minutes.

### Recovery

- **Case A (Origin intersection):** The volatile DB is cleared, the ledger state is reset, and the node reconnects from genesis. This is the fallback when no valid intersection can be found.
- **Case B (Intersection behind ledger):** A targeted ImmutableDB replay is performed up to the intersection slot using a detached LSM store, achieving approximately 50K blocks/second replay speed. This avoids a full resync while restoring the ledger to a consistent state.

## Benchmarks

Run storage benchmarks with:

```bash
# Storage benchmarks (block index, ImmutableDB, ChainDB, scaling to 1M entries)
cargo bench -p dugite-storage --bench storage_bench

# UTxO store benchmarks (insert, lookup, apply_tx, LSM configs, scaling to 1M entries)
cargo bench -p dugite-ledger --bench ledger_bench

# Crypto benchmarks (Ed25519, blake2b keyhash)
cargo bench -p dugite-crypto --bench crypto_bench

# Hash benchmarks (blake2b_256, blake2b_224, batch hashing)
cargo bench -p dugite-primitives --bench primitives_bench
```

Results are saved to `target/criterion/` with HTML reports.
