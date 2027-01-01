# Mithril Snapshot Import

Syncing a Cardano node from genesis can take a very long time. Dugite supports importing [Mithril](https://mithril.network/)-certified snapshots of the immutable database to drastically reduce initial sync time.

## How It Works

Mithril is a stake-based threshold multi-signature scheme that produces certified snapshots of the Cardano immutable database. These snapshots are verified by Mithril signers (stake pool operators) and made available through Mithril aggregator endpoints.

The import process:

1. Queries the Mithril aggregator for the latest available Cardano Database (V2) snapshot
2. Verifies the STM certificate chain back to the network's pinned genesis verification key
3. Downloads the snapshot archive (compressed with zstandard)
4. Extracts the cardano-node chunk files
5. Parses each block using Dugite's in-house multi-era CBOR decoder
6. Bulk-imports blocks into Dugite's ImmutableDB (append-only chunk files)
7. Imports the ancillary archive (the Haskell ledger state at the immutable tip) unless disabled

## Usage

```bash
dugite-node mithril-import \
  --network-magic <magic> \
  --database-path <path> \
  --temp-dir <folder on the same disk>
```

Give `--temp-dir` a folder on the disk of the database: see
[Disk Space Requirements](#disk-space-requirements).

Or via the justfile wrapper, which builds the release binary if needed and picks
the magic and database path for you (`./db-<network>`):

```bash
just mithril-import preprod     # preprod | mainnet | preview
```

The wrapper passes no `--temp-dir`. If the system's temp folder is on another disk, use the
command above.

### Arguments

| Argument | Default | Description |
|----------|---------|-------------|
| `--network-magic` | `764824073` | Network magic (764824073=mainnet, 2=preview, 1=preprod) |
| `--database-path` | `db` | Path to the database directory |
| `--temp-dir` | system temp | Folder for the download and the unpacked files. It should be on the disk of the database: see [Disk Space Requirements](#disk-space-requirements) |
| `--skip-if-present` | `false` | End successfully, without a download, if the database has blocks already. See [Skipping an import](#skipping-an-import) |
| `--include-ancillary` | `true` | Download and import the Mithril ancillary archive (Haskell ledger state at the immutable tip). When enabled, the node does not have to replay the chain. See [Mithril Ancillary — Trust Model](./mithril-ancillary.md) |
| `--no-include-ancillary` | — | Skip the ancillary download. Equivalent to `--include-ancillary=false`, provided because the negated form reads better in scripts. Conflicts with `--include-ancillary` |
| `--allow-stale-pparams` | `false` | Continue even if the ancillary download fails — falls back to genesis-default protocol parameters at the imported tip (issue #335). NOT recommended for production |
| `--mithril-genesis-vkey` | pinned | Override the Mithril genesis verification key, for private networks. Must be a JSON hex-encoded Ed25519 verification key string |
| `--skip-certificate-verification` | `false` | **UNSAFE, testing only.** Trust the snapshot digest from the aggregator without verifying the certificate chain |

All the standard logging flags (`--log-output`, `--log-format`, `--log-level`, …)
also apply to `mithril-import`. See [Logging](./logging.md).

### Examples

**Mainnet:**

```bash
dugite-node mithril-import \
  --network-magic 764824073 \
  --database-path ./db-mainnet \
  --temp-dir ./mithril-tmp
```

**Preprod testnet:**

```bash
dugite-node mithril-import \
  --network-magic 1 \
  --database-path ./db-preprod \
  --temp-dir ./mithril-tmp
```

**Preview testnet:** Preview entered the Dijkstra era on 28 December 2026, and this version of dugite cannot follow it. The
import downloads the snapshot, stops with an error that names the first block of that era, and
does not replace the database.

## Mithril Aggregator Endpoints

Dugite automatically selects the correct aggregator for each network:

| Network | Aggregator URL |
|---------|---------------|
| Mainnet | `https://aggregator.release-mainnet.api.mithril.network/aggregator` |
| Preview | `https://aggregator.pre-release-preview.api.mithril.network/aggregator` |
| Preprod | `https://aggregator.release-preprod.api.mithril.network/aggregator` |

## Interruption and Re-Runs

An interrupted import **restarts from scratch**. The temporary download
directory is cleared at the start of every run so chunk files from a different
snapshot cannot leak into the new one, and the Mithril client re-fetches
everything. There is no partial-download resume.

Importing into a directory that is in use before **replaces the database there**, unless you
give `--skip-if-present`. After the
download is complete and checked, `mithril-import` deletes `immutable/`, every
`ledger-snapshot*` file, `utxo-store/` and an older `haskell-ledger/`. To keep the old
database, give a new directory with `--database-path`.

It is refused while a node runs on the directory (both take the lock `<db>/lock`), and for
the database of another network. Stop the node with SIGTERM first.

### An import that was interrupted while it replaced the database

Before its first change to the database, the import writes the file
`mithril-import-unfinished` there, and it deletes that file after the last one. If the import
is killed in between, blocks or ledger state may be missing or old. So

- `dugite-node run` refuses to start on that directory and changes nothing;
- the next `mithril-import` does the whole import again, also with `--skip-if-present`. It
  deletes the blocks that are there before the download, so that the disk needs no room for
  both. If the import was killed just after it had written the file, these are all the blocks
  of the old database, and they are deleted too.

Do not delete the file by hand. To sync from genesis instead, delete everything in the
directory. An import that is killed during the download has not changed the database. Neither
has one that ends with `Ancillary requested but no ledger/ directory was unpacked`: it stops
before the file is written. In both cases the next import downloads everything again, unless
`--skip-if-present` finds the old blocks.

### Skipping an import

With `--skip-if-present` the command ends successfully, before any network access, if there
are blocks in `<db>/immutable`, from an import or from a sync. It logs
`The database has blocks already: nothing is imported`. This is for a script or an init
container that runs at every start.

- It does not look at how old the blocks are, or whether they are damaged. The node checks
  that at its start.
- A database that is marked for another network, or whose first block names another one, is
  refused and not skipped. If neither tells, it is skipped, and the node compares the first
  block with its genesis at the start.
- It is refused while a node runs on the directory, as without the option.
- If an earlier import was killed while it deleted its temporary files, they are deleted now,
  provided that `--temp-dir` is the same folder and is inside the database directory.

An import by a version without this option left no `mithril-import-unfinished`. If such an
import was interrupted, run the import once without `--skip-if-present`.

Download concurrency is tunable via `DUGITE_MITHRIL_DOWNLOAD_PARALLELISM`
(per-immutable-file, default 20, clamped to 1–32).

## After Import

Once the import completes, start the node normally. It will detect the imported blocks and resume syncing from where the snapshot left off:

```bash
dugite-node run \
  --config config/mainnet/config.json \
  --topology config/mainnet/topology.json \
  --database-path ./db-mainnet \
  --socket-path ./node.sock \
  --host-addr 0.0.0.0 \
  --port 3001
```

The first start turns the imported ledger state, `haskell-ledger/` in the database
directory, into the node's own ledger snapshot and UTxO store, and deletes that folder. It
has to be an ordinary folder: the node cannot rename a mount point.

### If the first start stops

The message names the cause and says what to do. No UTxO store was wiped, unless the disk
failed during the import.

| The message says | What to do |
|---|---|
| the state is that of a block, and `the stored blocks end at` another | Import a later Mithril snapshot. Without one, delete `haskell-ledger/`: the node then starts from its own snapshot or replays from genesis |
| `the stake is not that of the UTxO set` | Import another Mithril snapshot, and report the message. A restart changes nothing |
| `The reward update in the ledger state cannot be taken over` | Import another Mithril snapshot. The state can be valid, but dugite cannot continue it and pay the same rewards as cardano-node. A snapshot from the next epoch does not have this reward update |
| the folder cannot be renamed | Make it an ordinary folder that the node may rename, and restart |
| the state `is imported and saved`, but its folder is still there | Delete `haskell-ledger/` and restart. The node starts from the imported state |
| the state `cannot be used`, and the node has no ledger snapshot of its own | If the message names a wrong checksum or a missing file, import again, without `--skip-if-present`. If this version cannot read the files (another format), a new import gives the same result: wait for a version that can. Or delete `haskell-ledger/`: the node then replays from genesis, which can take very long on mainnet |
| a file or the store cannot be read or written | Repair the disk or the permissions and restart. The import begins again |

Two cases do not stop a node that can start from a ledger snapshot of its own. If that one is
newer, it logs `The ledger state of a Mithril import is not used`. If the files are damaged,
cannot be decoded, or have a reward update that cannot be taken over, it logs
`Failed to import Haskell ledger snapshot`. One of these two lines comes at every start until you
delete `haskell-ledger/`: the first, as soon as the node has saved a newer ledger snapshot of its own.

If there is a `haskell-ledger/` without a folder named after a slot in it, the node logs that it
`holds no Mithril import` and starts without it.

Stop the node with **SIGTERM**, never `kill -9` — a hard kill risks the active
ImmutableDB chunk's index. See
[Stopping the Node](./configuration.md#stopping-the-node).

## When a Re-Import Is Required

The on-disk ledger snapshot carries a `SNAPSHOT_VERSION`. When a release bumps
it, the old snapshot is rejected on load and the node replays the stored blocks from
genesis; when the *import* format itself changed, a full
`mithril-import` is required instead.

| Upgrading from | Action needed |
|----------------|---------------|
| Before v2.1.0 | **Full `mithril-import` required.** Pre-v2.1.0 imports discarded governance roots (`Proposals.pRoots`), which silently corrupts reward calculation — see issue #898. Re-import; a replay will not repair it |
| Synced from genesis before v2.0.1 | **Full `mithril-import`**, or a new sync: Byron epoch boundary blocks can be missing |
| v2.1.0 to v2.8.0, to the first release after v2.8.0 | None is needed. But the node replays the whole chain from genesis at the first start, which can take very long on mainnet (not measured). See [Upgrading](../reference/upgrading.md#release-after-v280) |

v2.4.0 additionally introduced two new files inside the database directory —
`lock` and `immutable/clean`. Both are created automatically; no operator action
is required.

## Memory

The first start turns the imported ledger state into the node's own snapshot and UTxO store, and
then starts from them, in one process. Measured on mainnet's ledger state of slot
206409592 (epoch 675, December 2026) with 10,731,155 unspent outputs:

| Step | Highest memory | Time |
|---|---|---|
| Import of the ledger state and the start from it (the first start) | 10.24 GiB | 87 s |
| A later start from the imported state | 9.19 GiB | 43 s |

What these figures are:

- One run each, with a development build after v2.8.0 and the UTxO store settings of the default
  `high-memory` profile, on macOS on Apple silicon. The figure is the memory footprint that macOS
  reports for the process. Linux has not been measured.
- They cover the ledger state and the UTxO store only. The chain's blocks, the connections to
  peers and the sync were not part of the run. **A full node on mainnet needs more, and how much
  has not been measured.**
- The download and the unpacking by `mithril-import` were not part of it either.
- The UTxO set grows and shrinks with the chain, and the memory with it.
- While the UTxO store merges its files, it holds 16 bytes for each entry that it merges: by
  calculation 0.17 to 0.21 GiB for the largest merge of a set of 11 million outputs. A merge is done
  in small parts by the writes, so at the tip of the chain this lasts for hours to days.

A full node has been measured on preprod: the first start from a Mithril snapshot with 4,645,739
unspent outputs and 5.5 million blocks, on to the tip of the network, and two later starts.

| Start | Highest footprint | Highest resident memory | Duration of the run |
|---|---|---|---|
| Import of the ledger state, start and sync to the tip | 4.21 GiB | 7.91 GiB | 32 minutes |
| A later start, after a clean stop | 3.87 GiB | 5.37 GiB | 11 minutes |
| A later start, after `kill -9` | 3.94 GiB | 6.10 GiB | 11 minutes |

One run each, on the same system and with the default profile, and with debug logging for three
modules. The resident memory includes the pages of files that the system keeps in memory for the
process. The footprint does not. The highest footprint came in the first minute. Longer runs have
not been measured, and the block cache of the UTxO store can grow up to the size that the profile
gives it (8 GB by default).

**The in-memory UTxO backend** (`--utxo-backend in-memory`) keeps the whole UTxO set in the memory of
the process, so the memory grows with the set. The default store has the set on disk, and holds only
its memtable and its block cache in memory. The in-memory backend also writes the UTxO set into every
ledger snapshot, and reads it from there at each start. It has not been measured with this import.
The node warns at each start with it, and advises against it for mainnet.

What follows for the choice of a machine:

- **Mainnet:** 8 GB are not enough with the default profile: the ledger state and the UTxO store
  alone needed 9.19 GiB. The default profile is made for 16 GB of free memory, and whether that is
  enough for a full mainnet node has not been measured. Plan for 24 to 32 GiB, the limit that
  [Kubernetes Deployment](./kubernetes.md#resources) names for the bulk sync.
- **Preprod:** the runs above stayed well below the 16 GB that the default profile is made for.
- **A smaller [storage profile](../architecture/storage.md#storage-profiles)** makes only the
  memtable and the block cache smaller, not the ledger state. The smaller profiles have not been
  measured with this import.

The release notes of cardano-node 11.2.4 name 8 GB of RAM for a node with its `OnDisk` backend
("pending confirmation"). Dugite does not reach that yet on mainnet: both steps of the first table
need more.

## Disk Space Requirements

Mithril snapshots are large. Approximate sizes (which grow over time):

| Network | Compressed Archive | Extracted | Final DB |
|---------|-------------------|-----------|----------|
| Mainnet | not measured | ~239 GB (December 2026, by the aggregator) | the same, plus the UTxO store and ledger snapshots |
| Preview | ~5-10 GB | ~10-20 GB | ~8-15 GB |
| Preprod | ~15-25 GB | ~30-50 GB | ~20-35 GB |

The temporary directory needs enough space for both the compressed archive and the extracted files. After import, temporary files are automatically cleaned up.

**Put `--temp-dir` on the same disk as `--database-path`.** The import then moves the files
into the database. From another disk or volume it has to copy them, and then:

- both need room for the whole unpacked snapshot, because the temporary files are deleted
  only after the copy;
- the import does not mark the database as clean, so the first start of the node checks every
  stored block.

Without `--temp-dir` the import uses the system's temp folder (`$TMPDIR`, or `/tmp`). On many
servers that is small, in memory (tmpfs) or on another disk. If the database directory is a
mount point, a folder beside it is on another disk too: use one inside the mounted volume.

An old database in `--database-path` is deleted only after the download, so the disk needs
room for both.
