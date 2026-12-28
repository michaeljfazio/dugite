# Troubleshooting

Common issues and their solutions when running Dugite.

## Build Issues

### Compilation is slow

The initial build compiles all dependencies from source, which takes several minutes. Subsequent builds are much faster due to cargo caching.

For faster development iteration, use debug builds:

```bash
cargo build  # debug mode, faster compilation
```

Only use `--release` when running against a live network.

## Connection Issues

### Cannot connect to peers

**Symptoms:** Node starts but never receives blocks. Logs show connection failures.

**Possible causes:**

1. **Firewall blocking outbound connections on port 3001.** Ensure outbound TCP connections to port 3001 are allowed.

2. **Incorrect network magic.** The node takes its magic from the Shelley genesis file the config names (`networkMagic`), and the startup `Network` log line shows the magic it resolved. Verify that it matches the target network:
   - Mainnet: `764824073`
   - Preview: `2`
   - Preprod: `1`

3. **DNS resolution failure.** If topology uses hostnames, ensure DNS is working:
   ```bash
   nslookup preprod-node.play.dev.cardano.org
   ```

4. **Stale topology.** Peer addresses may change. Download the latest topology from the [Cardano Operations Book](https://book.world.dev.cardano.org/).

### Handshake failures

**Error:** `Handshake failed: version mismatch`

Dugite proposes N2N versions **15 and 14** (preferring 15) and N2C version
**23** only, as cardano-node 11.2 does. This error usually means the peer supports
neither N2N 14 nor 15, or that a local client (`cardano-cli`, a wallet, ogmios) is
older than cardano-node 10.7.0, which introduced N2C 23. Note that network-magic mismatch produces a *refusal*, not a version
mismatch — check both. Ensure you are connecting to an up-to-date cardano-node:
- **Mainnet / Preprod:** cardano-node 10.x+ required
- **Preview:** this version of dugite cannot follow it since 28 December 2026, when it entered the Dijkstra era

## Socket Issues

### Cannot connect to node socket

**Error:** `Cannot connect to node socket './node.sock': No such file or directory`

**Solutions:**

1. **Node is not running.** Start the node first.

2. **Wrong socket path.** Verify the socket path matches what the node was started with:
   ```bash
   dugite-cli query tip --socket-path /path/to/actual/node.sock --testnet-magic 2
   ```

3. **Permission denied.** Ensure the user running the CLI has read/write access to the socket file.

4. **Stale socket file.** If the node crashed, the socket file may remain. Delete it and restart:
   ```bash
   rm ./node.sock
   dugite-node run ...
   ```

### Socket permission denied

**Error:** `Permission denied (os error 13)`

The Unix socket file inherits the permissions of the process that created it. Ensure both the node and CLI processes run as the same user, or adjust the socket file permissions.

## Stopping the Node

**Always stop the node with SIGTERM (or SIGINT / `Ctrl-C`). Never `kill -9`.**

On SIGTERM the node demotes its peers, flushes volatile blocks to the
ImmutableDB, fsyncs the chunk and secondary index files, writes the primary
index and `tip.meta`, persists the mmap block index, stamps the
`immutable/clean` marker, and finally saves a ledger snapshot. The flush and
persist phase has a 30 s budget; the final snapshot, with the UTxO store's part of it, is
given up when it has written nothing for 120 s. Wait for the process to actually exit.

If the node is stuck and cannot begin with this within 90 s, it exits by itself
without these steps. If it had stored blocks since its start, there is then no
marker, and the next start checks every stored block.

Give the node 300 s before a SIGKILL. A stop that is stuck ends by itself after 250 s
at most.

| Supervisor | Setting | |
|---|---|---|
| systemd | `TimeoutStopSec=300` | in the units we ship |
| Kubernetes | `terminationGracePeriodSeconds: 300` | the Helm chart's default |
| Docker | `--stop-timeout 300` for `docker run`, or `docker stop --time 300` | Docker's default is 10 s |
| Docker Compose | `stop_grace_period: 300s` | Compose's default is 10 s |

**During the ledger replay of a start**, a stop saves a ledger snapshot of what is
replayed so far and exits; the next start goes on from there. Only in the last part of
the replay, among the newest blocks, which are still in the VolatileDB, it saves
none, because a start cannot begin among them: the next one goes on from the snapshot
before. The 90 s do not end it
while a step of the replay finishes or the snapshot is being written. Measured on
preprod with 1.1 million UTxOs, by a version that also rebuilt its indexes on a stop:
8 s. For mainnet it is not measured yet.

If the node is killed all the same, the next start goes on from the
last snapshot. A replay saves one every 30 minutes, so at worst it loses the work of
the last 30 minutes and of a save under way. In the first 30 minutes there is none yet,
and the replay begins again where it began.

After a power cut the same holds: a snapshot counts as saved only when its files have been
forced to the disk. (Where the file system cannot do that for a folder, the node logs a
warning, and the newest snapshots can be lost.) If one is damaged all the same, see
[A damaged ledger snapshot is deleted on startup](#a-damaged-ledger-snapshot-is-deleted-on-startup)
and
[The start stops: a UTxO store snapshot is damaged](#the-start-stops-a-utxo-store-snapshot-is-damaged).

`kill -9` skips every one of those steps. The recorded consequences are a
rebuilt block index at minimum, and — historically — a lost active-chunk index
that cost roughly ten hours of blocks.

A **second** SIGINT/SIGTERM during shutdown forces an immediate exit
(`exit 130` / `exit 143`), so do not repeat the signal while waiting.

```bash
systemctl stop dugite-node     # correct
kill <PID>                     # correct
kill -9 <PID>                  # do not do this
```

`<PID>` is that of the one node you mean: `pgrep -fl dugite-node` lists all that run on the
machine. `kill` does not wait, so check that the process has ended before you go on.

## Storage Issues

### Database directory is locked

**Error:**

```
database directory is locked by another dugite process — refusing concurrent open
of /path/to/db/lock: a second writer would corrupt the ImmutableDB. The holder is the
last node started there (pid 12345), or a tool that only reads, such as `dugite-node
db info`. Such a tool does not write its pid there, so the pid may belong to an
unrelated process: look at the process before you stop it
```

Since v2.4.0 `dugite-node run` takes an **exclusive advisory flock** on
`<database-path>/lock` before touching any other file, and holds it for the
process lifetime. Two writers on one directory corrupt the ImmutableDB, so the
second one fails fast and names the PID of the last node that had the lock.

**What to do:**

1. Check whether that PID is still alive and is a dugite-node (`ps -p 12345`): while
   `db info` has the lock, the PID is an old one. If your previous node
   is still shutting down, wait — the lock is released when its file descriptor
   closes.
2. If two nodes are genuinely configured against the same `--database-path`,
   give each its own directory. Ports are not the only thing that must be
   distinct.
3. A crashed process leaves **no** stale lock — the kernel releases the flock on
   process death. The `lock` file itself is never deleted; its presence alone
   means nothing.

Two caveats:

- `dugite-node db info` takes the same lock and will fail against a live node.
  This is by design. Without a `lock` file it takes none and says so. It changes no
  file. What a node would settle in the ImmutableDB at its next start is printed as
  `Found:`. After an unclean stop that is the check of every stored block, which
  `db info` does not make: the tip it prints may change then. A last chunk that is
  damaged and cut may hide further damage in that chunk. Damage below the last chunk
  that the index files show ends the command with an error.
- `mithril-import` takes the lock too, and is refused while a node runs on the
  directory. Stop the node first.

### Unclean shutdown detected

**Log:**

```
ImmutableDB: unclean shutdown detected (no clean marker) — rebuilding mmap block
index from secondary entries
```

The `<db>/immutable/clean` marker is written by the graceful shutdown flush and
removed just before the node first changes the stored blocks. A start that is
stopped or killed before that, during the ledger replay for example, leaves it. Its
absence at startup means that the node had written blocks and the stop was not
graceful (a crash, a kill, a power cut), or that it stopped because of a storage
failure. A full disk or a missing permission does not remove it, unless the last
flush fails as well. `mithril-import` writes the marker once it has verified every file, so not
with `--skip-certificate-verification`, nor if it had to copy the files because the
download directory is on another file system.

The first start after an upgrade from v2.8.0 or older makes the same check once, also
after a graceful stop: those versions could leave blocks out of the stored chain after a
Mithril import, and never looked for that.

The node then does what cardano-node does: it reads and checks **every** stored
block before it starts, and rebuilds the hash index. It logs the progress:

```
ImmutableDB: checking every stored block before the node starts. ... chunks=3941 gib=9.6
ImmutableDB: checking stored blocks blocks=1802113 percent=56 ... remaining_secs=41
ImmutableDB: every stored block is intact blocks=3231412 ...
```

This is recovery working, not a fault. It takes about as long as reading the whole
database from the disk. Measured: 5.4 s for a preprod database of 9.3 GiB on a fast
SSD, part of which may have come from the page cache. Estimated from that for
mainnet, assuming 250 GiB (not measured): 3 to 10 minutes on an SSD, about half an
hour on a hard disk.

The node can be stopped meanwhile: nothing has been changed, and the next start
begins the check again. So a supervisor must not end it for taking long. The metrics
port already answers during the check: `/live` with 200 as long as the check gets on,
`/health`, `/ready` and `/metrics` with 503. The Helm chart's probes need no change.

If you see the check after every restart, your stop procedure is sending SIGKILL
somewhere — check your service manager's `KillSignal` and `TimeoutStopSec`.

### Stored chain damaged

**Log:**

```
ImmutableDB: STORED CHAIN DAMAGED. It is cut before the first damaged block, and
the node fetches the removed blocks from its peers again. ...
  chunk=4231 from_slot=91392011 to_slot=91417034 blocks_removed=1204 bytes_removed=21733120
  chunks_removed=1 reason="..."
```

The check found a block that does not match its checksum, or a gap. That block
and everything after it was removed, as cardano-node does. The node goes on by
itself. Check the disk, unless it was the first start after an upgrade from v2.8.0 or
older: then the gap was most likely left by the old version. `blocks_removed` and
`to_slot` come from the index files; if one is missing, more blocks were removed than it
says. If more than an epoch was removed, the message says so: `dugite-node mithril-import`
into a fresh directory is faster than fetching the blocks from peers.

The ledger starts from a snapshot below the cut. If there is none, it is replayed
from the first stored block.

`writing the index of this chunk again from its blocks` means that only an index
file was damaged; no block is lost.

### Stored blocks cannot be checked — node refuses to start

**Error:**

```
cannot check chunk 04231 of the ImmutableDB: .../04231.chunk: Too many open files
(os error 24). This is no proof of damage, so no stored block was removed. ...
```

A file could not be read. That says nothing about the blocks in it, so the node
changes nothing and stops. Fix the cause and start again: the limit on open files,
the permissions, or the disk. If the disk cannot read the file any more
(`Input/output error`), move the database to another disk or re-import it.

### Database of another network - node refuses to start

**Error:**

```
this database belongs to another network: ./db/protocolMagicId holds network magic 2,
and 1 is expected. Nothing was changed. ...
```

The file `protocolMagicId` in the database directory names the network of the stored
chain, as in cardano-node. It is read before anything else in the directory. Check that
the configuration (or `--network-magic` of `mithril-import`, whose default is mainnet)
and `--database-path` belong to the same network. `dugite-node db info` shows the magic
of a database.

`... which is no network magic` or `cannot be read` means that the file itself is
damaged or not readable. If you are sure which network the database belongs to, write
its magic into the file, for example `echo 2 > ./db/protocolMagicId` for preview.

A database of an older release may have no such file. Its first stored block is then
compared with the configured genesis, and the file is written if they fit.
`there is no network marker ..., and the first stored block follows ...` means that the
chain is another network's.

A chain that starts in Shelley or later, like preview's, names no genesis in its first
block. The node then starts, writes no file, and warns at every start:

```
It is not known which network this database belongs to: there is no network marker
./db/protocolMagicId, and the first stored block does not tell. ...
```

If the database is the right one, write the magic into the file as above, once.

### ImmutableDB cannot be used - node refuses to start

**Error:**

```
the ImmutableDB cannot be used, see chunk 00000: the first stored block, at slot 0,
follows <hash> and not the genesis of the configured network. ...
```

The stored blocks are intact, but they are not this node's chain. Nothing was
changed. Check that the genesis files in the configuration and `--database-path`
belong to the same network. The same error with `slots must increase along a chain`
means that the stored chain is not a valid one. Every start ends there: import the
chain into a new directory, and report it with the files of the chunk it names.

### An era that is not supported - node refuses to start

**Error:**

```
chunk 30500 of the ImmutableDB holds, at slot 131760020, a block of protocol version 12
(era tag 8, Dijkstra), which this version of dugite does not support. ... The block is
intact, this is no damage, and nothing was changed. ...
```

The network has gone on to an era that this version does not know. Preview did on
28 December 2026. The blocks come from a Mithril import by an older version, or from a newer
version of the node. Use a version of dugite that supports the era; the database can stay as
it is. `mithril-import` ends with the same finding and does not replace the database.

If a block before the first one of that era is damaged, the chain is cut there, as
[above](#stored-chain-damaged).

### Chunk reconciliation and quarantine on open

Every open reconciles the on-disk chunks before any index is trusted. The
messages you may see, and what each means:

| Log line | Meaning |
|---|---|
| `truncating torn trailing bytes from tail chunk's secondary index` | Partial index write from a hard stop; trimmed |
| `reconciling tail chunk — truncating to the verified prefix; dropped blocks will be re-fetched from peers` | The tail chunk was CRC-verified block by block and cut back to the last good one. The dropped blocks come back from peers |
| `STORED BLOCKS LOST. The data file of the last chunk is empty, but its index names blocks` | The blocks of that chunk are gone; `blocks_lost` says how many. They come back from peers. Check the disk |
| `quarantining unservable tail chunk — data preserved, blocks will be re-fetched from peers` | The tail chunk could not be verified at all. Renamed to `<NNNNN>.chunk.orphaned`; its `.secondary` and `.primary` are deleted |
| `writing the primary index of these chunks again` | After a stop that was not orderly, `.primary` files of older chunks were missing or out of date. Only cardano-node reads them. No block is affected |
| `tail chunk does not chain onto the previous chunk — quarantining the orphan island above the hole` | The chain has a break at the tail boundary; everything above it is quarantined |

Quarantined data is **preserved**, never deleted. Once the node is healthy you
can remove the `.chunk.orphaned` files.

### Inconsistent chunk — node refuses to start

**Error:**

```
inconsistent chunk 00123 in ImmutableDB: <reason>. Refusing to open with a hole
below the tip — restore the damaged chunk (e.g.
`dugite-node mithril-import`) or remove the damaged chunk files manually
```

Damage in a chunk is cut out at startup (see "Stored chain damaged"), so this is
left for the cases that a cut cannot settle: the first chunk file is missing, or a
block belongs in a chunk before the last one. Check that the database directory is complete and is the one for
this network. Nothing was changed.

**Recovery, in order of preference:**

```bash
# 1. Re-import from Mithril into a fresh directory (fastest)
dugite-node mithril-import --network-magic <magic> --database-path ./db-new

# 2. Full resync from genesis (slowest, always works)
rm -rf ./db-path
dugite-node run ...
```

### Stored blocks cannot be read

**Log:**

```
STORAGE HALT: cannot read chunk 04231 of the ImmutableDB (slot 91392011 to 91392011):
CRC32 mismatch at offset 1048576: expected 305419896, got 2596069104. Shutting down. ...
```

The node read a block it has stored, for a peer, a client or itself, and could
not: a file-system error, a missing file, a damaged index, or a block that does
not match its checksum. The replay of the ledger at startup reads every block it
applies the same way. The node shuts down, as cardano-node does. Going on would mean
serving a chain with a hole in it. Asking for a block the node does not have
never causes this.

If the cause is `Too many open files`, the block is probably fine. Raise the limit
on open files (`ulimit -n` in the shell that starts the node, `LimitNOFILE=` in a
systemd unit; the units in `deploy/` set 65536) and restart. Otherwise, just
restart the node. A passing error does not come back. The start checks every
stored block and cuts the chain before the first damaged one (see "Stored chain
damaged"). Check the disk.

`its blocks are not in slot order` means that the database was written by a very
old dugite version. Re-create it.

### A block cannot be stored

**Log:**

```
STORAGE HALT: the VolatileDB log db-path/volatile/volatile-wal.bin cannot be appended to:
No space left on device (os error 28). Shutting down. The disk that holds the database is
full: free some space and restart the node. ...
```

A write of the VolatileDB or the ImmutableDB failed. The node writes nothing more to
either and shuts down, as cardano-node does. The block is not treated as invalid.
Remove the cause the message names (disk space, permissions, the limit on open files)
and restart: the node goes on from the blocks that are stored and fetches the others
again. If the message names neither, check the disk.

`the next block, for chunk ..., has no place in the ImmutableDB` and `is not newer than
the ImmutableDB tip` do not come from the disk, and every start ends there again.
Re-create the database with `dugite-node mithril-import`, or sync into a new directory,
and report the message.

`this database was begun by dugite v2.7.1 or older` is a warning at every start. The node
works with such a database, but cardano-node cannot read it: the chunk files are not
numbered by slot. Re-create it the same way when it suits you. v2.8.0 could stop copying
blocks to the ImmutableDB in such a database without an error that ends the node; the
copy goes on after the upgrade.

The start itself fails with `cannot open the VolatileDB in ...` if the log cannot be
opened. Older versions went on without a log then, and lost the newest blocks at the
next restart.

### The UTxO store cannot be read or written

**Log:**

```
UTXO STORE HALT: UTxO store snapshot failed: I/O error: No space left on device
(os error 28). The disk that holds the database is full: free some space and
restart the node. ... Shutting down.
```

The on-disk UTxO set could not be read, written or saved. The node shuts down, as
cardano-node does on a file-system error, and saves nothing more. Remove the cause
the message names (disk space, or the limit on open files) and restart: the start
uses the last snapshot pair and applies the blocks after it again.

**Databases of older versions.** Before this check existed, a node went on after a
failed flush with a UTxO set that lacked the latest changes, and saved it with its
next snapshot. Such a database starts normally and later refuses valid blocks or
accepts spent outputs. If an older version logged one of these lines and kept
running, re-import with `dugite-node mithril-import` or replay from genesis:

- `Failed to save UTxO store snapshot`, `Failed to save the UTxO store snapshot` or
  `LSM flush failed during snapshot` (`dugite_utxo_flush_failed_total` above 0)
- `Chunk-file replay task panicked`

### A task of the node panicked or ended

**Log:**

```
TASK HALT: the task 'block runner' panicked: ... The node cannot run without it. Shutting down.
```

One of the node's long-running tasks died. The node shuts down with exit code 1,
which is also what cardano-node ends with on every such failure, so that systemd (`Restart=on-failure` in the
units in `deploy/`) starts it again. Going on would mean, for this task, that it
never follows the chain again.

The node writes no ledger snapshot after this, and it does not flush a ChainDB that
the task was changing when it panicked (`a change to the ChainDB was cut off by a
panic`). The next start applies the blocks since the last periodic snapshot again.

This is a defect in dugite. Please report it with the `PANIC` line and the log
before it. If the node stops the same way after every start, re-create the
database as for an inconsistent chunk, above.

A panic in the task of one connection closes that connection only. If the
[UTxO RPC server](../running/utxo-rpc.md) fails, the node goes on without it, logs
an error and counts it in `dugite_rpc_server_failed_total`.

### Ledger tip is below the ImmutableDB tip

**Log (WARN, at startup after replay):**

```
Ledger tip is BELOW the ImmutableDB tip after replay — catching the ledger up
over the final blocks
```

The immutable chain holds blocks the ledger has not applied — typically after
crash damage or a replay apply failure. Before it connects to any peer, the node
applies them from its own ImmutableDB. If the ledger still does not reach the
immutable tip, the node stops with an error.

**What to do:** nothing if the node goes on. If it stops, re-import via
`dugite-node mithril-import`.

### Ledger snapshot rejected on startup

**Log:**

```
Quarantined unreadable ledger snapshot — chain will be replayed from ImmutableDB
on next start. Inspect or delete the .v{NN}-unreadable file once recovery
completes.
```

The snapshot's `SNAPSHOT_VERSION` does not match this build's. Expected after an
upgrade that bumps it — see [Upgrading](./upgrading.md). The file is renamed to
`<name>.bin.v<NN>-unreadable`, never deleted, and the ledger is rebuilt by
replaying ImmutableDB chunks. Blocks are not lost.

### A damaged ledger snapshot is deleted on startup

**Log:**

```
This ledger snapshot is damaged, and is deleted: checksum mismatch: expected …, found …
THE WHOLE CHAIN IS NOW REPLAYED FROM GENESIS: the damaged ledger snapshot named above was deleted, …
```

The newest ledger snapshot, or its `.meta.json` file, is not what the node wrote: cut
short by a power cut, for example. The node deletes it, with the UTxO store snapshot saved
with it, and starts from the next older one, or replays from genesis if there is none.
cardano-node does the same. A file that cannot be read is never deleted for it: the start
stops then. A ledger snapshot without its `.meta.json` is passed over and kept, and so is
one in the format of another version.

**What to do:** nothing, if an older snapshot is used. The second line appears when there
is none: the replay can take very long on mainnet, and a
[Mithril import](../running/mithril.md) avoids it. If the damage came without a power cut,
check the disk and the memory.

### The start stops: a UTxO store snapshot is damaged

**Log:**

```
The start stops: the UTxO store snapshot of a ledger snapshot is damaged: …
UTxO store restore failed: … is damaged: checksum mismatch: …
```

A file in `utxo-store/` is not what the node wrote. Every start checks all of them, and a
restart does not change the result. The node does not go on by itself (nor does
cardano-node), and deletes nothing.

**What to do:** stop the node. Move the ledger snapshot of the slot in the message,
`ledger-snapshot-epoch<epoch>-slot<slot>.bin`, and `ledger-snapshot.bin` out of the
database folder, each with its `.meta.json` file, and restart. The node starts from the
next older snapshot. With none it replays from genesis, which can take very long on
mainnet; a new [Mithril import](../running/mithril.md) is the other way.

### The start stops: the stake is not that of the UTxO set

**Log:**

```
The start stops: the stake in the ledger snapshot at … is not that of its UTxO set: …
```

The node keeps the stake block by block. A start from a ledger snapshot whose outputs are
in the UTxO store compares the two. A difference is a fault of the node, not of the disk.
With the wrong stake the node could refuse valid blocks or forge invalid ones, so it does
not run. Nothing is deleted, and every restart from this snapshot ends in the same way.

These starts compare nothing:

- a start from genesis, or with an empty UTxO store
- a start from a ledger snapshot that holds the outputs itself, as one written with
  `--utxo-backend in-memory` does: the node adds up the stake from them

**What to do:** keep the message and please report it. Then do one of these:

- Import the ledger state again with [`dugite-node mithril-import`](../running/mithril.md),
  with the ancillary archive. It replaces all of the state.
- Move `utxo-store/` and every `ledger-snapshot*` file out of the database folder, and
  restart. The node makes the state again from the stored blocks. That can take very long
  on mainnet, and can repeat the fault if this version causes it.

An older ledger snapshot is not a safe way out: the fault can be older than it.

If the message is about `the ledger state of the Mithril import`, see
[If the first start stops](../running/mithril.md#if-the-first-start-stops).

### Ledger replayed from genesis on startup

**Log:**

```
The ledger is replayed from genesis over the stored blocks: … Not used: <file> (<reason>); …
```

No ledger snapshot on disk can be used. The line names each one with its reason,
most often `it has no UTxO store snapshot saved at its tip`: what the UTxO store
holds cannot be placed on the chain then, so the store is wiped and computed again.
Those ledger snapshots are renamed to `<name>.bin.v<NN>-unreadable`, not deleted.
Blocks are not lost, and nothing is downloaded again.

**What to do:** nothing, but it can take very long. If you stop the replay with SIGTERM,
it saves a ledger snapshot and the next start goes on from there. If it is killed, the
next start goes on from the last snapshot; the replay saves one every 30 minutes. See
[Stopping the Node](#stopping-the-node) for both. `dugite-node mithril-import` avoids the
replay.

**Removing the store by hand:** in this version it is safe to remove the whole
`utxo-store/` alone. A ledger snapshot that needs it is set aside; one that
carries its own UTxOs is used, and the store is rebuilt from it. In **v2.8.0** it is not
safe: that release can use an old ledger snapshot over an empty or half-filled store
and end with a wrong UTxO set. There, always move `utxo-store/` and every
`ledger-snapshot*` file away together. That is right in every version; it costs
a replay from genesis.

### The start stops: a file or folder of the database cannot be read

**Log:**

```
The start stops: cannot read <file>: … The UTxO store was not wiped, and no ledger snapshot was set aside.
```

The path is the database folder, a ledger snapshot, its `.meta.json`, or the file
that says at which block a snapshot of the UTxO store was saved. If it cannot be
read, the node does not know which ledger snapshot to start from. It does not guess, because the way on would be to
wipe the store.

**What to do:** check the disk and the permissions of that path, or raise the limit
on open files (`ulimit -n`) if the message says so, and restart. Do not delete the
store. If the disk is failing and the file stays unreadable, import the database
again on another disk (see [Mithril snapshot import](../running/mithril.md)).

### Database corruption (last resort)

If none of the targeted recoveries above apply, delete the database and resync:

```bash
rm -rf ./db-path
dugite-node run ...
```

For faster recovery, use [Mithril snapshot import](../running/mithril.md):

```bash
rm -rf ./db-path
dugite-node mithril-import --network-magic 2 --database-path ./db-path
dugite-node run ...
```

### Too many open files

**Log at startup:**

```
The limit on open files is lower than what the configured connection limits can need (...)
limit=1024 hard_limit=1024 needed=2626 accept_limit=111 accept_limit_configured=512 ...
```

Every connection takes file descriptors, and the node needs some to read its own
files. At startup it raises the soft limit to the hard limit if the configuration
can need more than the soft limit. The warning means that the hard limit is too low
as well.

The node then lowers the number of inbound connections it accepts, from
`accept_limit_configured` to `accept_limit`, and the soft limit in proportion, so
that its own files, the outbound peers, local clients and metrics keep their share.
It does not go below 16, or below a lower configured value. With a hard limit of
less than about 640, enough connections could still use up the descriptors.
cardano-node does not lower its limit.

Raise the hard limit to at least `needed`: `LimitNOFILE=` in a systemd unit (the
units in `deploy/` set 65536), `--ulimit nofile=65536` for `docker run`, or
`ulimit -Hn` as root in the shell that starts the node. What is needed for the
default limits:

| For | Connections | Descriptors each | Total |
|-----|-------------|------------------|-------|
| Inbound peers (`AcceptedConnectionsLimit.hardLimit`) | 512 | 4 | 2048 |
| Outbound peers (targets for established peers) | 70 | 3 | 210 |
| Local clients (`MaxN2cConnections`) | 16 | 2 | 32 |
| Metrics | 16 | 1 | 16 |
| gRPC (`Rpc.MaxConnections`), if the server is on | 64 | 2 | 128 |
| UTxO store (an estimate) | | | 128 |
| Everything else (an estimate) | | | 192 |

An inbound peer counts 4 because the limit holds for the established connections
and again for those still in their handshake.

`needed` is 2626 with these limits, and 2754 with the gRPC server.

If the node still runs out of descriptors, it logs `Cannot accept connections,
trying again every second`, at most once a minute for each of `server=N2N`, `N2C`,
`metrics` and `gRPC`. Connections it has keep running, and new ones are accepted once a
descriptor is free. cardano-node ends when it cannot accept a connection.

### Disk space

Cardano databases grow continuously. Approximate sizes:

| Network | Database Size |
|---------|--------------|
| Mainnet | 240+ GB |
| Preview | 8-15+ GB |
| Preprod | 20-35+ GB |

Monitor disk usage and ensure adequate free space.

## Sync Issues

### Sync is slow

**Possible causes:**

1. **Single peer.** Dugite benefits from multiple peers for block fetching. Ensure your topology includes multiple bootstrap peers or enable ledger-based peer discovery.

2. **Network latency.** The ChainSync protocol has an inherent per-header RTT (~300ms). High-latency connections will reduce throughput.

3. **Slow disk.** Storage performance depends on disk I/O speed. SSDs are strongly recommended. On Linux, enable `io_uring` for improved UTxO storage performance: `cargo build --release --features io-uring`.

4. **CPU-bound during ledger validation.** Block processing includes UTxO validation and Plutus script execution. This is CPU-intensive during sync.

**Recommendation:** Use [Mithril snapshot import](../running/mithril.md) to bypass the initial sync bottleneck entirely.

### Sync stalls

**Symptoms:** Progress percentage stops increasing, no new blocks logged.

**Possible causes:**

1. **Peer disconnected.** The node will reconnect automatically with exponential backoff. Wait a few minutes.

2. **All peers at same height.** If all configured peers are also syncing, they may not have new blocks to serve. Add more peers to the topology.

3. **Resource exhaustion.** Check for out-of-memory or file descriptor limits.

## Memory Issues

### Out of memory

Dugite's memory usage depends on:
- UTxO store: its memtable and block cache, set by the [storage profile](../architecture/storage.md#storage-profiles). With `--utxo-backend in-memory` it is the whole UTxO set
- Ledger state (accounts, pools, DReps and the stake snapshots), which grows with the network
- Number of connected peers
- VolatileDB (the newest k blocks in memory, 2,160 on mainnet, or more with `DUGITE_VOLATILE_RETAIN`, and the blocks of forks from the same slots)

The memory of a full node on mainnet has not been measured with this release. The first start after
a Mithril import has, without the chain's blocks and the network: 10.24 GiB at its highest. See
[Memory](../running/mithril.md#memory) for the conditions.

If running on a memory-constrained system, ensure adequate swap space is configured.

## Logging

### Increase log verbosity

Use the `RUST_LOG` environment variable:

```bash
# Debug all crates
RUST_LOG=debug dugite-node run ...

# Debug specific crate
RUST_LOG=dugite_network=debug dugite-node run ...

# Trace level (very verbose)
RUST_LOG=trace dugite-node run ...
```

### Log to file

Use the built-in file logging:

```bash
dugite-node run --log-output file --log-dir /var/log/dugite ...
```

Log files are rotated daily by default. See [Logging](../running/logging.md) for rotation options and multi-target output.

### Keep blocks that the node refuses

To report a block that dugite refuses and other nodes accept, set
`DUGITE_DECODE_FAIL_DUMP` to a folder and restart the node. It writes there

- `decode_fail_<hash of the bytes>.cbor`: a block from a peer that cannot be decoded
- `body_mismatch_<block hash>.cbor`: a block whose body is not the one its header names.
  A Byron block that fails this check is not kept

The bytes come from peers, so the folder takes at most 16 files of each kind, also over
several runs, and none is larger than 2.5 MB: 82.5 MB in all, with the one file being
written. When there are 16, no further block of that kind is kept until you remove files;
the log says so once per run. If the folder has more files from an older version, they
stay, and nothing is added. Give each node a folder of its own.

A dump that fails does not affect the node, nor does a disk that hangs. One dump is
written at a time, and a block that is refused meanwhile is not kept. The log says each of
these once per run, also when it happens again.

## SIGHUP: Topology Reload and Log Verbosity

Sending `SIGHUP` to the node reloads the topology file and the hot-reloadable
parts of the node config, without a restart. Fields that require a restart are
named in the log and ignored (`config_reload: restart-required fields changed —
ignored`), so a SIGHUP never half-applies a change.

On a node started with block-producer credentials, `SIGHUP` also re-reads those
files and starts or stops forging accordingly: see
[Standby Producers](../running/block-producer.md#standby-producers-switching-forging-with-sighup).

1. **Topology reload** — The node re-reads the topology file and updates the peer manager:

   ```bash
   # Edit topology.json, then:
   kill -HUP <PID>     # of this node: pgrep -fl dugite-node
   ```

2. **Log verbosity reload** — If `LogDirective` is set in the config file, the per-subsystem log filter is reloaded:

   ```bash
   # Add/update in your config JSON:
   # "LogDirective": "info,dugite_network=trace"
   #
   # Then send SIGHUP:
   kill -HUP <PID>     # of this node: pgrep -fl dugite-node
   ```

   This is useful for enabling trace logging for a specific subsystem while the node is running, without disrupting sync or block production.

See [Logging](../running/logging.md#runtime-log-verbosity-reload-sighup) for full details.

## Block Producer Issues

### Block producer shows ZERO stake

**Cause:** Snapshot loaded before UTxO store was attached, corrupting `pool_stake` values.

**Fix:** Automatic on restart — `rebuild_stake_distribution` runs after UTxO store attachment.

**Verify:** Check the log for `"Block producer: pool stake in 'set' snapshot"` with a non-zero `pool_stake_lovelace` value.

### Node enters reconnection loop after forging

**Cause:** Forged block lost a slot battle and was persisted to ImmutableDB.

**Symptoms:** Log shows `"intersection fell to Origin"` or the node repeatedly reconnects to upstream peers.

**Fix:** The fork recovery mechanism now handles this automatically. If the issue persists, re-import from Mithril:

```bash
dugite-node mithril-import --network-magic <magic> --database-path <path>
```

See [Fork Recovery & ImmutableDB Contamination](../architecture/storage.md#fork-recovery--immutabledb-contamination) for details on how the recovery mechanism works.

## Epoch & State Issues

### Epoch number appears wrong (e.g., epoch 445 instead of 1239)

**Cause:** Snapshot saved with incorrect `epoch_length` defaults (mainnet 432000 instead of preview 86400).

**Fix:** Automatic correction on load — the epoch is recalculated from the tip slot using genesis parameters.

**Log message:** `"Snapshot epoch differs from computed epoch — correcting"`

### VRF verification failures after restart

**Cause:** Epoch nonce in snapshot may be stale if saved with wrong epoch boundaries, or the node is replaying blocks in non-strict mode.

**Fix:** VRF verification is non-fatal during non-strict (initial sync / replay) mode. Once the node reaches the chain tip it enables strict verification and the serialized `epoch_nonce` from the snapshot is used directly — matching Haskell's behavior.

## Getting Help

If you encounter an issue not covered here:

1. Check the [GitHub issues](https://github.com/michaeljfazio/dugite/issues)
2. Open a new issue with:
   - Dugite version (`dugite-node --version`)
   - Operating system
   - Configuration files (redact any sensitive info)
   - Relevant log output
   - Steps to reproduce
