# Kubernetes Deployment

Dugite ships a Helm chart at `charts/dugite-node/` for deploying to Kubernetes as either a **relay node** or a **block producer**. Container images are published on every tagged release as multi-arch (`linux/amd64`, `linux/arm64`) images at `ghcr.io/michaeljfazio/dugite`.

## Prerequisites

- Kubernetes 1.27+
- Helm 3.12+ (chart was tested against Helm 4.x)
- A `StorageClass` that supports `ReadWriteOnce` persistent volumes
- (Optional) [Prometheus Operator](https://github.com/prometheus-operator/prometheus-operator) for `ServiceMonitor` scraping

## Quick Start

The chart is published as an OCI artifact on every tagged release. Install directly from the registry:

```bash
helm install dugite-relay \
  oci://ghcr.io/michaeljfazio/charts/dugite-node \
  --version 0.9.3 \
  --set network.name=preprod
```

The chart version (`0.9.3`) and the node version it deploys (`appVersion
2.4.3`) move independently — check `charts/dugite-node/Chart.yaml` for the
current pair. Omit `--version` to take the latest published chart.

Or install from a local checkout:

```bash
helm install dugite-relay ./charts/dugite-node \
  --set network.name=preprod
```

The chart's default network is preview, so give the name. Preview entered the Dijkstra era on 28 December 2026, and this version of dugite cannot follow it.

This will:
1. Run a Mithril snapshot import (init container) with the Haskell ancillary state, so that the node does not have to replay the chain.
2. Start the node syncing with the preprod testnet.
3. Create a 100 GiB persistent volume for the chain database.
4. Expose Prometheus metrics on port 12796.

## Chart Reference

### Node role

The chart supports two deployment modes:

```yaml
# Relay node (default)
role: relay

# Block producer
role: producer
```

### Network selection

```yaml
network:
  name: preprod              # mainnet, preprod, or preview (the default)
  port: 3001                 # N2N port
  hostAddr: "0.0.0.0"
  diffusionMode: null        # null = node default (InitiatorAndResponder), also for producers
  peerSharing: null          # null = auto (on for relay, off for BP); set true/false to override
```

`network.magic` is derived automatically from `network.name`. Override only for private networks.

### Persistence

```yaml
persistence:
  enabled: true
  storageClass: ""           # blank = cluster default; "-" = no storageClassName
  size: 100Gi                # preview ~16 GiB, preprod ~50 GiB, mainnet: see below
  accessMode: ReadWriteOnce
  existingClaim: ""          # use an existing PVC
```

For mainnet, the chain alone is 223 GiB (December 2026, by the Mithril aggregator), and it grows. The UTxO store and the ledger snapshots come on top; their size on mainnet is not measured. A volume of 200 GiB is too small. Take at least the 300 GiB of the examples below, and watch how full it gets.

### Resources

```yaml
resources:
  requests:
    cpu: "1"
    memory: 3Gi
  limits:
    cpu: "4"
    memory: 16Gi
```

These are the chart's defaults. Soak-test RSS on preview is ~2.6 GiB.

For mainnet, raise `requests.memory` to at least 12 GiB, and `limits.memory` to 24–32 GiB for the
bulk sync. The commands for mainnet further down do not set them, so add for example
`--set resources.requests.memory=12Gi --set resources.limits.memory=24Gi`.

The 12 GiB are a measured peak of 10.24 GiB plus a margin, and not measured themselves. The peak is
that of the import of a Mithril ledger state with the start from it, without the chain's blocks and
the network. It happens in the node's container, at its first start, and not in the init container.
See [Memory](./mithril.md#memory). The limit, and the 8–10 GiB that this page named for mainnet's
steady state, are older than this release.

### Mithril import

```yaml
mithril:
  enabled: true              # import if there are no blocks on the volume yet
  includeAncillary: true     # download Haskell ledger state: no replay of the chain
```

The init container runs whenever the pod is created again: by an upgrade, a new configuration
or a drained node. It passes `--skip-if-present`, so with blocks on the volume it ends at once
and downloads nothing. If an import was interrupted while it replaced the database, the next
one does it again. With `mithril.enabled: false` in between, the node refuses to start on such
a volume. See [Skipping an import](./mithril.md#skipping-an-import).

If the import fails, Kubernetes starts the init container again by itself. As long as there are
no blocks on the volume, each attempt downloads the snapshot from the beginning. So look at the
log of the init container if the pod does not get past it. To stop the downloads, scale the
Deployment to 0, or set `mithril.enabled: false`: without blocks on the volume the node then
syncs from genesis. The files of an unfinished download stay in `mithril-tmp` and take up room
until you delete that folder or an import runs again.

If the pod restarts again and again and its log says that the ledger state of the Mithril import
`cannot be used`, the init container does not help: there are blocks on the volume, so it
imports nothing. If the reason in the log is a wrong checksum or a missing file, import again as
follows. If this version cannot read the files (another format), a new import gives the same
result: set `mithril.includeAncillary: false` as well, and the node replays the chain instead.

To import again on purpose, scale the Deployment to 0, delete the volume claim and run
`helm upgrade`. This deletes the database.

The option needs an image that has it. If you set `image.tag` to an older version, the init
container ends with an error and the node does not start: set `mithril.enabled: false` for it.

Set `mithril.includeAncillary: false` to fall back to chunk-by-chunk replay. Trust model is documented in [Mithril Ancillary](./mithril-ancillary.md).

The init container downloads to `mithril-tmp` on the volume of the database, so the files are
moved into place and not copied. The volume needs no room for a second copy of the chain. An
interrupted download stays there until the next import begins; the node ignores it. See
[Disk Space Requirements](./mithril.md#disk-space-requirements).

### Storage profile

```yaml
storageProfile: high-memory  # ultra-memory | high-memory (default) | low-memory | minimal
```

Match this to `resources.limits.memory`: `high-memory` ≈ 16 GiB, `low-memory` ≈ 8 GiB, `minimal` ≈ 4 GiB.

### Metrics and monitoring

```yaml
metrics:
  enabled: true
  port: 12796                # 12796 keeps dugite from colliding with cardano-node (12798)
  host: "0.0.0.0"            # the probes and Prometheus connect to the pod's address
  public: false              # publish it on a LoadBalancer or NodePort Service as well
  compat: false              # emit cardano_node_metrics_* aliases for legacy dashboards
  require: false             # treat metrics bind failure as fatal startup error
  serviceMonitor:
    enabled: false           # set true if running Prometheus Operator
    interval: 30s
    labels: {}
```

When `serviceMonitor.enabled` is true the chart creates a `ServiceMonitor` resource for automatic Prometheus scraping. Enable `compat: true` to keep existing cardano-node Grafana dashboards working unmodified.

Available metrics include `sync_progress_percent`, `blocks_applied_total`, `utxo_count`, `epoch_number`, `peers_connected`, and more. See [Monitoring](./monitoring.md) for the full list.

### UTxO RPC (gRPC) server — #672

```yaml
rpc:
  enabled: false             # set true to enable the v1beta UTxO RPC API
  port: 50051
  host: "127.0.0.1"          # set to 0.0.0.0 to expose via Service
  service: false             # expose RPC on the cluster Service (requires host: 0.0.0.0)
```

When `rpc.enabled` is true the deployment adds an `rpc` container port and the node starts the gRPC server. Setting `rpc.service: true` adds an `rpc` port to the Service and a NetworkPolicy rule (for the producer NetworkPolicy) allowing cross-pod gRPC access.

### Consensus mode (genesis sync) — #535

```yaml
consensusMode: ""            # "" = the config's ConsensusMode, GenesisMode on every network; "praos" or "genesis" overrides
```

The default Helm install runs **Genesis mode** (cardano-node 11.2.4's config for the network). `consensusMode` is passed via `--consensus-mode` when set and wins over the config; set `"praos"` to go back. Genesis mode is incomplete on main, so check the release notes before pointing a production node at it. The chart's topology is the release's too, with its peer snapshot mounted beside it, so a Genesis node has the big ledger peers it needs from the first start.

### Logging

```yaml
logging:
  minSeverity: null          # null = node default (Info); Debug | Info | Notice | Warning | Error | Critical
  rustLog: null              # tracing_subscriber EnvFilter directive (pod RUST_LOG defaults to "info")
  format: text               # text (human-readable) or json (structured for log shippers)
  noColor: true              # disable ANSI colors in container stdout
```

### Liveness threshold

```yaml
livenessThresholdSecs: 600   # /live returns 503 if no block applied in this window
```

This is passed via `--liveness-threshold-secs`. Set to 0 to make `/live` always return 200 (probes still pass even if the node has stalled).

### Topology

```yaml
topology:
  bootstrapPeers: null           # null = the release's value for network.name; false = none
  localRoots: null
  publicRoots: null
  useLedgerAfterSlot: null       # release: mainnet=200620811, preview=125712163, preprod=136598413
```

The base is cardano-node 11.2.4's topology for the network, with its `peer-snapshot.json` mounted beside it (the topology's `peerSnapshotFile` names it). A key you set replaces that key; the rest stays the release's. A producer behind your relays needs `bootstrapPeers: false` and its relays as `localRoots` with `trustable: true`, as [below](#producer--relay-architecture).

### Peer targets and governor tuning

Unset (the default), these are not written to the config and the node applies cardano-node
11.2.4's defaults for its role (a producer's root and known targets are 100/100, a relay's
60/150; established 30, active 20, big-ledger 15/10/5). Set one only when you have a measured
reason to change it; a value set here is written to `Configuration.Network` and wins.

```yaml
network:
  targetRootPeers: null
  targetActivePeers: null
  targetEstablishedPeers: null
  targetKnownPeers: null
  targetActiveBigLedgerPeers: null
  targetEstablishedBigLedgerPeers: null
  targetKnownBigLedgerPeers: null

peerGovernor: {}                    # node defaults: churn 3300 s normal / 900 s sync
```

The network ConfigMap is cardano-node 11.2.4's own config for the network (shipped in the
chart as `files/<network>-config.json`, Genesis mode included); only the values above, when
set, change it.

### Probes

```yaml
livenessProbe:
  httpGet: { path: /live, port: metrics }
  initialDelaySeconds: 120
  periodSeconds: 30
  failureThreshold: 5

readinessProbe:
  httpGet: { path: /health, port: metrics }
  initialDelaySeconds: 30
  periodSeconds: 10
  failureThreshold: 3
```

Both probes are automatically disabled when `metrics.enabled=false`, since
they target the metrics port. Liveness uses `/live` (forward progress —
restarts a wedged node) rather than `/ready` (sync progress), so a node that
is merely still syncing is never restart-looped. See
[Monitoring](./monitoring.md) for the endpoint semantics.

A long startup needs no `startupProbe`: `/live` answers from before the database is
opened and stays 200 while the node gets on with its work. `/health` returns 503
until the database is open.

### Stopping

```yaml
terminationGracePeriodSeconds: 300
```

A clean stop flushes the ChainDB and saves the ledger snapshot. If Kubernetes kills
the node before that, the next start may
[check every stored block](../reference/troubleshooting.md#stopping-the-node), and a
ledger replay loses up to 30 minutes of its work. So do not lower this.

### Security contexts

The chart runs as non-root with a read-only root filesystem by default:

```yaml
podSecurityContext:
  runAsNonRoot: true
  runAsUser: 65532
  runAsGroup: 65532
  fsGroup: 65532
  seccompProfile: { type: RuntimeDefault }

securityContext:
  allowPrivilegeEscalation: false
  readOnlyRootFilesystem: true
  capabilities: { drop: [ALL] }
```

`readOnlyRootFilesystem: true` is safe because the chart mounts writable
volumes at `/data/db`, `/ipc`, and `/tmp`.

### NetworkPolicy

```yaml
networkPolicy:
  enabled: true    # only takes effect when role=producer
  metricsFrom:     # who may connect to the metrics port
    - namespaceSelector: {}    # every pod in the cluster
```

Set to `false` if your cluster has no NetworkPolicy controller — otherwise
the policy is written but silently unenforced, which is worse than not
having it.

## Relay Node Deployment

A relay node connects to the Cardano network, syncs blocks, and serves them to connected peers and local clients.

### Minimal relay

```bash
helm install dugite-relay ./charts/dugite-node \
  --set network.name=mainnet \
  --set persistence.size=300Gi
```

### Relay with custom topology

```bash
helm install dugite-relay ./charts/dugite-node \
  --set network.name=mainnet \
  --set persistence.size=300Gi \
  -f relay-values.yaml
```

`relay-values.yaml`:

```yaml
topology:
  bootstrapPeers:
    - address: backbone.cardano.iog.io
      port: 3001
    - address: backbone.mainnet.cardanofoundation.org
      port: 3001
  localRoots:
    - accessPoints:
        - address: dugite-producer-dugite-node.default.svc.cluster.local
          port: 3001
      advertise: false
      trustable: true
      valency: 1
  publicRoots:
    - accessPoints:
        - address: backbone.cardano.iog.io
          port: 3001
        - address: backbone.mainnet.cardanofoundation.org
          port: 3001
      advertise: false
  useLedgerAfterSlot: 200620811
```

### Relay with Prometheus Operator

```bash
helm install dugite-relay ./charts/dugite-node \
  --set network.name=mainnet \
  --set metrics.serviceMonitor.enabled=true \
  --set metrics.serviceMonitor.labels.release=prometheus
```

Enable `metrics.compat=true` if your dashboards still reference `cardano_node_metrics_*` series.

## Block Producer Deployment

A block producer creates blocks when elected as slot leader. It requires KES, VRF, and operational certificate keys.

### Create keys Secret

```bash
kubectl create secret generic dugite-producer-keys \
  --from-file=kes.skey=kes.skey \
  --from-file=vrf.skey=vrf.skey \
  --from-file=node.cert=node.cert
```

### Deploy the producer

```bash
helm install dugite-producer ./charts/dugite-node \
  --set role=producer \
  --set network.name=mainnet \
  --set producer.existingSecret=dugite-producer-keys \
  --set persistence.size=300Gi \
  --set network.peerSharing=false
```

Leave `network.diffusionMode` at its default. Relays fetch blocks from the producer, and with `InitiatorOnly` they cannot. The NetworkPolicy below keeps other peers out. Each relay needs the producer in `topology.localRoots`; the notes that `helm install` prints show the entry.

### Producer security

When `role=producer`, the chart automatically creates a `NetworkPolicy` that:

- Restricts N2N ingress to pods labeled `app.kubernetes.io/component: relay` **in the same namespace** — the rule uses a bare `podSelector` with no `namespaceSelector`, so a relay deployed to a different namespace will be blocked.
- Allows metrics scraping from the sources in `networkPolicy.metricsFrom`, by default every pod in the cluster.
- Allows RPC, when `rpc.enabled` and `rpc.service` are both true, from any source: that rule names no `from`, so it does not keep out traffic from outside the cluster.
- Declares `policyTypes: [Ingress]` only, so egress stays unrestricted and the BP can reach its relay(s).

Set `networkPolicy.enabled=false` to skip it — for example on a cluster with no NetworkPolicy controller, where an unenforced policy gives false assurance.

Block producers should **never** be exposed directly to the internet.

### Metrics port exposure

The liveness and readiness probes use the metrics port. Keep it away from the
public network, and inside the cluster put it behind a NetworkPolicy that admits
only your Prometheus: a client that floods it with connections can make probes fail.
A lost probe or two does not restart the pod. With the chart's values the kubelet
restarts it after 5 failed liveness probes in a row, 30 seconds apart, and takes it
out of its Services after 3 failed readiness probes, 10 seconds apart. Do not lower
`failureThreshold` to 1.

- With `service.type` `LoadBalancer` or `NodePort`, to make a relay reachable, that
  Service carries the N2N port only. A second Service of type `ClusterIP`,
  `<name>-metrics`, carries the metrics port, and the `ServiceMonitor` finds it
  there. Set `metrics.public=true` to publish the metrics port as well, and then
  restrict it at the load balancer or firewall.
- The producer's NetworkPolicy admits the sources in `networkPolicy.metricsFrom`.
  To admit only the namespace of your Prometheus:

  ```yaml
  networkPolicy:
    metricsFrom:
      - namespaceSelector:
          matchLabels:
            kubernetes.io/metadata.name: monitoring
  ```

  An empty list (`[]`) admits nobody. The kubelet's probes always get through:
  Kubernetes does not apply a NetworkPolicy to traffic from the pod's own node.
- The chart makes no NetworkPolicy for a relay. To restrict its metrics port in
  the cluster, add a policy of your own. It must admit the N2N port too.

What to change when you upgrade from a chart before this:

| You have | Do |
|----------|----|
| Prometheus in the cluster that scrapes `<name>:12796`, and `service.type` `LoadBalancer` or `NodePort` | Scrape `<name>-metrics:12796`. Nothing with a `ServiceMonitor` |
| Prometheus outside of the cluster that scrapes a relay's public Service | `metrics.public=true` |
| Prometheus outside of the cluster, or with `hostNetwork`, that scrapes a producer | An `ipBlock` with its address in `networkPolicy.metricsFrom` |
| Anything else | Nothing |

### Limits per address

The node limits how many inbound connections one address holds (`MaxInboundPerIp`, 32) and
opens in a minute (`PerIpRateLimitN2n`, 5). A `LoadBalancer` or `NodePort` Service with
Kubernetes' default `externalTrafficPolicy: Cluster` hides the addresses of the peers, so
that all of them would share these limits. The chart therefore sets both to `0`, no limit,
for such a Service. With `service.externalTrafficPolicy=Local` the node sees the peers'
addresses and the limits stay; then only the cluster node on which the pod runs answers.
If peers come through a proxy or an ingress to a `ClusterIP` Service, set
`network.maxInboundPerIp=0` and `network.perIpRateLimitN2n=0` yourself.

### Producer + Relay architecture

A typical production deployment uses one or more relay nodes that shield the block producer:

```mermaid
graph LR
    Internet[Cardano Network] --> R1[Relay 1]
    Internet --> R2[Relay 2]
    R1 --> BP[Block Producer]
    R2 --> BP
    BP -. blocks .-> R1
    BP -. blocks .-> R2
```

Deploy both:

```bash
# Block producer
helm install dugite-producer ./charts/dugite-node \
  --set role=producer \
  --set network.name=mainnet \
  --set producer.existingSecret=dugite-producer-keys \
  -f producer-values.yaml

# Relay(s) pointing at the producer
helm install dugite-relay ./charts/dugite-node \
  --set role=relay \
  --set network.name=mainnet \
  -f relay-values.yaml
```

`producer-values.yaml`:

```yaml
network:
  peerSharing: false

topology:
  bootstrapPeers: false          # none; null would be the release's list
  localRoots:
    - accessPoints:
        - address: dugite-relay-dugite-node.default.svc.cluster.local
          port: 3001
      advertise: false
      trustable: true
      valency: 1
  publicRoots: []
  useLedgerAfterSlot: -1
```

## Verifying the Deployment

Pod status:

```bash
kubectl get pods -l app.kubernetes.io/name=dugite-node
```

Logs:

```bash
kubectl logs -f deploy/dugite-relay-dugite-node
```

Query the node tip via N2C (the IPC socket is shared with the pod):

```bash
kubectl exec deploy/dugite-relay-dugite-node -- \
  dugite-cli query tip \
  --testnet-magic 2 \
  --socket-path /ipc/node.sock
```

For mainnet, replace `--testnet-magic 2` with `--mainnet`.

Metrics:

```bash
kubectl port-forward svc/dugite-relay-dugite-node 12796:12796
curl -s http://localhost:12796/metrics | grep sync_progress
```

UTxO RPC (if `rpc.enabled=true`):

```bash
kubectl port-forward svc/dugite-relay-dugite-node 50051:50051
grpcurl -plaintext localhost:50051 list
```

## Configuration Reference

| Parameter | Default | Description |
|-----------|---------|-------------|
| `role` | `relay` | Node role: `relay` or `producer` |
| `image.repository` | `ghcr.io/michaeljfazio/dugite` | Container image |
| `image.tag` | Chart appVersion | Image tag |
| `replicaCount` | `1` | Keep at 1 — a node owns its ChainDB exclusively and does not scale horizontally |
| `socketPath` | `/ipc/node.sock` | N2C socket, shared with sidecars via the `/ipc` emptyDir |
| `network.name` | `preview` | Network: `mainnet`, `preview`, `preprod` |
| `network.magic` | `null` | Auto-derived from `network.name`; override only for private networks |
| `network.port` | `3001` | N2N port |
| `network.diffusionMode` | `null` | Node default `InitiatorAndResponder`, for relays and producers. `InitiatorOnly` is for a node that only follows the chain; relays cannot fetch blocks from it |
| `network.peerSharing` | `null` | `true`/`false` to override the relay/BP default |
| `network.maxInboundPerIp` / `network.perIpRateLimitN2n` | `null` | See [Limits per address](#limits-per-address) |
| `network.targetActivePeers` | `null` | Peer governor targets (null = cardano-node 11.2.4's defaults for the role) |
| `mithril.enabled` | `true` | Import a Mithril snapshot before the node starts, if there are no blocks on the volume yet: see [Mithril import](#mithril-import) |
| `mithril.includeAncillary` | `true` | Download Haskell ledger state, so that the node does not have to replay the chain |
| `ledger.replayLimit` | `null` | Max blocks to replay (`null` = unlimited) |
| `ledger.pipelineDepth` | `150` | ChainSync pipeline depth |
| `storageProfile` | `high-memory` | `ultra-memory` / `high-memory` / `low-memory` / `minimal` |
| `consensusMode` | `""` | Empty = the config's `ConsensusMode` (`GenesisMode` on every network); `"praos"` or `"genesis"` overrides |
| `livenessThresholdSecs` | `600` | `/live` returns 503 after this idle window |
| `experimentalHardForksEnabled` | `false` | Must stay `false`: `true` fails the render (the node refuses `ExperimentalHardForksEnabled` without a Dijkstra genesis, which the image does not ship) |
| `persistence.enabled` | `true` | Enable persistent storage |
| `persistence.size` | `100Gi` | Volume size |
| `persistence.storageClass` | `""` | Blank = cluster default |
| `persistence.accessMode` | `ReadWriteOnce` | |
| `persistence.existingClaim` | `""` | Use an existing PVC instead of creating one |
| `metrics.enabled` | `true` | Enable Prometheus metrics |
| `metrics.port` | `12796` | Metrics port (avoids cardano-node's 12798) |
| `metrics.host` | `0.0.0.0` | Address the metrics server listens on in the pod |
| `metrics.public` | `false` | Publish the metrics port on a `LoadBalancer` or `NodePort` Service as well |
| `metrics.compat` | `false` | Emit `cardano_node_metrics_*` aliases |
| `metrics.serviceMonitor.enabled` | `false` | Create a `ServiceMonitor` |
| `rpc.enabled` | `false` | Enable UTxO RPC (gRPC) server |
| `rpc.port` | `50051` | RPC port |
| `rpc.service` | `false` | Expose RPC on the cluster Service |
| `logging.format` | `text` | `text` or `json` |
| `logging.minSeverity` | `null` | `Debug` … `Critical` (null = node default, Info) |
| `logging.rustLog` | `null` | `EnvFilter` directive (pod RUST_LOG defaults to `info`) |
| `producer.existingSecret` | `""` | Secret with `kes.skey` / `vrf.skey` / `node.cert` |
| `producer.kesKey` / `vrfKey` / `operationalCertificate` | `""` | Inline key material (chart creates the Secret). Prefer `existingSecret`. |
| `networkPolicy.enabled` | `true` | Create the producer NetworkPolicy (`role=producer` only) |
| `networkPolicy.metricsFrom` | every pod in the cluster | Sources admitted to the producer's metrics port |
| `peerGovernor.churnIntervalNormalSecs` | unset (3300) | Churn interval in steady state |
| `peerGovernor.churnIntervalSyncSecs` | unset (900) | Churn interval while syncing |
| `service.type` | `ClusterIP` | |
| `service.externalTrafficPolicy` | `""` | For `LoadBalancer` and `NodePort`; empty = Kubernetes' default, `Cluster` |
| `serviceAccount.create` | `true` | |
| `resources.requests.cpu` | `1` | CPU request |
| `resources.requests.memory` | `3Gi` | Memory request |
| `resources.limits.cpu` | `4` | CPU limit |
| `resources.limits.memory` | `16Gi` | Memory limit |
