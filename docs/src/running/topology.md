# Topology

The topology file defines the peers that the node connects to. Dugite supports the full cardano-node 10.x+ P2P topology format.

## Topology File Format

```json
{
  "bootstrapPeers": [
    { "address": "backbone.cardano.iog.io", "port": 3001 },
    { "address": "backbone.mainnet.cardanofoundation.org", "port": 3001 }
  ],
  "localRoots": [
    {
      "accessPoints": [
        { "address": "192.168.1.100", "port": 3001 }
      ],
      "advertise": false,
      "hotValency": 1,
      "warmValency": 2,
      "trustable": true
    }
  ],
  "publicRoots": [
    {
      "accessPoints": [
        { "address": "relays-new.cardano-mainnet.iohk.io", "port": 3001 }
      ],
      "advertise": false
    }
  ],
  "useLedgerAfterSlot": 0,
  "peerSnapshotFile": "peer-snapshot.json"
}
```

## Peer Categories

### Bootstrap Peers

Trusted peers from founding organizations, used during initial sync. These are the first peers the node contacts when starting.

```json
"bootstrapPeers": [
  { "address": "backbone.cardano.iog.io", "port": 3001 }
]
```

Bootstrap peers are unconditionally `trustable` — there is no per-entry flag.
They are what satisfies the Honest-Availability-Assumption closure while the
node is syncing. A node with no bootstrap peers, no ledger peers
(`useLedgerAfterSlot` negative) and peer sharing off — a block producer's
usual setup — satisfies it through its `trustable` local roots instead: every
outbound peer it has established must be one (see
[Genesis support](../architecture/genesis-support.md)).

Set to `null` (or leave the field out) to disable bootstrap peers:

```json
"bootstrapPeers": null
```

An empty array is not the same as `null`: as in cardano-node, it is only
accepted with at least one `trustable` local root, and in Praos mode it still
counts as "using bootstrap peers" when the node uses ledger peers or peer
sharing, and then no peer can satisfy the bootstrap requirement of having a
bootstrap peer active.

**In Genesis mode `bootstrapPeers` is ignored**, as cardano-node ignores it:
any list, empty or not, is treated as `null` (after the check above), and the
node logs cardano-node's "not compatible with Genesis syncing mode" warning.
The bootstrap peers are not dialed and not trusted. A Genesis-mode relay
therefore syncs from big-ledger peers and needs the minimum number of them
active before it leaves `PreSyncing`: give it ledger peers
(`useLedgerAfterSlot` ≥ 0) and a recent `peerSnapshotFile`. A Genesis-mode
block producer with no ledger peers and peer sharing off needs neither; its
`trustable` local roots satisfy it.

### Local Roots

Peers the node should always maintain connections with. Typically used for:
- Your block producer (if running a relay)
- Peer arrangements with other stake pool operators
- Trusted relay nodes you operate

