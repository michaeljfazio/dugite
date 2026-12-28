# Networks

Dugite can connect to any Cardano network. Each network is identified by a unique magic number used during the N2N handshake.

## Network Magic Values

| Network | Magic | Description |
|---------|-------|-------------|
| **Mainnet** | `764824073` | The production Cardano network |
| **Preprod** | `1` | Stable testnet that mirrors mainnet behavior. Start here |
| **Preview** | `2` | Fast-moving testnet for early feature testing |

Preview entered the Dijkstra era on 28 December 2026, and this version of dugite cannot follow it.

## Ready-Made Configs

The repository ships complete, self-contained config and topology files for all
three networks under `config/<network>/`, alongside the genesis files they
reference. They are the files cardano-node 11.2.4 ships (the `cardano-config`
envelope format, the topology and the peer snapshot), byte for byte, except for
the differences listed in `config/README.md`:

```
config/mainnet/{config,topology,peer-snapshot,byron-genesis,shelley-genesis,alonzo-genesis,conway-genesis}.json
config/preview/{...}
config/preprod/{...}
```

Paths inside them are relative, so they work in place:

```bash
just run-relay preprod        # or: just run-bp preprod

# equivalently
dugite-node run \
  --config config/preprod/config.json \
  --topology config/preprod/topology.json \
  --database-path ./db-preprod \
  --socket-path ./node.sock \
  --host-addr 0.0.0.0 --port 3001
```

The sections below show minimal hand-written equivalents if you would rather
build your own. Every config must name the four era genesis files (Byron,
Shelley, Alonzo, Conway): a config that does not is refused at startup, as
cardano-node refuses it. The network magic is not set in the config. It comes
from the Shelley genesis (`networkMagic`). Copy the genesis files from
`config/<network>/`, or from the Cardano Operations Book (see below), next to
your config, because relative paths are resolved against the config file's
directory.

## Connecting to Mainnet

Create a `config-mainnet.json`:

```json
{
  "ByronGenesisFile": "byron-genesis.json",
  "ShelleyGenesisFile": "shelley-genesis.json",
  "AlonzoGenesisFile": "alonzo-genesis.json",
  "ConwayGenesisFile": "conway-genesis.json"
}
```

Create a `topology-mainnet.json`:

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

Run the node:

```bash
dugite-node run \
  --config config-mainnet.json \
  --topology topology-mainnet.json \
  --database-path ./db-mainnet \
  --socket-path ./node-mainnet.sock \
  --host-addr 0.0.0.0 \
  --port 3001
```

> **Tip:** For a faster initial mainnet sync, consider using [Mithril snapshot import](./mithril.md) first.

> **Note:** The genesis files must be mainnet's: `config/mainnet/` has them. The
> node takes its network magic, epoch lengths and initial protocol parameters
> from them.

## Connecting to Preview Testnet

> **Note:** Preview entered the Dijkstra era (protocol version 12) on 28 December 2026.
> This version of dugite cannot follow it, with any setting: a node syncs up to that
> point and no further, and a Mithril import of preview is refused. Use preprod.

Create a `config-preview.json`. The shipped `config/preview/config.json` is
cardano-node 11.2.4's, which leaves `ExperimentalHardForksEnabled` off: the node
signals `ProtVer 11 0` and accepts on-chain protocol versions up to 11. Setting
`ExperimentalHardForksEnabled: true` makes it signal `ProtVer 12 0` and accept
versions up to 12:

```json
{
  "ByronGenesisFile": "byron-genesis.json",
  "ShelleyGenesisFile": "shelley-genesis.json",
  "AlonzoGenesisFile": "alonzo-genesis.json",
  "ConwayGenesisFile": "conway-genesis.json",
  "ExperimentalHardForksEnabled": true,
  "TestShelleyHardForkAtEpoch": 0,
  "TestAllegraHardForkAtEpoch": 0,
  "TestMaryHardForkAtEpoch": 0,
  "TestAlonzoHardForkAtEpoch": 0
}
```

Preview has no Byron era: its chain starts in Alonzo, which the last four lines say. They
are cardano-node's, and the node does not take preview's first block without them.

Create a `topology-preview.json`:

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

Run the node:

```bash
dugite-node run \
  --config config-preview.json \
  --topology topology-preview.json \
  --database-path ./db-preview \
  --socket-path ./node-preview.sock \
  --host-addr 0.0.0.0 \
  --port 3001
```

## Connecting to Preprod Testnet

Create a `config-preprod.json`:

```json
{
  "ByronGenesisFile": "byron-genesis.json",
  "ShelleyGenesisFile": "shelley-genesis.json",
  "AlonzoGenesisFile": "alonzo-genesis.json",
  "ConwayGenesisFile": "conway-genesis.json"
}
```

Create a `topology-preprod.json`:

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

Run the node:

```bash
dugite-node run \
  --config config-preprod.json \
  --topology topology-preprod.json \
  --database-path ./db-preprod \
  --socket-path ./node-preprod.sock \
  --host-addr 0.0.0.0 \
  --port 3001
```

## Official Configuration Files

Official configuration and topology files for each network are maintained in the Cardano Operations Book:

- **Preview:** [book.world.dev.cardano.org/environments/preview/](https://book.world.dev.cardano.org/environments/preview/)
- **Preprod:** [book.world.dev.cardano.org/environments/preprod/](https://book.world.dev.cardano.org/environments/preprod/)
- **Mainnet:** [book.world.dev.cardano.org/environments/mainnet/](https://book.world.dev.cardano.org/environments/mainnet/)

These include the full genesis files (Byron, Shelley, Alonzo, Conway) required for complete protocol parameter initialization.

## Using the CLI with Different Networks

A command that talks to a node needs the node's network: `--mainnet`, `--testnet-magic`, or the environment variable `CARDANO_NODE_NETWORK_ID` (`mainnet` or a magic number):

```bash
# Preview
dugite-cli query tip --socket-path ./node-preview.sock --testnet-magic 2

# Preprod
dugite-cli query tip --socket-path ./node-preprod.sock --testnet-magic 1

# Mainnet
dugite-cli query tip --socket-path ./node-mainnet.sock --mainnet
```

## Multiple Nodes

You can run multiple Dugite instances on the same machine, but every one of the
four per-node resources has to be distinct: the N2N port, the N2C socket path,
the database directory, and the Prometheus metrics port.

```bash
# Preview on port 3001
dugite-node run --port 3001 --database-path ./db-preview \
  --socket-path ./preview.sock --metrics-port 12796 ...

# Preprod on port 3002
dugite-node run --port 3002 --database-path ./db-preprod \
  --socket-path ./preprod.sock --metrics-port 12799 ...
```

The metrics port is the one that is easy to miss, because it does not appear on
the command line unless you put it there. Dugite's default is **12796**
(deliberately offset from cardano-node's 12798 so the two can coexist), so two
Dugite nodes started without `--metrics-port` or a `MetricsPort` config field
will collide on it. The shipped configs pre-assign distinct ports: mainnet 12800
and preprod 12799 through a `MetricsPort` key, preview 12796 by default.

By default a metrics bind failure is logged and the node keeps running. Pass
`--require-metrics` to make it a fatal startup error instead, which is what you
want under a supervisor.

Each database directory is protected by an exclusive `flock` on `<db>/lock`, so
pointing two nodes at the same `--database-path` fails fast and names the pid
already holding it rather than corrupting the database.
