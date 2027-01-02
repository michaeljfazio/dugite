# Configuration

Dugite reads a JSON configuration file that controls network settings, genesis file paths, P2P parameters, and tracing options. The format is compatible with the cardano-node configuration format.

Dugite reads both forms cardano-node 11.2 reads: the flat form shown below, and
the versioned `cardano-config` envelope cardano-node 11.2 publishes its network
configs in (see [Enveloped configs](#enveloped-configs)).

## Configuration File Format

The configuration file uses PascalCase keys (matching the cardano-node convention). The files shipped under `config/<network>/` are cardano-node 12.0.1's own, in the `cardano-config` envelope (see [Enveloped configs](#enveloped-configs)); `config/cardano-node-release.manifest` pins them. This is the same kind of file in the flat form, the one dugite shipped before:

```json
{
  "Network": "Testnet",
  "NetworkMagic": 2,
  "DiffusionMode": "InitiatorAndResponder",
  "ByronGenesisFile": "byron-genesis.json",
  "ByronGenesisHash": "83de1d7302569ad56cf9139a41e2e11346d4cb4a31c00142557b6ab3fa550761",
  "ShelleyGenesisFile": "shelley-genesis.json",
  "ShelleyGenesisHash": "363498d1024f84bb39d3fa9593ce391483cb40d479b87233f868d6e57c3a400d",
  "AlonzoGenesisFile": "alonzo-genesis.json",
  "ConwayGenesisFile": "conway-genesis.json",
  "DijkstraGenesisFile": "dijkstra-genesis.json",
  "TargetNumberOfRootPeers": 60,
  "TargetNumberOfActivePeers": 15,
  "TargetNumberOfEstablishedPeers": 30,
  "TargetNumberOfKnownPeers": 85,
  "TargetNumberOfActiveBigLedgerPeers": 5,
  "TargetNumberOfEstablishedBigLedgerPeers": 10,
  "TargetNumberOfKnownBigLedgerPeers": 15,
  "MinSeverity": "Info",
  "LogDirective": "info",
  "MetricsPort": 12796,
  "TestShelleyHardForkAtEpoch": 0,
  "TestAllegraHardForkAtEpoch": 0,
  "TestMaryHardForkAtEpoch": 0,
  "TestAlonzoHardForkAtEpoch": 0
}
```

> **Unknown keys are ignored.** The node's deserializer does not reject fields it
> does not recognise, so a typo in a key name silently leaves the default in
> force with no warning. Run `dugite-config validate <file>` to have unknown keys
> reported — see [Configuration Editor](./config-editor.md).

## Fields Reference

### Network Settings

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `Network` | string | `"Mainnet"` | Network identifier: `"Mainnet"` or `"Testnet"` |
| `NetworkMagic` | integer | auto | Network magic number. If omitted, derived from `Network` (764824073 for mainnet) |
| `DiffusionMode` | string | `"InitiatorAndResponder"` | Controls inbound connection acceptance. `"InitiatorAndResponder"` (default): for relays and block producers, accepts inbound N2N connections. `"InitiatorOnly"`: outbound only (no listening port opened), for a node that only follows the chain. Not for a block producer: relays cannot fetch its blocks, and the node logs a warning when it has forging keys |
| `PeerSharing` | boolean/null | `null` | Enable the peer sharing mini-protocol. When `null` (default), peer sharing is automatically disabled for block producers (when `--shelley-kes-key` is provided) and enabled for relays (cardano-node's default: off when any protocol key file is given). Set explicitly to override. It is also one of the three inputs of the Genesis HAA association mode: with peer sharing off, no ledger peers and no bootstrap peers, the node trusts only its `trustable` local roots (see [Genesis support](../architecture/genesis-support.md)) |
| `ConsensusMode` | string | `"PraosMode"` | `"PraosMode"` (default) or `"GenesisMode"` (trustless bulk sync) — the values a real cardano-node config actually uses (verified against cardano-node 11.0.1, which rejects any other spelling). `"Praos"` / `"Genesis"` are accepted as dugite-only legacy aliases. The `--consensus-mode` CLI flag, taking `praos` or `genesis`, overrides this field |
| `PreparedForging` | boolean | `true` | cardano-node's (12.0), for block producers. When `true`, the node chooses the transactions of a block one slot before a slot it leads, and makes the block as soon as the slot begins. If another block is adopted in between, it chooses them again on that one. When `false`, it chooses them when the slot has begun, and its blocks certify and announce no endorser block. A block that is not prepared waits for the epoch change if it is the first of an epoch, so it comes later by that time. It applies at startup only |
| `ExperimentalHardForksEnabled` | boolean | `false` | cardano-node's. Read, and decides nothing: since cardano-node 12.0 the highest protocol version of a node is fixed in the program. In dugite it is 12, as in cardano-node 12.0.1: it signals `ProtVer 12 0` in forged headers and stops following a chain that goes to version 13 |
| `StartAsNonProducingNode` | boolean | `false` | When `true` the node does not forge, even with block-producer credentials. The credentials are still loaded and checked. As in cardano-node, it applies at startup only: a SIGHUP enables forging if the credential files are in place, whatever this says. See [Standby Producers](./block-producer.md#standby-producers-switching-forging-with-sighup) |

> **`EnableP2P` is not a Dugite config key.** Dugite is always P2P; there is no
> non-P2P path to switch off. If your config file carries `EnableP2P` (from a
> cardano-node 8.x config) the node ignores it silently.

### Protocol

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `Protocol` | string/object | absent | Accepts either a bare string (e.g. `"Cardano"`, which is ignored) or an object carrying `RequiresNetworkMagic` |
| `Protocol.RequiresNetworkMagic` | string | `"RequiresMagic"` | Whether network magic is required in the handshake |
| `RequiresNetworkMagic` | string | none | The same setting at the top level, for guild-style and newer cardano-node configs |

> **These three are inert.** They are parsed so a cardano-node config file drops
> in without error, but nothing in the workspace reads them — Dugite always
> sends the network magic in the N2N handshake. `NetworkMagic` is the field that
> actually decides which network you join.

### Genesis Files

Genesis file paths are resolved relative to the directory containing the configuration file. For example, if your config is at `/opt/cardano/config.json` and specifies `"ShelleyGenesisFile": "shelley-genesis.json"`, Dugite will look for `/opt/cardano/shelley-genesis.json`.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `ByronGenesisFile` | string | none | Path to Byron genesis JSON |
| `ShelleyGenesisFile` | string | none | Path to Shelley genesis JSON |
| `AlonzoGenesisFile` | string | none | Path to Alonzo genesis JSON |
| `ConwayGenesisFile` | string | none | Path to Conway genesis JSON |
| `DijkstraGenesisFile` | string | none | Path to Dijkstra genesis JSON: the values the parameters of the Dijkstra era start with, and the Plutus V4 cost model. The same file for mainnet, preprod and preview. Overridden by the `--dijkstra-genesis` CLI flag |
| `ByronGenesisHash` | string | none | Expected Blake2b-256 of the Byron genesis file, as 64 hex characters |
| `ShelleyGenesisHash` | string | none | Expected Blake2b-256 of the Shelley genesis file |
| `AlonzoGenesisHash` | string | none | Expected Blake2b-256 of the Alonzo genesis file |
| `ConwayGenesisHash` | string | none | Expected Blake2b-256 of the Conway genesis file |
| `DijkstraGenesisHash` | string | none | Expected Blake2b-256 of the Dijkstra genesis file |

**The Byron, Shelley, Alonzo, Conway and Dijkstra genesis files are required.** A
configuration that does not name all five is refused when it is read, as
cardano-node's parser refuses it: without them the node has no genesis and no
network identity. (The legacy `GenesisFile` alias cardano-node still accepts for
Byron and Shelley is not read; name the files with their era keys.) The hashes
are optional in the flat form and required in the envelope.

A configuration from before cardano-node 12.0 names no Dijkstra genesis. Copy
`dijkstra-genesis.json` from `config/<network>/` next to your configuration and add, at
the top level or under `Configuration.Protocol`:

```json
"DijkstraGenesisFile": "dijkstra-genesis.json",
"DijkstraGenesisHash": "f1d98b8cc0e1f7bbd628c5cb5f7accf8f3c6496027d4d71e5d85374cbdd15ee3"
```

At startup the node checks that every configured genesis file exists (resolved
against the config file's directory), that every configured hash is exactly
64 hex characters and is the hash of the file, and then loads each genesis. Any
of these failing is a fatal startup error naming the era.

> **Tip:** Genesis files for each network can be downloaded from the [Cardano Operations Book](https://book.world.dev.cardano.org/).

### Hard Forks at a Given Epoch

`TestShelleyHardForkAtEpoch`, `TestAllegraHardForkAtEpoch`, `TestMaryHardForkAtEpoch`,
`TestAlonzoHardForkAtEpoch`, `TestBabbageHardForkAtEpoch`, `TestConwayHardForkAtEpoch` and
`TestDijkstraHardForkAtEpoch` (integers, default none) are cardano-node's. An era with
such a line starts at that epoch. An era without one starts when the chain votes for its
protocol version. The eras with a `0` decide in which era the chain **starts**. The
protocol version in the Shelley genesis does not.

| Network | Lines |
|---------|-------|
| mainnet, preprod | none; they start in Byron |
| preview | Shelley, Allegra, Mary and Alonzo at `0`; it starts in Alonzo |
| our local devnet | Shelley to Conway at `0`; it starts in Conway |
| a network of your own | the same lines as in the configuration of its cardano-nodes |

Every era up to the first one of the chain needs its line. With Conway at `0` alone the
chain starts in Shelley. A network of your own always needs `TestShelleyHardForkAtEpoch`:
`0` if it has no Byron era, otherwise the epoch in which it left Byron. Epoch numbers and
slot times follow from it. cardano-node can do without the line, starts the chain in Byron
and finds that epoch in the chain. Dugite cannot, and refuses to start without it. If the
cardano-nodes of the network do not have the line, add it for dugite only. Dugite makes blocks from the Babbage era on. On
a chain that is in an earlier era, a block producer follows the chain, logs `Not forging`
once, and forges when the chain reaches Babbage.

The lines must stay as they were when the chain started. If the first stored block is of
another era than they give, or none is stored and the network is a public one whose first
era is another, the node refuses to start, names the lines to add or to
remove, and leaves the database as it is. It also stops if a ledger snapshot was made with
another `TestShelleyHardForkAtEpoch`, and says which of the two to correct. On mainnet,
preprod and preview it warns when the setting is not the network's epoch (208, 4 and 0).

### P2P Parameters

These parameters control the P2P peer governor's target counts, matching the cardano-node defaults. The governor continuously works to maintain these targets by promoting/demoting peers and discovering new ones.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `TargetNumberOfRootPeers` | integer | 60 (100 for a block producer) | Target number of root peers (bootstrap, local and public roots, and ledger peers) |
| `TargetNumberOfActivePeers` | integer | 20 | Target number of active (hot) peers — fully syncing with ChainSync + BlockFetch |
| `TargetNumberOfEstablishedPeers` | integer | 30 | Target number of established (warm) peers — TCP connected, keepalive running |
| `TargetNumberOfKnownPeers` | integer | 150 (100 for a block producer) | Target number of known (cold) peers in the peer table |
| `TargetNumberOfActiveBigLedgerPeers` | integer | 5 | Target number of active big ledger peers (high-stake SPOs, prioritised during sync) |
| `TargetNumberOfEstablishedBigLedgerPeers` | integer | 10 | Target number of established big ledger peers |
| `TargetNumberOfKnownBigLedgerPeers` | integer | 15 | Target number of known big ledger peers |

While the node knows fewer root peers than `TargetNumberOfRootPeers`, it asks for
the missing ones among the relays of all registered pools (if `useLedgerAfterSlot`
lets it use ledger peers), as cardano-node does: a pool is picked by the square root
of its stake. Big ledger peers count as root peers. Connections to local roots
follow `hotValency` / `warmValency` of the topology instead.

Likewise the node asks for big ledger peers while it knows fewer than
`TargetNumberOfKnownBigLedgerPeers`, and forgets cold ones (never one that it is
connected to) while it knows more.

#### Genesis-mode sync targets

A second target set applies while the node is in Genesis-mode bulk sync. It is
parsed and validated unconditionally, but only takes effect when
`ConsensusMode` is `"GenesisMode"`.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `SyncTargetNumberOfActivePeers` | integer | 5 | Active peers during Genesis bulk sync |
| `SyncTargetNumberOfEstablishedPeers` | integer | 10 | Established peers during Genesis bulk sync |
| `SyncTargetNumberOfKnownPeers` | integer | 150 | Known peers during Genesis bulk sync |
| `SyncTargetNumberOfRootPeers` | integer | 0 | Root peers during Genesis bulk sync |
| `SyncTargetNumberOfActiveBigLedgerPeers` | integer | 30 | Active big ledger peers during Genesis bulk sync |
| `SyncTargetNumberOfEstablishedBigLedgerPeers` | integer | 40 | Established big ledger peers during Genesis bulk sync |
| `SyncTargetNumberOfKnownBigLedgerPeers` | integer | 100 | Known big ledger peers during Genesis bulk sync |
| `MinBigLedgerPeersForTrustedState` | integer | 5 | Pause sync if active big ledger peers drop below this |

#### Startup validation

Both target sets are checked at startup against the same predicates as Haskell's
`sanePeerSelectionTargets`, and a violation is a fatal startup error naming the
set (`[deadline]` or `[sync]`):

- `active <= established <= known`, and `root <= known`
- `activeBigLedger <= establishedBigLedger <= knownBigLedger`
- `active <= 100`, `established <= 1000`, `known <= 10000` (and the same three
  ceilings for the big-ledger-peer counts)

#### Churn

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `ChurnIntervalNormalSecs` | integer | 3300 | Governor churn interval while caught up (55 min, matching cardano-node) |
| `ChurnIntervalSyncSecs` | integer | 900 | Governor churn interval while syncing (15 min) |

### Ouroboros Genesis Tuning

`LowLevelGenesisOptions` mirrors cardano-node's object of the same name and is
only consulted when `ConsensusMode` is `"GenesisMode"`. Omit the whole object to get
the upstream defaults.

```json
"LowLevelGenesisOptions": {
  "EnableCSJ": true,
  "EnableLoEAndGDD": true,
  "EnableLoP": true,
  "BlockFetchGracePeriod": 10,
  "BucketCapacity": 100000,
  "BucketRate": 500,
  "CSJJumpSize": 4320,
  "GDDRateLimit": 1.0
}
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `EnableCSJ` | boolean | `true` | Enable ChainSync Jumping |
| `EnableLoEAndGDD` | boolean | `true` | Enable Limit on Eagerness + Genesis Density Disconnection |
| `EnableLoP` | boolean | `true` | Enable the Limit on Patience leaky bucket |
| `BlockFetchGracePeriod` | float | 10 | Seconds before rotating a starving bulk-sync peer |
| `BucketCapacity` | integer | 100000 | LoP bucket capacity, in tokens |
| `BucketRate` | integer | 500 | LoP bucket leak rate, in tokens/second |
| `CSJJumpSize` | integer | 4320 | CSJ jump size in slots (2 × 2160, the Byron forecast range) |
| `GDDRateLimit` | float | 1.0 | Minimum seconds between GDD evaluations |
| `SnapshotMinIntervalBulkSync` | float | 1800 | Dugite-specific (not a cardano-node key). Minimum wall-clock seconds between epoch-boundary ledger snapshots during bulk sync. Raising it cuts snapshot I/O; lowering it shrinks the rollback blast radius on an unexpected stop |

### Checkpoints

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `CheckpointsFile` | string | none | Path to a lightweight-checkpoints JSON file (`{"checkpoints":[{"blockNo":N,"hash":"<hex>"},...]}`), resolved relative to the config file's directory. A header whose block number is listed and whose hash differs is refused, in every era and in both consensus modes, and the peer that sent it is disconnected, as in cardano-node. The mainnet and preview configs ship cardano-node's file. An unreadable or malformed file, or a duplicate block number, is a fatal startup error |
| `CheckpointsFileHash` | string | none | Blake2b-256 hex of the checkpoints file bytes. A mismatch is a fatal startup error |

### Connection Management

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `AcceptedConnectionsLimit.hardLimit` | integer | 512 | Accept no new inbound connection while this many are open; new peers wait in the listen queue. As in cardano-node, a connection that this node has opened counts while the peer uses it too, and one that a peer has opened does not count while only this node uses it. When such a connection starts to count at the limit, another one is closed to make room: first, by chance, one that only its peer uses. So a peer this node dials can cost other peers their connections by starting and stopping to use the node; cardano-node has the same weakness |
| `AcceptedConnectionsLimit.softLimit` | integer | 384 | Start delaying new inbound connections when this many are open |
| `AcceptedConnectionsLimit.delay` | float | 5.0 | Maximum delay in seconds applied above the soft limit |
| `PerIpRateLimitN2n` | integer | 5 | dugite only. How many inbound connections one IPv4 address, or one IPv6 /64 network, may open within 60 seconds. The 4096 addresses that connected last are remembered. Local roots are exempt. `0` is no limit |
| `MaxInboundPerIp` | integer | 32 | dugite only. How many inbound connections one IPv4 address, or one IPv6 /64 network, may hold at the same time. Further ones are closed before the handshake. Local roots are exempt. `0` is no limit. Set this and `PerIpRateLimitN2n` to `0` if your peers reach the node through one address: source NAT, a proxy, a load balancer, NAT64 (all IPv4 peers then come from one /64). They would share these limits otherwise. In Kubernetes see [Limits per address](./kubernetes.md#limits-per-address) |
| `ProtocolIdleTimeout` | float | 5.0 | Seconds an inbound connection may go unused by its peer (no mini-protocol running) before it is closed |
| `TimeWaitTimeout` | float | 60.0 | Seconds a peer demoted to cold is not dialled again after its connection is closed, unless it dials us first |
| `TxSubmissionInitDelay` | float | 60.0 | Seconds the node waits, after a peer has opened TxSubmission2, before it asks that peer for its first transaction ids. The same key and default as cardano-node; it holds for every peer in every consensus mode. `0` is no wait |
| `MaxN2cConnections` | integer | 16 | Maximum concurrent N2C (Unix socket) connections |
| `BlockFetchMaxRange` | integer | max | Maximum blocks pulled by a single BlockFetch `MsgRequestRange`. Clamped to `[64, 2000]` at use; omitted means the 2000-block network cap. The `DUGITE_BLOCKFETCH_MAX_RANGE` env var overrides this field |
| `AllowNonPublicLedgerPeers` | bool | false | dugite only. Accept ledger and big ledger peers at non-public IPs (loopback, private, link-local, CGNAT), for devnets whose pools register private relays. Off by default as SSRF hardening; cardano-node has no such filter. A relay at the node's own address or on port 0 is refused either way. The node logs a warning at startup when it is on. Read at startup |

At startup the node compares its limit on open files with what these limits, the
peer targets and the metrics server can need, and raises the soft limit to the
hard limit if it is too low. If that is not enough, it accepts fewer inbound
connections than `AcceptedConnectionsLimit` says, but not fewer than 16, and logs
a warning with the numbers. cardano-node does not do this. A reload (SIGHUP) that
raises the peer targets is not compared again. See
[Too many open files](../reference/troubleshooting.md#too-many-open-files).

At the hard limit, any connection that only its peer uses can be the one that is closed
to make room, whoever the peer is. On a relay with 512 inbound connections, the one from
your own block producer is one of the equal candidates. Two things help:

- Let the relay dial the producer too, as a local root. A connection that both sides use
  is closed last.
- Keep the relay below its limit. `dugite_n2n_inbound_places` shows how many count.

When the connection of a local root is closed for this reason, the node logs a warning
with its address; for other peers it logs one line a minute. cardano-node has the same
exposure.

`AcceptedConnectionsLimit` also accepts the older long key names
(`acceptedConnectionsHardLimit`, `acceptedConnectionsSoftLimit`,
`acceptedConnectionsDelay`) as aliases.

As cardano-node does, the node refuses two forms of it at startup. In a flat
file an `AcceptedConnectionsLimit` object must give all three members; leave the
key out for the defaults. In an enveloped file members may be left out, but the
soft limit must not be above the hard limit, with the defaults standing in for
what is left out (so `HardLimit` alone must be at least 384). A flat file may
have its soft limit above the hard one, as with cardano-node; the node then
delays no connection and refuses at the hard limit.

The following two keys are **parsed for cardano-node config-file compatibility
but not currently enforced**. Setting them changes nothing; they are reserved so
that a cardano-node config drops in without a parse error.

| Field | Type | Default | Why it is inert |
|-------|------|---------|-----------------|
| `EgressPollInterval` | float | 0.0 | The governor runs on a fixed, tuned 2 s tick |
| `ChainSyncIdleTimeout` | float | none | Dugite randomises the timeout between Haskell's `minChainSyncTimeout` / `maxChainSyncTimeout` bounds; a fixed override would defeat that |

### Metrics, RPC, and Storage

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `MetricsPort` | integer | 12796 | Prometheus metrics port. `0` disables the server. Dugite's default is deliberately offset from cardano-node's 12798 so both can run on one host |
| `MetricsHost` | string | `127.0.0.1` | dugite only. Address the metrics server listens on. `0.0.0.0` lets other hosts connect. See [Who can reach it](./monitoring.md#who-can-reach-it). Read at startup |
| `TurnOnLogMetrics` | boolean | `true` | Master switch for the metrics endpoint, matching cardano-node. `false` disables the server regardless of `MetricsPort` |
| `Rpc` | object | none | UTxO RPC (gRPC) server block: `Enabled`, `ListenAddr`, `Port`, `MaxConcurrentStreams`, `MaxConnections`, `MaxConnectionsPerAddress`, `StreamBufferSize`, `ReflectionEnabled`, `WebEnabled`, `AlphaEnabled`, `Tls: {CertPath, KeyPath}`. See [UTxO RPC](./utxo-rpc.md) |
| `Storage` | object | none | Storage overrides layered on top of `--storage-profile` (index type, UTxO backend, LSM memtable/cache/bloom sizing) |

Effective metrics port, highest precedence first: `--no-metrics` → `0`;
`--metrics-port <PORT>`; `TurnOnLogMetrics: false` → `0`; `MetricsPort`;
otherwise `12796`. Note that an explicit `--metrics-port` wins even over
`TurnOnLogMetrics: false`.

Effective metrics address, highest precedence first: `--metrics-host`; the
environment variable `DUGITE_METRICS_HOST`; `MetricsHost`; the host in the
`PrometheusSimple` backend of cardano-node's `TraceOptions` (root namespace;
its port does not count); otherwise `127.0.0.1`.

### Tracing

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `MinSeverity` | string | `"Info"` | Minimum log severity, in cardano-node's syslog vocabulary: `Debug`, `Info`, `Notice`, `Warning`, `Error`, `Critical`, `Alert`, `Emergency`. Mapped onto `tracing` levels — `Notice` → `info`, and `Critical`/`Alert`/`Emergency` → `error`. Anything unrecognised falls back to `info` |
| `LogDirective` | string | none | `RUST_LOG`-style filter directive (e.g. `"info,dugite_network=trace"`). Applied at startup **and** on SIGHUP, and takes precedence over `MinSeverity` |
| `TraceOptions.TraceBlockFetchClient` | boolean | `false` | Trace block fetch client activity |
| `TraceOptions.TraceBlockFetchServer` | boolean | `false` | Trace block fetch server activity |
| `TraceOptions.TraceChainDb` | boolean | `false` | Trace ChainDB operations |
| `TraceOptions.TraceChainSyncClient` | boolean | `false` | Trace chain sync client activity |
| `TraceOptions.TraceChainSyncServer` | boolean | `false` | Trace chain sync server activity |
| `TraceOptions.TraceForge` | boolean | `false` | Trace block forging |
| `TraceOptions.TraceMempool` | boolean | `false` | Trace mempool activity |

## Log Level Control

Verbosity is resolved with this precedence, highest first:

1. `RUST_LOG` environment variable
2. `--log-level` CLI flag
3. `LogDirective` config field
4. `MinSeverity` config field

```bash
# Via CLI flag
dugite-node run --log-level debug ...

# Via environment variable (takes priority over --log-level)
RUST_LOG=info dugite-node run ...

# Debug only for specific crates
RUST_LOG=dugite_network=debug,dugite_consensus=debug dugite-node run ...
```

Because the config file is read after the tracing subscriber is constructed, the
config-file values are applied via a live filter reload immediately after
startup — but only when neither `RUST_LOG` nor `--log-level` is set, so an
explicit operator override is never clobbered by the file.

That guard applies at startup only. A later SIGHUP applies `LogDirective` /
`MinSeverity` unconditionally, so a reload *will* override a level you set on
the command line or in the environment.

Dugite supports multiple log output targets (stdout, file, journald) and file rotation. See [Logging](./logging.md) for full details on output configuration.

## Live Reload (SIGHUP)

Sending `SIGHUP` re-reads both the config file and the topology file. Changed
fields are partitioned into those that can be applied live and those that need a
restart; restart-required changes are logged as warnings and the reloadable ones
are still applied.

> **Warning:** on a node started with block-producer credentials, every `SIGHUP`
> also re-reads the credential files, and **starts forging** if they are in place,
> even with `StartAsNonProducingNode: true`. See
> [Standby Producers](./block-producer.md#standby-producers-switching-forging-with-sighup).
> On a `SIGHUP` during startup the topology is read at once and used when startup
> ends; config changes wait until then; forging is not reconfigured at all, so
> send the signal again once the node has started.

**Hot-reloadable:** all seven `TargetNumberOf*` deadline targets,
`ChurnIntervalNormalSecs`, `ChurnIntervalSyncSecs`, `LogDirective`,
`MinSeverity`.

**Block forging:** the credential files named on the command line are re-read,
which enables, disables or renews forging. See
[Standby Producers](./block-producer.md#standby-producers-switching-forging-with-sighup).

**Restart required:** `Network`, `NetworkMagic`, every genesis file path and
hash, `MetricsHost`, `MetricsPort`, `TurnOnLogMetrics`, `DiffusionMode`,
`ExperimentalHardForksEnabled`, `StartAsNonProducingNode`, `ConsensusMode` — plus everything set on the
command line (database and socket paths, listen address and port, KES/VRF/OpCert
paths).

```bash
kill -HUP $(pgrep -x dugite-node)
```

## Stopping the Node

Always stop the node with **SIGTERM** (or SIGINT / `Ctrl-C`), never `SIGKILL`.

```bash
kill -TERM $(pgrep -x dugite-node)     # correct
kill -9    $(pgrep -x dugite-node)     # do not do this
```

On SIGTERM the node demotes its peers, flushes storage, and writes a final
ledger snapshot. A hard kill skips all of that and risks damaging the active
ImmutableDB chunk's secondary index. Since v2.4.0 the node reconciles that
damage at open — verifying the tail chunk by CRC, truncating to the verified
prefix, and quarantining an index-less tail chunk as `.chunk.orphaned` — but
recovery still costs the un-flushed blocks, and damage below the tail chunk is a
hard `InconsistentChunk` error rather than something the node repairs.

A second SIGINT/SIGTERM during shutdown forces an immediate exit, matching
cardano-node's behaviour, so you never need `kill -9` to get out of a wedged
shutdown.

`ChainDB::open` takes an exclusive advisory `flock` on `<database-path>/lock`,
so a second process pointed at the same directory fails fast and names the pid
already holding it, instead of two nodes silently interleaving writes.

## Minimal Configuration

The smallest configuration names the five era genesis files; everything else
takes the defaults tabulated above, and the network magic comes from the Shelley
genesis. This is enough for mainnet and preprod; other networks also need the lines of
[Hard Forks at a Given Epoch](#hard-forks-at-a-given-epoch):

```json
{
  "ByronGenesisFile": "byron-genesis.json",
  "ShelleyGenesisFile": "shelley-genesis.json",
  "AlonzoGenesisFile": "alonzo-genesis.json",
  "ConwayGenesisFile": "conway-genesis.json",
  "DijkstraGenesisFile": "dijkstra-genesis.json"
}
```

## Enveloped configs

cardano-node reads its configuration through the `cardano-config` library,
and the network configs it publishes are an envelope:

```json
{
  "$schema": "https://raw.githubusercontent.com/IntersectMBO/cardano-config/v5/schemas/config.schema.json",
  "Version": 5,
  "MinNodeVersion": "12.0.0",
  "Configuration": {
    "Consensus": { "ConsensusMode": "GenesisMode" },
    "Protocol": {
      "ByronGenesisFile": "byron-genesis.json",
      "ByronGenesisHash": "…",
      "ShelleyGenesisFile": "shelley-genesis.json",
      "ShelleyGenesisHash": "…",
      "AlonzoGenesisFile": "alonzo-genesis.json",
      "AlonzoGenesisHash": "…",
      "ConwayGenesisFile": "conway-genesis.json",
      "ConwayGenesisHash": "…",
      "DijkstraGenesisFile": "dijkstra-genesis.json",
      "DijkstraGenesisHash": "…",
      "RequiresNetworkMagic": "RequiresMagic"
    },
    "Storage": { "LedgerDB": { … } },
    "HermodTracing": { … }
  }
}
```

Dugite picks the form the way cardano-node does: a document with a top-level
`Configuration` key is an envelope; anything else is the flat form. The
mainnet, preprod and preview envelopes of cardano-node 12.0 can be used unedited.

How the envelope maps onto the fields above:

| Envelope | Read as |
|----------|---------|
| `Configuration.Protocol.*` | the genesis files and hashes, `RequiresNetworkMagic`, `StartAsNonProducingNode`, `CheckpointsFile`/`CheckpointsFileHash` |
| `Configuration.Consensus.*` | `ConsensusMode`, `LowLevelGenesisOptions`, `PreparedForging` |
| `Configuration.Network.DeadlineTargetNumberOf*` | `TargetNumberOf*` |
| `Configuration.Network.*` (other keys) | `SyncTargetNumberOf*`, `MinBigLedgerPeersForTrustedState`, `DiffusionMode`, `PeerSharing`, `ProtocolIdleTimeout`, `TimeWaitTimeout`, `TxSubmissionInitDelay`, `EgressPollInterval`, `ChainSyncIdleTimeout`; `AcceptedConnectionsLimit` with `HardLimit`/`SoftLimit`/`Delay` |
| `Configuration.Testing.*` | `ExperimentalHardForksEnabled`, `Test<Era>HardForkAtEpoch` |
| `Configuration.Storage` | dugite's own `Storage` overrides may sit here beside `LedgerDB`, which dugite does not read |
| `Configuration.MinSeverity`, `LogDirective`, `MetricsHost`, `MetricsPort`, `TurnOnLogMetrics`, `Rpc`, `ChurnIntervalNormalSecs`, `ChurnIntervalSyncSecs`, `PerIpRateLimitN2n`, `MaxInboundPerIp`, `MaxN2cConnections`, `BlockFetchMaxRange`, `AllowNonPublicLedgerPeers` | dugite-only settings, read as in the flat form (cardano-node reports them as unrecognised and ignores them) |

Except for the `PrometheusSimple` host above, `HermodTracing`, `LocalConnections`, `Mempool` and `Storage.LedgerDB` configure
cardano-node subsystems dugite does not have, and are not read. `Network` and
`NetworkMagic` cannot be given in an envelope (`Network` is a section there): the
network identity comes from the genesis files alone. Other keys at the
`Configuration` level are logged as unrecognised and ignored, as cardano-node
does. Older formats are migrated in memory as cardano-config does it (a `Version` below 5 or
none, a Dijkstra genesis under `Testing`, `…Config` section names, pre-rename keys such as
`TargetNumberOfRootPeers`, keys left flat under `Configuration`), with a
warning. A flat key that its section also states is dropped, with a warning.

`Peras.PerasEnabled: true` is accepted with a warning: dugite does not diffuse Peras
votes.

An envelope is **refused** at startup, as cardano-node refuses it, when:

- `Version` is greater than 5, below 1, or not an integer;
- `MinNodeVersion` is present but not a string (its value is not compared with
  the node's version, by cardano-node or by dugite);
- a section (or its old `…Config` name) holds anything but an object, e.g. a path
  to a separate file;
- `Configuration.Protocol` lacks any of the five genesis files or the hash of any
  of them, or `RequiresNetworkMagic` is not `RequiresNoMagic`/`RequiresMagic`;
- `ConsensusMode` is not `PraosMode`/`GenesisMode`, or `LowLevelGenesisOptions`
  is given without `GenesisMode`, or `PreparedForging` is not a boolean;
- `Network.TxSubmissionLogic` is neither `"V1"` nor `{ "V2": { … } }`, or one of the two
  settings of `V2` is not 1 to 65535;
- `Leios.AnnouncementAgeLimits` does not have `Send` and `Receive`, neither negative and
  `Receive` the greater; or `Peras.PerasEnabled` is not a boolean.

The YAML form cardano-node also publishes (`mainnet-config.yaml`) is not read;
use the JSON one.

## Format Support

The parser picks its format from the file extension: `.json` is parsed as JSON,
`.yaml`/`.yml` is refused, and anything else is parsed as TOML. JSON and TOML go
through the same reader, so either can be flat or enveloped. A `--config` path
that does not exist is a startup error.

## Editing Configuration Interactively

`dugite-config` is a standalone TUI for browsing and editing these files with
per-field type validation, tuning hints, a diff view, and a save-and-SIGHUP live
reload. See [Configuration Editor (dugite-config)](./config-editor.md).