```json
"localRoots": [
  {
    "accessPoints": [
      { "address": "192.168.1.100", "port": 3001 }
    ],
    "advertise": true,
    "hotValency": 2,
    "warmValency": 3,
    "trustable": true,
    "behindFirewall": false,
    "diffusionMode": "InitiatorAndResponder"
  }
]
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `accessPoints` | array | required | List of `{address, port}` entries |
| `advertise` | boolean | `false` | Whether to share these peers via peer sharing protocol. If `false`, no peer at the same IP address is shared, whatever its port, except one that another group advertises at exactly its address |
| `valency` | integer | 1 | *Deprecated.* Target number of active connections. Use `hotValency` instead |
| `hotValency` | integer | `valency` | Target number of hot (actively syncing) peers. Takes precedence over `valency` when both are set |
| `warmValency` | integer | `hotValency + 1` | Target number of warm (connected, not syncing) peers |
| `trustable` | boolean | `false` | Whether these peers are trusted for sync. With bootstrap peers in use, a syncing node keeps only bootstrap peers and trustable local roots (cardano-node's sensitive state; see [Genesis support](../architecture/genesis-support.md) for when dugite applies it). Only `trustable` local roots count towards the Genesis Honest-Availability-Assumption; a local root without it does not. Also accepted as `trust_able` |
| `behindFirewall` | boolean | `false` | If `true`, the node never dials these peers and uses the connections they open; see [Local roots behind a firewall](#local-roots-behind-a-firewall) |
| `diffusionMode` | string | `"InitiatorAndResponder"` | Per-group diffusion mode. `"InitiatorOnly"` for unidirectional connections |

Over an `InitiatorOnly` connection these peers cannot fetch blocks from this node. A block
producer must not set it for its relays.

Dugite's peer governor drives root-peer connectivity from these per-group
valencies, not from the aggregate `TargetNumberOfRootPeers` config field — so
`hotValency` / `warmValency` are the levers that actually change behaviour here.

#### Local roots behind a firewall

The node never dials a peer in a group with `behindFirewall: true`. It tries at intervals
to use the connection which that peer has opened. If there is none, the next try comes
after 5 s, then 10 s, and so on up to 160 s, as after a failed dial; cardano-node does the
same.

So after a restart of a relay, or a lost connection, a block producer behind a firewall may
be connected for up to 160 s before the relay uses its connection. The producer gets the
relay's blocks in that time, but its own blocks reach the relay only afterwards. Restart
relays one at a time and not shortly before a scheduled block. If the relay can reach the
producer, leave `behindFirewall` at `false`.

The peer has to connect from the address and port that the group lists; see the next section.

#### Producers behind NAT

A relay knows its block producer by address and port. A dugite or cardano-node producer
connects from the port it listens on, but NAT can change the address and the port. A
producer that arrives from any other address or port than the topology lists is a stranger
to the relay, as in cardano-node: the relay takes its blocks after 15 minutes at the
earliest, and never if peer sharing is off on the relay. Use one of these:

- Let the relay dial the producer: list an address and port at which the relay reaches it,
  if need be with a forwarded port, and leave `behindFirewall` at `false`.
- List the producer's address and port as the relay sees them. That works only if the NAT
  gives the producer the same port each time. At log level Debug the relay writes `N2N
  inbound connection accepted` with the address of each connection.

The producer needs `DiffusionMode` `InitiatorAndResponder` for both: a relay cannot take
blocks over a connection that a node with `InitiatorOnly` has opened.

### Public Roots

Publicly known nodes (e.g., IOG relays) serving as fallback peers before the node has synced to the `useLedgerAfterSlot` threshold.

```json
"publicRoots": [
  {
    "accessPoints": [
      { "address": "relays-new.cardano-mainnet.iohk.io", "port": 3001 }
    ],
    "advertise": false
  }
]
```

### Ledger-Based Peer Discovery

After the node syncs past the `useLedgerAfterSlot` slot, it discovers peers from stake pool registrations in the ledger state. This provides decentralized peer discovery without relying on centralized relay lists.

```json
"useLedgerAfterSlot": 177724800
```

Set to a negative value or omit to disable ledger peer discovery. `0` enables it
immediately. The shipped topologies are cardano-node 11.2.4's, and use the slot
that release uses for each network (mainnet 200620811, preview 125712163,
preprod 136598413): until the ledger reaches it, big ledger peers come from the
peer snapshot, not from a ledger state old enough to list pools that have since
retired.

### Peer Snapshot File

Optional path to a big ledger peer snapshot in cardano-node's format, as
`cardano-cli query ledger-peer-snapshot` writes it (`NodeToClientVersion` 23, a
`Point`, the `NetworkMagic`, and `bigLedgerPools` with `accumulatedStake`,
`relativeStake` and `relays`):

```json
"peerSnapshotFile": "peer-snapshot.json"
```

The path is resolved relative to the **topology file's** directory (matching
cardano-node), not the config file's. The snapshot is read only when ledger
peers are on (`useLedgerAfterSlot` 0 or more). Big ledger peers then come from
it while its slot is at or past the node's immutable tip, and from the ledger
after that.

At startup the node checks the snapshot as cardano-node 11.2.4 does, and
**refuses to start** when:

- the snapshot is at the genesis point (`"Point": "origin"`);
- its `NetworkMagic` is not the node's;
- its slot is older than `useLedgerAfterSlot`;
- it cannot be read or parsed, in Genesis mode. In Praos mode an unreadable
  snapshot is logged and ignored.

The legacy flat array of `{addr, port}` objects is no longer accepted: take the
snapshot cardano-node ships for the network, or write one with
`cardano-cli query ledger-peer-snapshot`.

The snapshot is read only when ledger peers are enabled (`useLedgerAfterSlot`
≥ 0), as in cardano-node. With ledger peers off (negative, `null` or absent)
the file is ignored and the node has no big ledger peers at all. In Praos
mode the node logs cardano-node's "Peer snapshot file specified but topology
disables ledger peers - ignoring file" warning, and a block producer, in
either mode, logs that both are disabled in line with recommended BP
operation.

### What the node refuses

As in cardano-node 11.2.4, the node does not start if:

- the topology file does not exist or cannot be read;
- `localRoots` or `publicRoots` is missing. Either may be an empty list;
- `bootstrapPeers` is an empty list and no `trustable` local root group has an
  access point.

On SIGHUP the same errors are logged and the topology in force stays.

The pre-P2P format (a list named `Producers` or `producers`) is no longer read. A
file with only that list is refused. Next to `localRoots` and `publicRoots` it is
ignored: the node does not connect to those peers, and logs a warning at startup
and on SIGHUP. Move them to `localRoots`, as shown in
[Upgrading](../reference/upgrading.md).

## Example Topologies

These are the topology files shipped in the repository under
`config/<network>/topology.json`. They are cardano-node 11.2.4's own files, byte for byte
(`config/cardano-node-release.manifest` pins them).

### Preview Testnet Relay

```json
{
  "bootstrapPeers": [
    { "address": "preview-node.play.dev.cardano.org", "port": 3001 }
  ],
  "localRoots": [
    { "accessPoints": [], "advertise": false, "trustable": false, "valency": 1 }
  ],
  "peerSnapshotFile": "peer-snapshot.json",
  "publicRoots": [
    { "accessPoints": [], "advertise": false }
  ],
  "useLedgerAfterSlot": 125712163
}
```

### Preprod Testnet Relay

```json
{
  "bootstrapPeers": [
    { "address": "preprod-node.play.dev.cardano.org", "port": 3001 }
  ],
  "localRoots": [
    { "accessPoints": [], "advertise": false, "trustable": false, "valency": 1 }
  ],
  "peerSnapshotFile": "peer-snapshot.json",
  "publicRoots": [
    { "accessPoints": [], "advertise": false }
  ],
  "useLedgerAfterSlot": 136598413
}
```

### Mainnet Relay

```json
{
  "bootstrapPeers": [
    { "address": "backbone.cardano.iog.io", "port": 3001 },
    { "address": "backbone.mainnet.cardanofoundation.org", "port": 3001 }
  ],
  "localRoots": [
    { "accessPoints": [], "advertise": false, "trustable": false, "valency": 1 }
  ],
  "peerSnapshotFile": "peer-snapshot.json",
  "publicRoots": [
    { "accessPoints": [], "advertise": false }
  ],
  "useLedgerAfterSlot": 200620811
}
```

### Relay with Block Producer

A relay node that maintains a connection to your block producer:

```json
{
  "bootstrapPeers": [
    { "address": "backbone.cardano.iog.io", "port": 3001 },
    { "address": "backbone.mainnet.cardanofoundation.org", "port": 3001 }
  ],
  "localRoots": [
    {
      "accessPoints": [
        { "address": "10.0.0.10", "port": 3001 }
      ],
      "advertise": false,
      "hotValency": 1,
      "warmValency": 2,
      "trustable": true,
      "behindFirewall": true
    }
  ],
  "publicRoots": [
    { "accessPoints": [], "advertise": false }
  ],
  "useLedgerAfterSlot": 177724800
}
```

## DNS SRV Resolution

When a hostname is specified in any `accessPoints` entry, Dugite queries DNS for SRV records at `_cardano._tcp.<host>` before falling back to A/AAAA lookup — matching the behaviour of the Haskell cardano-node. SRV records carry port, priority, and weight fields (RFC 2782); Dugite honours priority ordering and performs a weighted shuffle within equal-priority groups.

If no SRV records exist (NXDOMAIN or empty answer), Dugite falls back to a direct A/AAAA lookup using the port specified in the topology entry.

IPv4 and IPv6 addresses are both accepted; Dugite resolves A and AAAA records concurrently.

## SIGHUP Topology Reload

Dugite supports live topology reloading. Send a `SIGHUP` signal to the running node process, and it will re-read the topology file and update the peer manager with the new configuration:

```bash
kill -HUP $(pgrep -x dugite-node)
```

This allows you to add or remove peers without restarting the node.

As in cardano-node, the local roots of the reloaded file replace the ones in use: the
groups, their members, `hotValency`, `warmValency`, `trustable` and `advertise`. A peer
that is no longer a local root stays known. If it is hot, it is demoted to warm, to make
room for the new ones; its connection is not closed for that.

> **Warning: a `SIGHUP` for a topology change also starts a standby producer
> forging if its credential files are in place.** Keep them elsewhere until it
> should forge.

On a node started with block-producer credentials, `SIGHUP` also re-reads those
files and starts or stops forging accordingly: see
[Standby Producers](./block-producer.md#standby-producers-switching-forging-with-sighup).

The reload also rereads `useLedgerAfterSlot` and the peer snapshot named by
`peerSnapshotFile`, with the startup checks, as cardano-node does. On a reload
none of them stops the node: an unreadable file, a genesis point or another
network's snapshot leaves the node without a snapshot, and a snapshot older
than `useLedgerAfterSlot` is refused while the one in use stays. If the
topology file cannot be read, the snapshot is reread from the previous one's
settings. On a `SIGHUP` during startup, every snapshot the startup checks refuse
leaves the one in use.

The same signal also re-reads the node **config** file. Peer targets, churn
intervals, and log verbosity are applied live; everything else is logged as
needing a restart. See [Live Reload](./configuration.md#live-reload-sighup).

If you use `dugite-config edit`, `Ctrl+R` saves and sends this signal for you.
