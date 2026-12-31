# Upgrading Dugite

This page is the operator's upgrade path: what changes between releases, what
each release requires of your database, and the exact procedure to follow.

For what changed *functionally* in a release, read the
[GitHub Releases page](https://github.com/michaeljfazio/dugite/releases). This
page only covers what you have to **do**.

## The one thing that matters: `SNAPSHOT_VERSION`

Dugite's ledger state is persisted as a snapshot, `<database-path>/ledger-snapshot.bin`,
stamped with a `SNAPSHOT_VERSION` byte. That number decides how much work an
upgrade costs you:

| Situation | Cost |
|---|---|
| `SNAPSHOT_VERSION` unchanged | **Drop-in.** Swap the binary and restart. |
| `SNAPSHOT_VERSION` bumped | Snapshot rejected on load, ledger rebuilt by **replaying ImmutableDB chunks**. Blocks are kept; expect minutes-to-hours depending on database size. |
| UTxO store schema bumped | Same as a `SNAPSHOT_VERSION` bump, and the LSM UTxO store is **wiped and rebuilt** by the replay. |
| Import format changed | **Full `mithril-import` required.** Replay cannot repair it. |

The current value is **57**, defined at
`crates/dugite-ledger/src/state/snapshot.rs`.

The LSM UTxO store, `<database-path>/utxo-store/`, has its own value layout,
recorded in a `UTXO_SCHEMA_VERSION` file in that directory. The current schema
is **4** (`UTXO_STORE_SCHEMA_VERSION` in `crates/dugite-ledger/src/utxo_store.rs`).
A store with no marker, which is every store written before the marker existed,
or with a different schema is never read. The node logs
`UTxO store cannot be used with this node`, quarantines the ledger snapshot
beside it, wipes `utxo-store/` and replays from genesis. The snapshot is
quarantined even if its own version is current, because it describes the store
being wiped. The exception is an in-memory snapshot, which a node with
`--utxo-backend in-memory` writes (also at the first start after a
`mithril-import`; with the default store that start puts the UTxOs into the
store): it carries its UTxOs inline and never reads the store, so it is kept,
the stale store is wiped, and the new store is filled from the snapshot without
a replay. A directory left holding only `UTXO_SCHEMA_VERSION.tmp` (a crash
while the marker was being written, before anything else) opens as a new store.

The replay can take very long on mainnet (not measured). It saves a ledger
snapshot every 30 minutes, and an interrupted replay goes on from the last one. Do
not let a supervisor end it over and over. `/live` stays 200 while the
replay applies blocks. In versions up to v2.8.0 it turns 503 after
`--liveness-threshold-secs` (600), so set the Helm value `livenessThresholdSecs: 0`
if you start a replay with one of those.

A ledger snapshot that keeps its UTxOs in the store is used only with the
store snapshot saved at the same block. If no ledger snapshot can be used, the
node logs `The ledger is replayed from genesis over the stored blocks` with the
reason for each one, wipes `utxo-store/` and replays from genesis. The stored
blocks are kept. Snapshots that lost their store snapshot are set aside like an
unreadable one, by renaming them to `<name>.bin.v<NN>-unreadable`. If the store is
wiped because the node starts from a snapshot that carries its own UTxOs, the
ones that had a store snapshot keep their names, but no start uses them: their
store snapshot is gone. Releases up to
v2.8.0 used them with whatever the store held.

If a store snapshot's metadata cannot be *read* (permissions, disk, open file
limit), the node refuses to start, names the file, and neither wipes the store nor sets a snapshot
aside.

A version mismatch is never destructive. The unreadable snapshot is *renamed*,
not deleted — to `<name>.bin.v<NN>-unreadable` — and the node logs:

```
Quarantined unreadable ledger snapshot — chain will be replayed from ImmutableDB
on next start. Inspect or delete the .v{NN}-unreadable file once recovery completes.
```

Delete the `.v*-unreadable` files once the node is healthy again.

## Upgrade matrix

**To the first release after v2.8.0**, only two rows count, whatever older version you
have: the last one, and before it the first one if your database is from before v2.1.0.
"Drop-in" below never means this release. The other rows are for upgrades between older
releases.

