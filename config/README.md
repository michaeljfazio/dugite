# config/

Network configurations, monitoring assets, and reusable example fragments
consumed by `dugite-node`, `cardano-node`, the Docker image, and the Helm
chart.

## Layout

| Path | Purpose |
|------|---------|
| `mainnet/` | Cardano mainnet config, topology, peer snapshot, and four genesis files. |
| `preview/` | Cardano preview testnet config, topology, peer snapshot, and genesis files. |
| `preprod/` | Cardano preprod testnet config, topology, peer snapshot, and genesis files. |
| `bp-pair/` | Sandstone preview soak rig — paired dugite-BP + dugite-relay + Haskell-relay configs. References `preview/` genesis via `../preview/`. |
| `monitoring/` | Grafana dashboard JSON, Prometheus scrape + alert rules. Consumed by `scripts/monitoring/start.sh`. |
| `examples/` | Reusable example payloads (e.g. `pool-metadata.json`). |

## Provenance: cardano-node 11.2.4

`config.json`, `topology.json`, `peer-snapshot.json` and the four genesis files of
`mainnet/`, `preview/` and `preprod/` are the files cardano-node 11.2.4
(git rev `206291115de9cc2c6661827e60748468062f421b`) ships under
`share/<network>/`. `cardano-node-release.manifest` pins each by sha256, and
`crates/dugite-node/tests/shipped_network_files.rs` (plain `cargo test`) fails
when one drifts. `config.json` is cardano-node's `cardano-config` envelope.

`topology.json` and `peer-snapshot.json` are the release's, byte for byte. Each
`config.json` is too, except for:

| File | Difference from the release | Why |
|------|-----------------------------|-----|
| `mainnet/config.json` | `Protocol.CheckpointsFile` and `CheckpointsFileHash` removed | dugite does not ship the release's `checkpoints.json`, and a config naming a missing file is refused at startup |
| `preview/config.json` | same | same |
| `mainnet/config.json` | `Configuration.MetricsPort: 12800` added | dugite reads it (`resolve_metrics_port`); cardano-node ignores it. A port per network, so nodes on two networks do not collide on the built-in 12796 |
| `preprod/config.json` | `Configuration.MetricsPort: 12799` added | same |

`preview/cn-*.json` and `preprod/cn-*.json` are the same release files, for running
cardano-node itself (the cross-validation scripts); `preprod/cn-preprod-oracle-config.json`
is `config.json` with the Prometheus port moved to 12799. `mainnet/config-csj.json` and
`bp-pair/` are dugite's own and are not part of the manifest.

To move to a new release, see the header of `scripts/dev/regen-network-manifest.py`.

Each network directory contains a stable `config.json` + `topology.json` pair
plus four era genesis files (`byron-`, `shelley-`, `alonzo-`, `conway-`). The
config files reference the genesis files using **relative paths** so the
network directories are self-contained — move or symlink the whole network
folder and it keeps working.

## Common entry points

- Run a relay on preview: `just run-relay preview` or
  `./scripts/run/relay-preview.sh`
- Run a BP on mainnet: `just run-bp mainnet` or `./scripts/run/bp-mainnet.sh`
- Start monitoring (Prometheus + Grafana, Docker): `just monitor-start`
- 6h soak on preview Sandstone pair: `just soak-6h`

The Docker image bundles `config/` at `/opt/dugite/config/` and defaults to
running with `config/preview/config.json` + `config/preview/topology.json`.
The Helm chart's `configmap-network.yaml` references the per-network genesis
files at `/opt/dugite/config/{network}/{era}-genesis.json`.