| Upgrading from | What happens | Action needed |
|---|---|---|
| **Before v2.1.0** | Pre-v2.1.0 Mithril imports discarded governance roots (`Proposals.pRoots`), which silently corrupts reward calculation (issue #898). A chunk replay will not repair it. | **Full `mithril-import` required** — see below |
| **v2.1.0 – v2.2.x, to v2.3.0 – v2.4.5** | `SNAPSHOT_VERSION` reached 31 in v2.3.0 (from 29 in v2.1.0, 30 in v2.2.x). Snapshot is quarantined and the ledger replays from chunks. | Stop, upgrade, restart. Allow extra time on first start |
| **v2.3.0 – v2.4.4, to v2.4.5 or older** | `SNAPSHOT_VERSION` unchanged at 31. | **Drop-in.** Stop, upgrade, restart |
| **v2.1.0 or later, to v2.5.0 – v2.8.0** | `SNAPSHOT_VERSION` is 32 in v2.5.x, 37 in v2.6.0 to v2.7.1 and 38 in v2.8.0. If the number changes, the snapshot is quarantined and the ledger replays from chunks. | Stop, upgrade, restart. Allow extra time on first start |
| **v2.8.0 or earlier, to the first release after v2.8.0** | `SNAPSHOT_VERSION` 57 (v2.8.0 has 38; every version from 41 to 57 changes the snapshot layout or the meaning of a stored field; 48 stores the active slot coefficient as the exact genesis ratio, issue #1659, 49 stores the SPO voting stake with proposal deposits, issue #1762, 50 stores the DRep registrations frozen at the epoch boundary, issue #1761, 51 stores a pool metadata hash as registered, issue #1168, 52 stores how many blocks came after the voting deadline of the epoch, issue #2119, 53 stores the hard forks before a `mithril-import` as well, issue #2142, 54 stores the pool owners that the stake snapshots of a `mithril-import` hold, issue #2221, 55 restores the pools' VRF keys in use after a rollback, issue #2270, 56 stores the protocol parameters of the Dijkstra era, and 57 stores the BLS keys of pools and the terms of the Leios committee), the mark/set/go snapshots keep the per-pool delegator count and self-delegated owners (issue #1197), the dormant-epoch counter is counted as the reference does (issue #1198), and UTxO store schema 4 (issue #1275: a native reference script keeps its original bytes; issue #1163: the threshold of a native `n of k` script is a signed 64-bit integer, as in the reference; and every file of the store has a checksum that is compared at each start). The snapshot is quarantined, `utxo-store/` is wiped, and the ledger replays every chunk from genesis. | Stop, upgrade, restart. Allow time for a **full replay** on first start; blocks are not discarded, no re-import is needed |

### Release after v2.8.0

**Full replay; a re-import is not needed, but on mainnet it should be the faster way.** Native reference scripts now keep their original
bytes in the UTxO store and the ledger snapshot (issue #1275), and the threshold
of a native `n of k` script is stored as a signed 64-bit integer (issue #1163,
`SNAPSHOT_VERSION` 45, UTxO store schema 3; the release's snapshot is version 57, and a snapshot of any older version is quarantined and replayed). Older stores lack the bytes and
cannot be repaired in place, so on first start the node quarantines
`ledger-snapshot.bin`, wipes `utxo-store/`, and rebuilds both by replaying the
ImmutableDB from genesis. A node restored with `mithril-import` instead gets the
bytes from the Haskell snapshot.

**On mainnet, plan for the replay before you restart.** It covers the whole chain,
more than 14 million blocks in December 2026, and can take very long. How long is not
measured. The only figure we have is a note from June 2026, for a build from the work on
v2.0.2: about 35 minutes for the first 7.3 million blocks. No log of that run was kept.
The blocks after that are much larger, so do not double the figure.

Until the replay is done the node is not at the tip: it makes no blocks and does not pass
on new ones. **A block producer must not depend on it.** Upgrade one node at a time, and
keep the producer connected to a relay that is at the tip. Do not start the replay on
the only producer or on its only relay.

The way that should be faster is a new import into an empty directory, while the old node
still runs. It downloads the chain again and replays only the blocks after the snapshot.
Its duration on mainnet is not measured either.

```bash
# --temp-dir on the disk of the database: the files are then moved, not copied.
dugite-node mithril-import --network-magic 764824073 \
  --database-path ./db-mainnet-new --temp-dir ./mithril-tmp
```

Then stop the old node: through its service, or with `kill <PID>` of that one process. `kill`
does not wait, so check that the process has ended. Then start the new version with
`--database-path ./db-mainnet-new`.

For a block producer, let the new node reach the tip first, without its forging keys and
on another port. Then stop both and start the new one with the keys. Never let two nodes
forge with the same keys.

Disk space, for mainnet in December 2026 (it grows):

- *Both databases:* about 239 GB free (223 GiB; the size of the unpacked snapshot by
  the Mithril aggregator), beside the old database. The first start adds the UTxO store and
  the ledger snapshot to that. Their size on mainnet is not measured, so leave room.
- *Not enough for both:* stop the node and remove the old database first. The same 239 GB
  and the room for the store have to be free then, and the node is away until the import is
  done and it has caught up. There is no way back to the old version without another import.
  An import into the old directory does not save space: it removes the old blocks only
  after the download.

See [Re-import](#re-import-only-when-the-matrix-says-so) for what has been tested of the
import, and [Mithril Snapshot Import](../running/mithril.md).

**Work through these steps in this order.** Steps 2 to 8 are explained below, under words
like those here.

1. *Keep a way back:* stop the node and copy the database, or import into a new directory.
   Do not expect the older version to open the database afterwards.
2. *Block producer:* make the VRF key file private, and check the counter of the
   operational certificate.
3. *Block producer and its relays:* no `InitiatorOnly` on the producer; behind NAT, check
   the address and port that the relay lists. **Do this before you upgrade the relays.**
4. *Relay behind NAT, a proxy or a load balancer:* set the two limits per address to `0`.
5. *Node configuration:* the Dijkstra genesis (every network), the hard fork lines (preview
   and networks of your own), then
   `dugite-config validate`.
6. *Topology file:* the check with `jq`, and `trustable` in Praos mode.
7. *Service file:* take out the options that are refused, and give the node 300 seconds to
   stop.
8. *Metrics, dashboards, scripts:* the metrics address, the renamed metric, and every
   script that calls `dugite-cli`.
9. Upgrade one node at a time, with the [procedure](#upgrade-procedure) below.

What this release cannot do yet is under [Known limits](#known-limits-of-this-release).

**Every network: the node configuration must name a Dijkstra genesis.** cardano-node asks for
it since 12.0, and a configuration written for an older version has none. The node does not
start without it: `the configuration does not give DijkstraGenesisFile`. Take the
configuration of this release for your network, or copy `dijkstra-genesis.json` from
`config/<network>/` next to yours and add

```json
"DijkstraGenesisFile": "dijkstra-genesis.json",
"DijkstraGenesisHash": "f1d98b8cc0e1f7bbd628c5cb5f7accf8f3c6496027d4d71e5d85374cbdd15ee3"
```

at the top level, or under `Configuration.Protocol` in the enveloped form. The file is the
same for mainnet, preprod and preview. It is read whatever `ExperimentalHardForksEnabled`
says; that setting decides nothing any more. The Helm chart of this release has the file.

**Preview, sanchonet and networks of your own: check the node configuration before you
upgrade.** The chain now starts in the era that the configuration gives, as with
cardano-node. Up to v2.8.0 dugite took the era of the first block, and **its preview
configuration does not have the lines for it**: neither `config/preview/config.json` of
v2.8.0 and earlier, nor what `dugite-config init` wrote. If you run a copy of one, add
these lines, or take the file of this release. The Helm chart of this release has them.

```json
"TestShelleyHardForkAtEpoch": 0,
"TestAllegraHardForkAtEpoch": 0,
"TestMaryHardForkAtEpoch": 0,
"TestAlonzoHardForkAtEpoch": 0
```

at the top level, or under `Configuration.Testing` in the enveloped form. Mainnet and
preprod need none. See [Hard forks at a given
epoch](../running/configuration.md#hard-forks-at-a-given-epoch) for other networks.
Without them the node does not start. It logs one error,

```
The configuration does not fit the stored chain: its first block is of the Alonzo era, and
the node configuration starts the chain in Shelley. The database was not changed, and
nothing has to be deleted. Correct the node configuration and start again. Add these lines
to it: ...
```

and exits before it opens the database, so no snapshot is set aside and no store is
wiped, however often a supervisor starts it. Add the lines and start again. With an empty
database, a node of mainnet, preprod or preview is refused in the same way (`does not fit
preview's chain`). A network of your own needs
`TestShelleyHardForkAtEpoch` in any case, `0` or the epoch in which it left Byron: without
it the node stops with `The epoch in which the Shelley era starts is not known`. Beyond
that there is nothing to compare on such a network: the node starts and
refuses the first block of every peer, with `the chain starts in the era that the Test<Era>HardForkAtEpoch settings
of the node configuration give, and its first block is of another`.
If the node stops with `the ledger snapshot ... was made with the Shelley era starting at
epoch ...`, that setting is not the one the snapshot was made with. The message says what to
do for each of the two values.

**Check the rest of the node configuration too.** The node also does not start with these
files, which v2.8.0 took:

- **`AcceptedConnectionsLimit` with a member left out**, in the flat form of the file, where
  the keys stand at the top level. The error is `AcceptedConnectionsLimit does not give ...`. Give
  all three, or remove the key to get these defaults:

  ```json
  "AcceptedConnectionsLimit": { "hardLimit": 512, "softLimit": 384, "delay": 5 }
  ```

  In the enveloped form (with a `Configuration` section) members may be left out, but
  `SoftLimit` must not be above `HardLimit`. The defaults count: `HardLimit` alone must be
  at least 384.
- **A genesis file that is not named.** `ByronGenesisFile`, `ShelleyGenesisFile`,
  `AlonzoGenesisFile`, `ConwayGenesisFile` and `DijkstraGenesisFile` must all be there. The error is `the
  configuration does not give ...`. Take the lines from the file of this release for your
  network.
- **Only one or two of `MempoolTimeoutSoft`, `MempoolTimeoutHard` and
  `MempoolTimeoutCapacity`.** Give all three or none.

`dugite-config validate config.json` of this release finds these three before you restart
the node. It does not find missing `Test...HardForkAtEpoch` lines: only the node compares
them with the chain.

**Before you upgrade a relay behind NAT, a proxy or a load balancer: set `MaxInboundPerIp`
and `PerIpRateLimitN2n` to `0`.** One address may now hold no more than 32 inbound
connections, beside the older limit of 5 new ones in a minute. If your peers do not come
with their own addresses, all of them share that. The
Helm chart sets both to `0` for a `LoadBalancer` or `NodePort` Service, unless
`service.externalTrafficPolicy` is `Local`. The node logs the two limits when it starts.

**Before you upgrade a relay whose block producer is behind NAT: check the producer's address
and port in the relay's topology.** A producer that arrives from another address or port was
used at once; now the relay takes its blocks after 15 minutes at the earliest, or never if
peer sharing is off, as in cardano-node. See
[Producers behind NAT](../running/topology.md#producers-behind-nat).

**Before you upgrade a node with several network interfaces: check `--host-addr`.** With a
specific IP address there, the node no longer reaches peers that are routed only through another
interface. Until now it dialled them a second time from any port. Listen on `0.0.0.0` instead.
cardano-node has the same rule. A local root that cannot be reached is logged at Info: `could not
connect to a local root: ... (dialled from <address>)`.

**Check now that no block producer uses `InitiatorOnly`, before you upgrade its relays.** Our
guides recommended it for producers by mistake. A cardano-node relay gets none of the blocks
of such a producer. A dugite relay got some of them until now, late and by chance: with a version
shortly before this release, none in the first 15 minutes, and 378 of 461 after 40 minutes, with
long gaps. **From this release on a dugite relay gets none either:** like cardano-node, it no
longer fetches blocks over a connection that was opened in this mode.

*How to recognise it.* The producer goes on forging, and v2.8.0 shows this too:

- The log has the warning `Forged block announced but NO peers are subscribed` for most or all
  of the blocks it makes, and `dugite_forge_announce_no_subscribers_total` grows with each
  warning. While an older dugite relay fetches its blocks, the warning is not there.
- `dugite_blocks_announced_total` and `dugite_peers_hot` look healthy all the same.
- This release also logs a warning at the start of a node with forging keys whose
  configuration has `DiffusionMode` `InitiatorOnly`.

*Look for the setting in two places*, whether you see these signs or not:

- The producer's configuration has `"DiffusionMode": "InitiatorOnly"`, or your Helm values set
  `network.diffusionMode` to it.
- The producer's topology has `"diffusionMode": "InitiatorOnly"` in the group of its relays.
  That does harm if the relays cannot dial the producer, for example because it is behind NAT.

*Change it in this order:*

1. **Firewall:** let only your relays connect to the producer's N2N port, with a firewall or
   the chart's NetworkPolicy. With `DiffusionMode` `InitiatorOnly` the port was closed; the
   next step opens it.
2. **Producer:** set `InitiatorAndResponder`, the default, in both places, and restart it.
3. **Relays:** list the producer in the `localRoots` of each relay, and only then upgrade them.
   If the producer is behind NAT, see
   [Producers behind NAT](../running/topology.md#producers-behind-nat).

**Before you upgrade a node in Praos mode: check `trustable` in its topology.** A node
with `bootstrapPeers` now follows cardano-node's rule: while its chain is too old it
connects only to the bootstrap peers and to local roots with `trustable: true`. That is
so at the first start of this release, and whenever the node falls behind. **A block
producer whose relays are not `trustable` loses them then, and if it reaches no bootstrap
peer either it is alone and does not catch up.** A relay whose block producer is not
`trustable` stops connecting to it for that time too.

- *Who is affected:* nodes in Praos mode with a `bootstrapPeers` list and a local root
  group without `"trustable": true`. In Genesis mode `bootstrapPeers` is not used, and
  with `"bootstrapPeers": null` nothing changes. This prints `true` for a topology that
  has to be changed:

  ```bash
  jq '.bootstrapPeers != null and any(.localRoots[]?; .trustable != true and .accessPoints != [])' topology.json
  ```

- *How to see it:* a block producer logs a WARN at the start and at each SIGHUP, `This
  block producer will not connect to these local roots while its chain is too old`, with
  their addresses. When the rule applies, every node logs `The chain is too old: only
  bootstrap peers and trustable local roots are used`.
- *What to set:* `"trustable": true` on the group with your own relays, or your own
  block producer. For a producer that connects to your relays only, also
  `"bootstrapPeers": null` and `"useLedgerAfterSlot": -1`. In the Helm chart that is
  `topology.bootstrapPeers: false`, since null stands for the release's list there. A
  SIGHUP applies a changed topology.

**Before you upgrade a block producer: check the VRF key file's permissions.** The node
does not start if users other than the owner and the group have any permission on it
(for example mode `0644`). Run `chmod 600 vrf.skey`; in your own Kubernetes manifests
mount it with `defaultMode: 0400`. A group permission only logs a warning.

**Before you upgrade a block producer: check the counter of its operational
certificate.** The node now checks its own blocks as it checks those of a peer, before it
stores or announces them. The counter is valid if it is equal to the one the chain holds
for your pool, or one higher.

- *How to check:* run this against one of your relays that is at the tip, with the
  certificate that the producer uses. A v2.8.0 producer can count its own refused blocks.

  ```bash
  dugite-cli query kes-period-info --op-cert-file opcert.cert \
    --socket-path ./node.sock --mainnet
  ```

  Compare `qKesOnDiskOperationalCertificateNumber`, the certificate's counter, with
  `qKesNodeStateOperationalCertificateNumber`, the chain's. The second is `null` if the
  chain has no counter for your pool, which counts as 0: then 0 and 1 are valid. Use the
  `dugite-cli` of this release, or `cardano-cli`: the one of v2.8.0 prints the
  certificate's counter in both places.
- *Why a producer that seemed to work can now show `TraceForgedInvalidBlock`:* up to
  v2.8.0 the node did not check the counter of its own blocks. It logged
  `TraceAdoptedBlock` and announced them. cardano-node did not accept these blocks before
  either: it refuses such a counter in every block it receives.
- *What to do:* issue a certificate with the right counter, see
  [A Certificate with a Wrong Counter](../running/block-producer.md#a-certificate-with-a-wrong-counter).

**Secret key files written by an earlier `dugite-cli` may be readable by every user of
the machine** (it did not set a file mode). Run `chmod 600` on your signing keys, and
consider new keys if the machine is shared. This release writes them with mode `0600`.

**The KES key is erased when its operational certificate expires**, as in
cardano-node. If the clock was wrong and you set it back, send SIGHUP or restart. The
node also keeps only the current period's key in memory, and it no longer starts with
a KES key that the certificate does not name.

**A database of another network is refused** before it is opened (the magic in
`protocolMagicId` differs from the configuration's). Nothing is changed.

**Transactions of a peer that has just connected arrive up to 60 seconds later**, as
with cardano-node: the node now waits `TxSubmissionInitDelay` (default 60 s) before it
asks a new peer for its first transaction ids. Blocks are not affected. On a private
network or a test network that should not wait, set `"TxSubmissionInitDelay": 0` in the
node configuration, as you would for cardano-node.

**Update dashboards and alerts.** `dugite_rollback_count_total` is gone. Use
`dugite_ledger_reorg_total` for chain switches of the ledger;
`dugite_chainsync_rollback_messages_total` counts the rollback messages of peers,
which are routine.

**`dugite-cli` queries are stricter.** `query pool-params`, `stake-snapshot` and
`pool-state` need `--all-stake-pools` or `--stake-pool-id`. The parameter,
constitution, stake and UTxO queries print what cardano-cli 11.7 prints, and a reply
that cannot be read is an error, not a set of default values. `transaction build-raw`
needs `--fee`; `calculate-min-required-utxo` prints `Coin N`;
`--calculate-plutus-script-cost` is refused. The `governance action create-*` commands
take a stake address for the return of the deposit, and no payment address.

**Pool relays have a port option of their own.** In `dugite-cli stake-pool
registration-certificate`, write `--pool-relay-ipv4 1.2.3.4 --pool-relay-port 3001` for
`--pool-relay-ipv4 1.2.3.4:3001`, and the same for `--single-host-pool-relay`. The old
form is an error. The relays now stand in the certificate in the order of the command
line, as with cardano-cli.

**Upgrade `dugite-cli` together with the node.** The node now refuses requests that
cardano-node refuses, and it closes the connection. The `dugite-cli` of v2.8.0
sends such requests for `query stake-snapshot`, `leadership-schedule`, `pool-params` and
`drep-state`, so these commands fail with a closed connection until you upgrade it.

**The first start checks every stored block, once.** Versions up to v2.8.0 left the
first blocks after a Mithril import out of the stored chain on mainnet, more than a
hundred of them, without an error (preprod and preview lose none). So the first start reads the whole database
before the replay. That took 5.4 s on preprod (9.3 GiB, fast SSD). For mainnet it is
estimated, not measured: 3 to 10 minutes on an SSD, about half an hour on a hard disk.
`/live` stays 200 meanwhile, and `/ready` and `/health` are 503 until the database is
open, so a `helm upgrade --wait` can run into its timeout. A start that is stopped
during the check begins it again and loses nothing else.

If the check finds such a gap, it logs `STORED CHAIN DAMAGED` with `there is a gap` and
the number and slots of the blocks after it. It removes these, and the node fetches them
from its peers again. If they are more than an epoch, a new `mithril-import` is faster,
and the message says so.

**The replay also corrects a ledger that v2.8.0 left wrong.** The three cases below were
found in its source. No report from a running node is known. You do not have to look for
them before the upgrade: the replay starts from genesis with a new UTxO store.

- *A replay from genesis that was killed* (issue #2068). The next start can take the old ledger
  snapshot together with a half-filled UTxO store. Outputs are then missing, and spent ones
  are still there. The node looks healthy until a valid block spends a missing output:
  it refuses that block and stays there. A `kill -9` or a crash in normal
  running can do less obvious harm: if an epoch began after the last ledger snapshot, the
  stake of that epoch can be wrong, and with it the rewards.
- *A failed write to the UTxO store*, on a full disk for example (issue #1978). v2.8.0 logs
  `Failed to save UTxO store snapshot` or `LSM flush failed during snapshot` and goes on
  without the latest changes. After the next write that works they are lost for good.
- *The expiry of DReps* (issue #1744). A DRep that voted or updated its registration under protocol
  version 9 could get an expiry that is too late. That can change the result of a close
  vote on a governance action.

If you stay on v2.8.0 and one of the first two may have happened, stop the node, wait until the
process is gone, and move `utxo-store` **and** every `ledger-snapshot*` out of the database
folder, both together. Moving only `utxo-store` can cause the first case. The next start
replays from genesis; let it finish. On mainnet with a database from a Mithril import, use a
new `dugite-node mithril-import` instead: v2.8.0 cannot replay across the gap described above.

**Databases begun by v2.7.1 or older: create them again when it suits you** (issue #2131).
These versions did not number the files in `immutable/` by slot. v2.8.0 can stop copying
blocks into them. It then only logs `flush to immutable failed`, again and again, and keeps
every new block in memory and in `volatile/volatile-wal.bin`, which grow. No block is lost.

- *How to recognise it:* v2.8.0 warns at the start `this database predates the slot-derived
  chunk numbering`, this release `this database was begun by dugite v2.7.1 or older`. The
  highest number of a `.chunk` file is not the slot of its last block divided by 21,600
  (mainnet and preprod) or 4,320 (preview).
- *After the upgrade* the waiting blocks are copied and the node goes on. cardano-node
  cannot read such a database, before or after. To get one that it can read, use
  `dugite-node mithril-import`, or sync into a new directory.
- *If such a database is still in the Byron era*, the node halts at the next epoch boundary block
  and says so. Then you have to create it again.

**Databases synced from genesis by a version before v2.0.1: import again.** These can
lack the Byron epoch boundary blocks. cardano-node cannot use such a database, and the
check cuts it at the first missing block, so almost the whole chain goes.

**`--snapshot-bulk-min-blocks` and `--snapshot-bulk-min-secs` are refused.** Neither
ever had an effect, so a node started with one of them now stops with a message instead
of going on without it. Take them out of your service file before you upgrade. What
limits ledger snapshots during a bulk sync is `SnapshotMinIntervalBulkSync` under
`LowLevelGenesisOptions` in the node configuration (seconds, default 1800). The Helm
chart, the compose files and the scripts of this repository never passed them.

**Helm: use the chart of this release, or set `mithril.enabled: false` now.** Up to v2.8.0
the chart imports a Mithril snapshot at every start of the pod: it downloads the chain again
and replaces the database, although its documentation said otherwise. The chart of this
release imports only if there are no blocks on the volume, so the first `helm upgrade` to it
keeps your database and the node replays it, as described above. Two cases need you:

- *You want a new import instead of the replay:* delete the volume claim before the upgrade,
  with the Deployment scaled to 0.
- *The old init container was interrupted during its last import:* the volume can hold a part
  of the blocks, and nothing marks it. Delete the claim here too.

An `image.tag` of v2.8.0 or older does not work with the new chart unless you set
`mithril.enabled: false`. See [Mithril import](../running/kubernetes.md#mithril-import).

**Give the node 300 seconds to stop, wherever it is supervised:** `TimeoutStopSec=300` in
systemd, `terminationGracePeriodSeconds: 300` in Kubernetes, `--stop-timeout 300` for
`docker run`, `stop_grace_period: 300s` in Compose. Docker and Compose kill it after 10
seconds otherwise. Our unit files and the chart have the value. A stop that is stuck ends by
itself before that.

**`--skip-eagerly-validated-header-crypto` will be removed.** The option never had
an effect: the only code that read it was never called. A node started with it
still starts and logs one warning. Take it out of your service file; a later
release will refuse it.

**Syncing the Byron era from a dugite node needs this release on that node**
(issue #2037). Dugite up to v2.8.0 serves Byron headers in a form that
cardano-node cannot read, and this release refuses it too: the node logs
`a Byron header without the kind and size of its block` and drops the peer. A
node that starts from genesis with only such peers gets no further than genesis.
Upgrade the peers, or add a cardano-node to the topology. Nodes that are past
Byron, or restored with `mithril-import`, are not affected.

**Check your topology file before you upgrade.** It is now read as cardano-node
11.2.4 reads it. The node does not start if

- the file does not exist (before, the node ran on mainnet's bootstrap peers);
- `localRoots` or `publicRoots` is missing or `null`; an empty list is fine;
- it has only the old list named `producers` or `Producers`;
- **`bootstrapPeers` is `[]` and no local root group with an address is
  `trustable`.** This can stop a block producer, also one installed with the Helm
  chart, where `trustable` is `false` unless you set it. Set `trustable: true` on the
  group with your relays. `"bootstrapPeers": null` works too, in the
  chart `topology.bootstrapPeers: false`.

If the old list stands beside `localRoots` and `publicRoots`, the node starts but
**no longer connects to the peers in it**, and logs a warning. On SIGHUP the same
errors are logged and the topology in use stays. This check prints `true` for a file
that needs no change:

```bash
jq '(.localRoots | type) == "array" and (.publicRoots | type) == "array" and ((.producers // []) + (.Producers // []) == []) and (.bootstrapPeers != [] or any(.localRoots[]?; .trustable == true and .accessPoints != []))' topology.json
```

For the Helm chart, run it on the `topology.json` in the ConfigMap that
`helm template` prints. If it prints `false`, add a missing list as `[]`, and move
each old entry to `localRoots`. The address field has another name there:

```json
"producers": [{ "addr": "relay.example.com", "port": 3001, "valency": 1 }]
```

becomes

```json
"localRoots": [
  {
    "accessPoints": [{ "address": "relay.example.com", "port": 3001 }],
    "advertise": false,
    "trustable": true,
    "hotValency": 1
  }
],
"publicRoots": []
```

Set `trustable` only for nodes you run or trust. The topology files we ship pass the
check, and the Helm chart always writes both root lists.

**Networks with their own genesis files (devnets): start with an empty database.**
Genesis files are now read as cardano-node reads them, and a file it refuses stops
the node at startup. Some values that were ignored are now used: `extraEntropy`,
the relays and metadata of genesis pools, stake pointers, and the expiry of genesis
DReps. A database made by an older release keeps the state, and perhaps blocks, that
came from the old reading, so delete it and sync again. Mainnet, preprod and preview
are not affected.

**The metrics server listens on `127.0.0.1` by default**, as cardano-node's does.
Before, it listened on all interfaces. If Prometheus, a health probe or a dashboard
on another host uses the port, start the node with `--metrics-host 0.0.0.0` or set
`MetricsHost` in the config file, and let a firewall admit only that host. Without
that the scrape fails with "connection refused". The container image and the Helm
chart set the address themselves, but the chart no longer publishes the port on a
`LoadBalancer` or `NodePort` Service, and limits who may connect to a producer's. See
[Who can reach it](../running/monitoring.md#who-can-reach-it) and
[Metrics port exposure](../running/kubernetes.md#metrics-port-exposure).

**A node that stops itself ends within a time limit.** When the node halts, after a
storage failure for example, and is stuck so that it cannot shut down in order, the
process now ends after 90 seconds with exit code 1. It already did so after a
SIGTERM. `DUGITE_SHUTDOWN_DEADLINE_SECS` changes the limit for both. The node now
also halts when one of its own long-running tasks fails, where it used to run on
without it. Let your supervisor restart the node after exit code 1. Once a node has
stopped and saved, its process ends within 30 seconds, whatever is still running in it,
and at once on another SIGTERM. The exit code stays that of the stop. See
[Troubleshooting](./troubleshooting.md#a-task-of-the-node-panicked-or-ended).

**Check every script that calls `dugite-cli transaction build` or `build-raw` before you use it with
this release.** Three things have another meaning now. The old command line still exits with 0 and
builds a **different transaction**:

- `--tx-out-inline-datum-value` takes JSON without a schema, as in cardano-cli. `'{"int":42}'` was
  the number 42 and is now a map with the key "int" (CBOR `a143696e74182a`). Write `42`, or use
  `--tx-out-inline-datum-file`, which still takes `{"int":42}` as the number.
- `--tx-out-inline-datum-value`, `--tx-out-inline-datum-file` and `--tx-out-reference-script-file`
  belong to the `--tx-out` before them, as in cardano-cli. If there is none, or it has a datum or a
  script already, they belong to the next one. Without `INDEX:` they went to the first output, wherever
  they stood. For the two `-file` options, command lines with `INDEX:`, or with one output, mean the
  same as before. `--tx-out-inline-datum-value` changes in every case, also with `INDEX:`.
- `--tx-in-script-file`, `--tx-in-datum-file`, `--tx-in-redeemer-file` and `--tx-in-execution-units`
  belong to the `--tx-in` before them, as in cardano-cli. The first ones went to the first `--tx-in`,
  wherever they stood. With `--tx-in A --tx-in B --tx-in-script-file ...` the script now locks B and
  no longer A. A command line means the same as before only if no input without a script stands
  before an input with one; that the script directly follows its input is not enough. A list of all
  inputs followed by several scripts is refused.

  Options that have no input before them, or one that has these options already, belong to the next
  `--tx-in`, as in cardano-cli. The same holds for the scripts of certificates, withdrawals, votes and
  proposals. dugite-cli refuses the same input twice with a script each, which cardano-cli 11.7
  accepts: it writes the input once but a redeemer for index 0 and one for index 1, and no node accepts
  that transaction.

Funds are at risk: an output at a PlutusV1 or V2 script address that has no datum, or not the one
that the script expects, is **locked for good**. Look at the outputs with `dugite-cli debug
transaction view --tx-body-file` before you sign.

**`dugite-cli` no longer assumes mainnet.** Commands that talk to a node, `address build`,
`byron key signing-key-address`, `stake-address build`, `stake-pool registration-certificate` and `genesis initial-txin` need the
network: give `--mainnet` or `--testnet-magic`, or set `CARDANO_NODE_NETWORK_ID` to `mainnet` or to the
magic. Without it they stop with an error. `transaction build` with `--fee` and without scripts
needs no network. For `byron key signing-key-address`, `--testnet-magic 764824073` gave a mainnet address;
it is a testnet's now, as in cardano-cli.

**`dugite-cli transaction build` without `--fee` balances the transaction as cardano-cli does**: with
withdrawals, deposits and refunds, a fee for all signers and reference scripts, and the change. It
used to leave these out, and the node refused the transaction. An input that the node does not know,
and an output or change below the minimum, are errors now. A transaction that needs a script or spends
from a Byron address is refused: give its fee with `--fee`.

**`dugite-cli transaction build` with neither `--fee` nor `--socket-path` is an error now.** It
built the transaction with a fee of 200000 lovelace and wrote no change. Give the fee, or give
`--socket-path`, `--change-address` and the network, and the fee is calculated.

**`dugite-cli transaction build` and `build-raw` write a whole transaction**, type `Tx ConwayEra`, as
cardano-cli does. It was only the body, type `TxBodyConway`, with the scripts and the metadata in
fields of their own. A script that hashes or decodes `cborHex` itself has to take the first of the four
parts now; `dugite-cli transaction txid` gives the transaction id of either. Files that an earlier
version built can still be signed.

**The files of `dugite-cli governance action` and `governance vote create` are those of cardano-cli**,
an action with the type `Governance proposal`. It was `GovernanceActionConway`, which neither
`transaction build` nor cardano-cli took: write such a file again. `action view` and `vote view` print
what cardano-cli 12 prints, the parameters of an update by their names, and refuse a file that is
damaged or has another type.

**The options of `dugite-cli governance action` and `governance vote` are those of cardano-cli 12.** The
old names, such as `--deposit`, `--return-addr` and `--vote yes`, still work: scripts need no change, but
each command prints a line on stderr with the new names. A script that takes any output on stderr for a
failure has to change to them; [Governance](../cli/governance.md#old-names) has the list. Some values
are refused that no node takes or that were not used: a second voter in one command, a `+` in front of a
number, a threshold above 1, a major protocol version above 13, and 0 for `perasHealingFactor`.

Three things differ from cardano-cli on purpose. Execution units above 63 bits are refused, since no
node takes them. A `--cost-model-file` with an unknown language is refused; cardano-cli leaves that
language out without a word. And `--add-cc-cold-verification-key` and the other options for a committee
key take the key in bech32 as well as in hex. The option that cardano-cli 11.7 calls
`--ref-inputs-cost-per-multi-asset-policy` has the name of version 12,
`--ref-inputs-cost-per-multi-asset-byte`.

**`dugite-cli transaction txid` prints JSON**, `{"txhash": ...}`, as cardano-cli does. It was the hash
alone. A script that uses the plain hash needs `--output-text` now:

```bash
txid=$(dugite-cli transaction txid --tx-file tx.signed --output-text)
```

**Four things are refused, as in cardano-cli**: spaces around the number of `--fee`, a vote file
without a `description`, a `--mint` in which all quantities of a policy are or add up to 0, and a
`--mint` without the scripts of its policies. It can be given once, with all assets in one value.

**`dugite-cli transaction view`, `transaction submit` and `debug transaction view` check the file**, as
the other `transaction` commands do: it has to be a Conway transaction with a `type`. `submit` sent
whatever was in `cborHex`, and `debug transaction view` took a file of unknown type for Conway's. It
shows Dijkstra transactions too, but no longer those of an era before Conway, as cardano-cli. Its
output now has the form of cardano-cli 12, so a script that reads the fields of earlier versions needs
other names (`.fee` is `"200000 Lovelace"`, before it was `.body.fee`). It also shows transactions with
withdrawals, votes or tokens, where it failed, and writes YAML. `transaction view` prints every field
of the body, with whole addresses, where it had only counts for some and the start of an address.
`transaction build` and `build-raw` print nothing on stdout, as cardano-cli: the fee is on
stderr. `submit`
refuses the unsigned `TxBodyConway` files of earlier versions: sign them first.

**`dugite-cli transaction assemble` takes only a `TxWitness ConwayEra` file as a witness**, and
`--certificate-file` only a file of the type `Certificate`, `CertificateConway` or
`CertificateShelley`, as cardano-cli does. The type was not looked at. Earlier versions wrote a witness as
`TxWitness ShelleyEra`: make it again with `transaction witness`.

**Certificate files of dugite-cli have the type `Certificate`**, as cardano-cli's. They had
`CertificateShelley` or `CertificateConway`, and some another description. dugite-cli and cardano-cli
read the old files too; only a script that looks at the type has to change.

**A wrong command line gives exit code 1**, in dugite-cli as in cardano-cli and in dugite-node as in
cardano-node. It was 2. Look for a 2 in scripts and in the settings of your supervisor.

**The Byron key commands of dugite-cli read and write the files of cardano-cli.** `byron key` and
`key convert-byron-key` read the binary file of `cardano-cli byron key keygen`, and with
`--byron-legacy-formats` or a `--legacy-byron-*` key type the older one of cardano-sl.

- `byron key convert-byron-key` writes the type `PaymentSigningKeyByron_ed25519_bip32`, with the
  public key. It wrote `PaymentExtendedSigningKeyShelley_ed25519_bip32` without it, which cardano-cli
  does not read. Convert the Byron key again. If you have only the converted file, change its type to
  `ByronSigningKey`, and dugite-cli reads it.
- `byron key migrate-delegate-key-from` writes that binary file, and refuses to write over a file. It
  expects a legacy key: for a binary key of the Byron era give `--byron-formats`. The files of type
  `ByronSigningKey` that it wrote before are still read.
- `byron key convert-byron-genesis-vkey` writes the type `GenesisVerificationKey_ed25519`. It wrote
  `GenesisUTxOVerificationKey_ed25519`, which `genesis genesis-delegation` refuses: convert the key
  again.

**`dugite-cli transaction submit` and the queries have no default socket `node.sock` any more.** Give `--socket-path` or set
`CARDANO_NODE_SOCKET_PATH`, as for cardano-cli. `transaction build` reads the variable too: with it and
without `--fee` it asks the node and calculates the fee.

**`--change-address` together with `--fee` is refused.** It had no effect: the change was paid to
nobody, and the node refused the transaction. Give the change as a `--tx-out`.

**`dugite-cli transaction calculate-min-fee` prints JSON**, `{"fee": 168449}`, as in cardano-cli. For
the old form, `168449 Lovelace`, give `--output-text`.

**dugite-cli refuses key files that it took before.** This stops a script with an error and changes
nothing silently:

- `genesis create-staked` of earlier releases wrote stake keys with the types
  `StakeSigningKey_ed25519` and `StakeVerificationKey_ed25519`. Change `type` in these files to
  `StakeSigningKeyShelley_ed25519` and `StakeVerificationKeyShelley_ed25519`.
- `cborHex` must be the key as a CBOR byte string (`5820` and the 32 bytes of a normal key). A raw
  key without that header is refused; put `5820` in front of it.
- A key of another kind than the option takes is refused, and so is a file without `type` or
  `description`.

**dugite-cli refuses addresses that it took before**, as cardano-cli does. `--tx-out`,
`--change-address` and `query utxo --address` take payment addresses, `--withdrawal` takes stake
addresses, and each must have its full length, a valid bech32 checksum and the prefix of its network.
Before, `--tx-out` also took a stake address, a pool id or a cut-off address and built an output that
nobody can spend. Byron addresses (base58) are now accepted where cardano-cli accepts them.

**The `query` commands of dugite-cli print what cardano-cli prints.** A script that reads the old
output needs a change:

- `utxo` prints JSON. The table needs `--output-text`; its rows still begin with the transaction id,
  the index and the lovelace, but the columns are at other places and the datum is `NoDatum`,
  `DatumHash ...` or `Datum ...`. `--address`, `--tx-in` and `--whole-utxo` exclude each other;
  `--tx-in` won silently before. While a node is still in an era before Babbage, the JSON leaves out
  the keys for inline datums and reference scripts, and before Alonzo all datum keys. They were `null`
  before.
- **`tip` and most other queries no longer write a line end after the last line of their JSON.** A
  shell loop with `while read` loses that line: use `while read -r line || [ -n "$line" ]`, or read the
  output with `jq`.
- `drep-stake-distribution`, `ref-script-size` and others indent their JSON with four spaces instead
  of two.
- `--output-yaml` works in every query that has the option. Several refused it with an error.
- `protocol-parameters --out-file` prints nothing on stdout. It printed
  `Protocol parameters written to: ...`.
- `tx-mempool` prints JSON. `next-tx` gives the id of the first transaction; before, it printed
  all of them with their CBOR. `tx-exists` now also works with a cardano-node: it sent the id
  without the era, which cardano-node cannot read.
- `gov-state` prints the whole state: `committee`, `constitution`, `currentPParams`, `futurePParams`,
  `nextRatifyState`, `previousPParams` and `proposals`. Fields of the old summary such as
  `committeeSize`, `constitutionUrl` and `actionType` are gone.
- `ratify-state` prints JSON instead of text, and `pool-params` the same JSON as `pool-state`.
- `spo-stake-distribution` prints a list of `[pool, stake, DRep of its reward account or null]`
  instead of an object from the pool to its stake. The third entry is also `null` for a pool that is
  retired.
- `ledger-peer-snapshot` prints the pools with their stake and relays instead of the reply in hex, and
  refuses a reply that cardano-cli refuses.
- `proposals` needs `--governance-action-tx-id` and `--governance-action-index` together.

**The `governance` commands refuse hashes of a wrong length**, and half of a pair: an anchor needs its
URL and its hash, a previous governance action its transaction id and its index. With one of the two
missing, the other was left out of the certificate, vote or proposal without a message.

**dugite-cli writes datums in the same bytes as cardano-cli.** An output that was
locked with the hash of the old bytes (lists and fields with their length in
front) can no longer be spent with `--tx-in-datum-file`; inline datums are not
affected. Put the old CBOR into a file, check it with `dugite-cli transaction
hash-script-data --script-data-cbor-file`, and spend the output with
`cardano-cli transaction build --tx-in-datum-cbor-file`.

**Do not use a hash that `dugite-cli transaction hash-script-data` printed before this release.** It
is not the hash of the datum: with a datum in the detailed schema, `--script-data-file` printed
`11b84c131ccb5b447f33e1f6e37fa56a9f1211aa6a479e9a51d2ea12d99ac10b` whatever the datum was. An output at
a Plutus script address with such a hash as its datum hash **cannot be spent**, with the old datum
bytes neither, because no datum has that hash.

**Local tools need node-to-client version 23 or 24.** On its local socket the node now offers
the versions that cardano-node 12.0.1 offers. Versions up to v2.8.0 also took 16 to 22.
A tool that works with cardano-node 12.0.1 works with dugite. A tool built for a
cardano-node older than 10.7.0 no longer connects: this can be an old `cardano-cli`, or an
old release of a program that uses the socket, such as db-sync or Ogmios. Its handshake is
refused with `VersionMismatch`, which lists 23 and 24 as the versions of the node (some tools
print them as 32791 and 32792, the numbers on the wire). Upgrade the tool. The `dugite-cli` of this
release works.

**`cardano-cli` 11 cannot read some replies.** The node answers as cardano-node 12.0.1 does,
which writes the ledger state and the protocol state in a new form, before the Dijkstra hard
fork too. The `cardano-cli` of cardano-node 11.2 fails on `query protocol-state`, `query
leadership-schedule` and `query kes-period-info`, and prints `query ledger-state` as raw CBOR,
with cardano-node 12.0.1 as with dugite. Use the `cardano-cli` of cardano-node 12, or
`dugite-cli`. The other queries work with both.

**gRPC with TLS works, and connections have a limit.** With `Rpc.Tls` set, the gRPC
server ended with a panic while it started: the node ran on without it, and clients
got "connection refused". If you put a proxy in front only for that reason, you can
now use `Rpc.Tls`. A certificate or key that cannot be used now stops the node at
startup, as a missing file already did. The server also takes at most 64 connections,
16 of them from one address (with IPv6, from one /64). If your clients come through one proxy, set
`MaxConnectionsPerAddress`. See
[Connection limits](../running/utxo-rpc.md#connection-limits).

**Peers and local clients see a block only after the ledger has validated it**, as with
cardano-node. ChainSync, BlockFetch, the tip and the gRPC services showed it as soon as it was
stored. A switch to another fork now appears in one step, and a fork that turns out invalid is
never seen. For gRPC clients:

- `FollowTip` and `WatchTx` end with an error when a client is too slow for them or the node
  cannot go on with them. Before, they went on with a gap or stood still. Connect again.
- Reads of the ledger wait while the node changes to another fork, and can be refused with
  `UNAVAILABLE`. Ask again.

**A node whose ledger is ahead of its stored blocks no longer stops for want of connections.** It
logs a warning every five minutes. It stops, with an error as its exit code, when for five minutes
only blocks from after the gap have come. Restart it, or let your supervisor do so. If it stops
again for this reason, import the database again.

**Script hashes that dugite-cli printed before this release can be wrong.** Compute them again with
`dugite-cli hash script`, which now agrees with cardano-cli, before you send anything to an address or
policy made from one:

- a Plutus script file with **two** CBOR byte strings around the program, as older cardano-cli
  versions wrote it, got another hash than the script has on chain (`hash script`, and every
  `--*-script-file` that makes a credential). An output at an address with the old hash cannot be
  spent with that script.
- a native script with a list of **24 or more** scripts got the hash of another encoding than
  cardano-cli's (also in `transaction policyid`).

**Reference scripts and script witnesses of dugite-cli up to this release, v2.8.0 included, are wrong
for a Plutus script file with one CBOR byte string around the program**, as compilers write it.
`--tx-out-reference-script-file` and `--tx-in-script-file` took that byte string off. For the
`cborHex` `450101002499` the output held `0101002499`, and now holds `450101002499`, as with
cardano-cli. Such a reference script does not have the hash of the script, so no input can use it. The
ledger refuses a transaction with it (`MalformedReferenceScripts`, or `MalformedScriptWitnesses` for a
witness): if you kept one that dugite-cli built, signed or not, build it again. Files with two byte
strings gave the right bytes here.

A script file must now be a complete text envelope (`type`, `description`, `cborHex`) or a native
script as JSON. `hash script` and `--tx-in-script-file` refuse a Plutus script that does not decode.

### Known limits of this release

**Not measured on mainnet:** a full node. That covers the replay from genesis, `mithril-import`
with its first start, and an epoch change. The import of mainnet's ledger state alone was tested:
the result equals cardano-node's state. On preprod the whole way was run: import, first start,
change of epoch, restarts. Try a mainnet upgrade on one relay first.

**For block producers**

- **At each epoch change the producer skips about 3 slots, at most 5** (issue #1774). It cannot
  check whether it leads a slot while it applies the first block of the epoch. A block that was
  due in one of these slots is lost. The figures come from an artificial ledger state of mainnet's
  size. `dugite_forge_slots_missed_total` counts such slots.
- **A full mempool can delay the next block** (issue #1790). After each block the node checks the
  waiting transactions again before it goes on, and after a hard fork it checks them in full. How
  long that takes has not been measured.

**For relays**

- **While a node syncs the eras before Babbage, it does not check the signatures of headers when
  they arrive** (issue #1924). A peer without keys can mislead it for a time and hold up the sync.
  The blocks themselves are checked in full before the ledger takes them.

**For every node**

- **Single values of the pool ranking record can differ from cardano-node's in the last bit** on
  some platforms (seen on macOS), because they are calculated with the machine's own float library
  (issue #1071). Only local queries use them: `GetNonMyopicMemberRewards` and `GetRewardInfoPools`
  calculate with them, and `query ledger-state` shows them. No block and no reward depends on them.
- **A local client that connects while the node applies a block has to wait** (issue #2174). At an
  epoch change on mainnet that is several seconds. After 30 seconds it is refused and can connect
  again.
- **While it syncs, the node saves its ledger at most every 30 minutes** (issue #2176);
  cardano-node does so every 10. After a kill or a power cut it replays from the last snapshot.
  No block is lost. `SnapshotMinIntervalBulkSync` changes the interval.

### v2.4.3

**Drop-in.** `SNAPSHOT_VERSION` is unchanged at **31**. No re-sync, no
re-import, no snapshot wipe, no config change. Stop the node with SIGTERM,
replace the binaries, restart.

### Release notes that changed operator behaviour

From v2.1.0 to v2.4.5, these are the releases that changed anything on disk or in
the shutdown/startup contract. For later ones see the upgrade matrix.

- **v2.4.0** — added two files inside the database directory: `<db>/lock` and
  `<db>/immutable/clean`. Both are created automatically and need no operator
  action. Consequence worth knowing: `<db>/lock` is an exclusive advisory flock
  held for the lifetime of `dugite-node run`, so a **second process cannot open
  the same database directory** — it fails fast naming the holder's PID. Tools
  that open the ChainDB (`dugite-node db info`) now fail against a live node by
  design. See [Troubleshooting](./troubleshooting.md#database-directory-is-locked).
- **v2.3.0** — bumped `SNAPSHOT_VERSION` **30 → 31** (issue #919, per-era
  min-UTxO). Existing
  databases replay on first restart; blocks are not discarded.
- **v2.1.0** — fixed the Mithril import path that dropped `Proposals.pRoots`
  (#898). Databases imported by any *earlier* version must be re-imported.

## Upgrade procedure

### 1. Stop the node — SIGTERM, never SIGKILL

```bash
# Graceful shutdown
systemctl stop dugite-node
# or, with the process ID of this node (pgrep -fl dugite-node lists all of the machine)
kill <PID>                    # SIGTERM; it does not wait for the end
```

On SIGTERM (or SIGINT / `Ctrl-C`) the node demotes its peers, flushes volatile
blocks to the ImmutableDB, fsyncs the chunk and index files, writes `tip.meta`,
stamps the `immutable/clean` marker, and saves a final ledger snapshot.

`kill -9` skips all of that. The active chunk's index and the clean marker are
left in an unknown state, so the next start pays for an index rebuild and
possibly a chunk reconciliation. Wait for the process to actually exit — the
final snapshot can take minutes on large databases. Your supervisor has to allow for that:
give it 300 seconds.

A second SIGTERM during shutdown forces an immediate exit (`exit 143`), so do
not spam the signal.

### 2. Install the new binaries

**From a release tarball:**

```bash
curl -LO https://github.com/michaeljfazio/dugite/releases/latest/download/dugite-x86_64-linux.tar.gz
tar xzf dugite-x86_64-linux.tar.gz
sudo mv dugite-node dugite-cli dugite-monitor dugite-config /usr/local/bin/
```

Published targets: `dugite-x86_64-linux.tar.gz`, `dugite-aarch64-linux.tar.gz`,
`dugite-aarch64-macos.tar.gz`. Checksums are attached to each release as
`SHA256SUMS.txt`.

**From source:**

```bash
git pull
cargo build --release
sudo cp target/release/dugite-node target/release/dugite-cli \
         target/release/dugite-monitor target/release/dugite-config \
         /usr/local/bin/
```

**Container:**

```bash
docker pull ghcr.io/michaeljfazio/dugite:<version>
```

**Helm:** the chart is published to `oci://ghcr.io/michaeljfazio/charts/dugite-node`
and its `appVersion` tracks the node release. See
[Kubernetes Deployment](../running/kubernetes.md).

### 3. Restart

```bash
dugite-node run \
  --config config.json \
  --topology topology.json \
  --database-path ./db \
  --socket-path ./node.sock \
  --host-addr 0.0.0.0 \
  --port 3001
```

Confirm the node resumed from the right place:

```bash
dugite-node --version
dugite-cli query tip --socket-path ./node.sock --testnet-magic 2
```

### 4. Watch the first minute of logs

An upgrade is the most likely moment for a database problem to surface. These
lines are the ones that matter:

| Log line | Meaning |
|---|---|
| `Quarantined unreadable ledger snapshot` | `SNAPSHOT_VERSION` changed — replay is running, this is expected on a version bump |
| `STORED CHAIN DAMAGED` with `there is a gap` | Blocks are missing in the stored chain, as v2.8.0 left it on mainnet after a Mithril import. The node removes those after the gap and fetches them again |
| `This node's own ledger state may be wrong` | Headers of several peers do not fit this node's ledger. The message says how to make the state again |
| `Failed to import Haskell ledger snapshot` | The ledger state of a Mithril import could not be used. The node starts from a ledger snapshot of its own or, if it has none that can be used, stops and says what to do. Import again, or delete `haskell-ledger/` once the node runs from its own snapshot |
| `UTxO store cannot be used with this node` | The UTxO store schema changed — the store is wiped and the ledger replays from genesis, expected on a schema bump |
| `ImmutableDB: unclean shutdown detected (no clean marker)` | Previous stop was not graceful; the block index is being rebuilt |
| `Ledger tip is BELOW the ImmutableDB tip after replay` | Ledger/immutable seam — see [Troubleshooting](./troubleshooting.md#ledger-tip-is-below-the-immutabledb-tip) |
| `database directory is locked by another dugite process` | The old process has not exited yet, or a second node is pointed at the same directory |
| `inconsistent chunk … Refusing to open with a hole below the tip` | Storage damage below the tip — recovery required, see Troubleshooting |

## A node that halts at every start

Builds of `main` between 2026-11-30 and this release can meet a block in their
own store that the ledger refuses, and halt at every start with the same message:

```
LEDGER HALT: Rollback to slot N is below the in-memory rollback window …
```

No earlier release has this halt, v2.8.0 included.

**Upgrade the node.** From this release on, the block and those after it are
removed from the store before the node halts, so the next start does not meet
them again. The halt names what was removed. One halt can still happen, and the
start after it may replay from genesis; let it finish.

**If you cannot upgrade yet**, take the volatile blocks out of the way:

```bash
# Stop the node FIRST, and wait until the process is gone. Under systemd,
# `systemctl stop`: a kill is followed by a restart.
mv <database-path>/volatile <database-path>.volatile-aside
```

Then start the node. What to expect:

- The node goes on from the last block in `immutable/` and fetches the later
  ones from its peers. It needs at least one peer that has them.
- It starts from a ledger snapshot whose block is in `immutable/`. If there is
  none, it replays from genesis. Leave `ledger-snapshot*` and `utxo-store/`
  alone: snapshots of later blocks are passed over, not used by mistake, and
  deleting the usable one forces the replay.
- Blocks that this node forged and no peer has yet are only in the directory
  you moved. They are not on the chain after this. Keep the directory until the
  node is at the tip.
- It is a way out, not a fix. If a peer sends the refused block again it is
  stored again, and a later start can halt the same way.

Never delete `immutable/` for this.

## Re-import (only when the matrix says so)

```bash
# Stop the node FIRST and wait until it has ended: mithril-import is refused while it runs
# on this directory.
systemctl stop dugite-node    # or kill <PID>

dugite-node mithril-import --network-magic 1 --database-path ./db-preprod
```

**This replaces the database in that directory.** The import downloads and checks
everything first. Then it deletes `immutable/`, every `ledger-snapshot*` and `utxo-store/`.
Into a new, empty directory it deletes nothing, and the old node can run on meanwhile.

**If the first start after it stops**, the message says what to do, and unless the disk
failed no UTxO store was wiped. See [If the first start stops](../running/mithril.md#if-the-first-start-stops).

Network magic: mainnet `764824073`, preview `2`, preprod `1`. See
[Mithril Snapshot Import](../running/mithril.md).

An import of a real Mithril snapshot with this release, followed over an epoch boundary,
has not been run yet (issue #1122). The tests import a small snapshot of cardano-node
11.2.4 without transactions.

## Configuration compatibility

New config fields are optional with defaults, but an existing file can still stop a new
release from starting. The first release after v2.8.0 refuses several files that v2.8.0
took: see [Release after v2.8.0](#release-after-v280). Validate with the `dugite-config` of
the new release before you restart:

```bash
dugite-config validate config.json
```

Most config changes can also be applied to a **running** node with `SIGHUP`
(topology and log directives reload live; restart-required fields are listed in
the log and ignored). See [Troubleshooting](./troubleshooting.md#sighup-topology-reload-and-log-verbosity).

## Protocol version compatibility

Dugite tracks the handshake versions supported by the current `cardano-node`
release: **N2N v14–v15** and **N2C v23**. If the network hard-forks to an
era your build predates, peers will refuse the handshake — upgrade Dugite
before the fork. See the [Mini-Protocol Reference](./mini-protocols.md).

## Downgrading

**Keep a copy of the database if you may want to go back.** After the upgrade to the
first release after v2.8.0, v2.8.0 is not expected to open the database: the new
release's own replay notice says that an older release cannot open it afterwards.
This has not been tried. In general, a binary that meets a snapshot of a newer
`SNAPSHOT_VERSION` rejects it, and there is no forward-compatible reader. Restore the
copy, or start the older version on an empty database with `mithril-import`.
