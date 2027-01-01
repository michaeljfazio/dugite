# Monitoring

Dugite provides two complementary monitoring tools: a terminal dashboard (`dugite-monitor`) for quick at-a-glance status, and a Prometheus-compatible metrics endpoint for production alerting and dashboards.

## Terminal Dashboard (dugite-monitor)

`dugite-monitor` is a standalone binary that renders a real-time status dashboard in the terminal by polling the node's Prometheus endpoint. It requires no external infrastructure and works over SSH.

![dugite-monitor TUI walkthrough](../assets/dugite-monitor.gif)

```bash
# Auto-discover a running dugite-node and attach
dugite-monitor

# Monitor a specific endpoint (skips discovery)
dugite-monitor --metrics-url http://192.168.1.100:12796/metrics

# Pin the epoch length instead of auto-detecting it from dugite_network_magic
dugite-monitor --network-magic 2

# Show disk usage for the node's database volume in the Resources panel
dugite-monitor --db-path ./db-preview
```

When `--metrics-url` is omitted, `dugite-monitor` enumerates running `dugite-node` processes (via `sysinfo` + `netstat2`) and probes their `/metrics` endpoints. One node found: it attaches silently. Multiple: a selection dialog appears. None: it falls back to `http://localhost:12798/metrics`.

> **Careful:** that fallback (12798) is *not* the node's default metrics port (12796 — see [Which port?](#which-port) below). The fallback only matters when discovery finds nothing, in which case there is usually no node to monitor anyway. If the monitor reports no data, pass `--metrics-url` explicitly with the port your config actually pins.

The dashboard displays five panels:

- **Node** — role, network, version, era, uptime
- **Chain** — epoch progress bar, block/slot/tip metrics, density, forks, tx counts
- **Connections** — P2P state, inbound/outbound, cold/warm/hot, uni/bi/duplex counts
- **Resources** — CPU %, live memory, RSS memory (plus disk when `--db-path` is set)
- **Peers** — RTT bands (0-50 ms, 50-100 ms, 100-200 ms, 200 ms+), min/avg/max RTT

Metrics are polled once per second. The interval is a compile-time constant — there is no flag to change it.

| Key | Action |
|-----|--------|
| `q` / `Esc` | Quit |
| `t` | Cycle theme |
| `r` | Force-refresh metrics |
| `s` | Switch to a different node |
| `h` / `?` | Toggle help overlay |

---

## Prometheus Metrics Endpoint

Dugite exposes a Prometheus-compatible metrics endpoint for monitoring node health and sync progress.

## Metrics Endpoint

The metrics server responds to any unrecognised HTTP path with Prometheus exposition format metrics:

```
http://localhost:12796/metrics
```

### Which port?

The built-in fallback is **12796**, deliberately offset from cardano-node's 12798 so a dugite node and a Haskell node can co-exist on one host. The shipped mainnet and preprod configs pin a port explicitly (a `MetricsPort` key under `Configuration`, which dugite reads and cardano-node ignores), so that nodes on two networks do not collide; preview takes the built-in fallback:

| Config | `MetricsPort` |
|--------|---------------|
| `config/preview/config.json` | *(field absent)* 12796 |
| `config/preprod/config.json` | 12799 |
| `config/mainnet/config.json` | 12800 |
| *(field absent)* | 12796 |

Resolution order, highest priority first:

1. `--no-metrics` → server disabled.
2. `--metrics-port <PORT>` → explicit operator override (wins even over `TurnOnLogMetrics=false`).
3. `TurnOnLogMetrics: false` in the config JSON → server disabled (master off-switch, matching cardano-node).
4. `MetricsPort` in the config JSON.
5. Built-in default 12796.

Pass `--require-metrics` to make a bind failure a fatal startup error instead of a logged warning.

### Who can reach it

The server has no authentication. By default it listens on `127.0.0.1`, as
cardano-node's does, so only programs on the same host can connect. Set another
address if Prometheus or a health probe runs elsewhere:

| Where the node runs | What to set |
|---------------------|-------------|
| Directly on a host, scraped from the same host | nothing |
| Directly on a host, scraped from another one, or from a container on it | `--metrics-host 0.0.0.0`, or the address of one interface |
| The container image | nothing: it sets `DUGITE_METRICS_HOST=0.0.0.0`, and only a port you publish with `-p` is reachable. With `--network host` set it to `127.0.0.1` |
| The Helm chart | nothing: it sets `metrics.host` to `0.0.0.0` for the probes. See [Metrics port exposure](./kubernetes.md#metrics-port-exposure) |

Resolution order, highest priority first:

1. `--metrics-host <ADDRESS>`
2. The environment variable `DUGITE_METRICS_HOST`
3. `MetricsHost` in the config JSON
4. The host in the `PrometheusSimple [suffix] <host> <port>` backend of the config
   JSON (`127.0.0.1` in the shipped configs). The port there is cardano-node's and
   does not count.
5. `127.0.0.1`

The address in force is in the startup log, in the line `Metrics`. After an upgrade
from v2.8.0 or earlier, where the server listened on all interfaces, a scrape from
another host fails with "connection refused" until this is set.

**Keep the port away from the public network.** With another address than
`127.0.0.1`, let a firewall admit only your monitoring hosts.

What a client can take from the node is limited:

| Limit | Value |
|-------|-------|
| Open connections | 16, of which 5 from one address |
| Time to send the request | 5 seconds |
| Time to take the response | 10 seconds |
| Size of the request with its headers | 8 KiB; a larger one gets status 431 |

A connection is closed after its response. When a limit on open connections is
reached, a new connection takes the place of the oldest one that has not sent its
request, or else of the oldest one. A connection younger than 10 milliseconds
is spared while there is an older one. None is refused. So clients that hold
connections open do not shut out a scrape or a health probe. A host that keeps
opening new ones can still delay or break them. Clients behind one NAT or proxy
count as one address, and so do all addresses of one IPv6 /64: another host in
Prometheus's /64 that keeps opening connections can end a scrape.

> The examples below use 12796. Substitute your network's port from the table above.

Example response:

```
# HELP dugite_blocks_received_total Total blocks received from peers
# TYPE dugite_blocks_received_total counter
dugite_blocks_received_total 1523847

# HELP dugite_blocks_applied_total Total blocks applied to ledger
# TYPE dugite_blocks_applied_total counter
dugite_blocks_applied_total 1523845

# HELP dugite_slot_number Current slot number
# TYPE dugite_slot_number gauge
dugite_slot_number 142857392

# HELP dugite_block_number Current block number
# TYPE dugite_block_number gauge
dugite_block_number 11283746

# HELP dugite_epoch_number Current epoch number
# TYPE dugite_epoch_number gauge
dugite_epoch_number 512

# HELP dugite_sync_progress_percent Chain sync progress (0-10000, divide by 100 for %)
# TYPE dugite_sync_progress_percent gauge
dugite_sync_progress_percent 9542

# HELP dugite_utxo_count Number of entries in the UTxO set
# TYPE dugite_utxo_count gauge
dugite_utxo_count 15234892

# HELP dugite_mempool_tx_count Number of transactions in the mempool
# TYPE dugite_mempool_tx_count gauge
dugite_mempool_tx_count 42

# HELP dugite_peers_connected Number of connected peers
# TYPE dugite_peers_connected gauge
dugite_peers_connected 8
```

## Health Endpoint

The metrics server exposes a `/health` endpoint for monitoring node status:

```
GET http://localhost:12796/health
```

Always returns **200 OK**. The `status` field carries the verdict:

- **healthy** — sync progress >= 99.9%
- **syncing** — actively catching up to chain tip
- **stalled** — no blocks received for > 5 minutes AND sync < 99%

```json
{
  "status": "healthy",
  "uptime_seconds": 3421,
  "slot_number": 142857392,
  "block_number": 11283746,
  "epoch_number": 512,
  "sync_progress": 99.95,
  "peers_connected": 8,
  "last_block_received_at": "2026-03-14T12:34:56.789Z"
}
```

`last_block_received_at` is `null` until the first block arrives.

## Readiness Endpoint

For Kubernetes readiness probes:

```
GET http://localhost:12796/ready
```

Returns **200 OK** when `sync_progress >= 99.9%`, **503 Service Unavailable** otherwise:

```json
{"ready": true}
```

or:

```json
{"ready": false, "sync_progress": 75.42}
```

## Liveness Endpoint

For Kubernetes liveness probes — this is the one that should restart a wedged pod:

```
GET http://localhost:12796/live
```

Returns **200 OK** when a block has been applied within `--liveness-threshold-secs` (default 600), or when no block has arrived yet but the node has been up for less than that window (warm-up grace). At startup, each piece of work counts as well: a chunk of the database checked, a block replayed. So a long check or ledger replay stays alive, and one that is stuck does not. Otherwise **503**:

```json
{"alive": true, "threshold_secs": 600}
```

```json
{"alive": false, "threshold_secs": 600, "last_block_received_at": "2026-03-14T12:34:56.789Z"}
```

The port answers from before the database is opened. Until the node has opened it, every other path of the port returns **503** with `"status": "starting"`.

Set `--liveness-threshold-secs 0` to make `/live` always return 200.

> `/ready` tracks *sync progress*; `/live` tracks *forward progress*. A node that is 40% synced but applying blocks is correctly not-ready and alive. Wiring a liveness probe to `/ready` will restart-loop a node that is merely still syncing.

## EKG Compatibility Endpoint

```
GET http://localhost:12796/ekg
```

Returns the nested-object JSON layout that cardano-node's EKG (`System.Remote.Monitoring`) exposes, so legacy gLiveView / CNTools dashboards that poll port 12788 can be pointed at dugite unmodified.

## Available Metrics

### Counters

| Metric | Description |
|--------|-------------|
| `dugite_blocks_received_total` | Total blocks received from peers |
| `dugite_blocks_applied_total` | Total blocks successfully applied to the ledger |
| `dugite_transactions_received_total` | Total transactions received |
| `dugite_transactions_validated_total` | Total transactions validated |
| `dugite_transactions_rejected_total` | Total transactions rejected |
| `dugite_ledger_reorg_total` | Chain switches that rolled the ledger back |
| `dugite_chainsync_rollback_messages_total` | ChainSync rollback messages received from peers. Routine when a peer resyncs; no effect on the ledger by itself |
| `dugite_block_apply_failures_total` | Blocks that failed to apply to the ledger |
| `dugite_fetched_blocks_not_connecting_total` | Fetched blocks that did not connect to the ledger's tip, because the stored blocks end before it |
| `dugite_header_full_validations_total` | Headers that went through full crypto validation |
| `dugite_header_validation_failures_total` | Headers that failed validation |
| `dugite_header_check_received_total` | ChainSync headers handed to the full header check, which decides whether a header is followed. Headers for which the session ends earlier (wrong block number, checkpoint mismatch) are not among them. Equals the sum of the accepted, refused, repeated, out-of-place and unmeasured counters, but for the checks that still run |
| `dugite_header_check_accepted_total` | Headers the full check accepts |
| `dugite_header_check_refused_total` | Headers the full check refused. Each ended its session |
| `dugite_header_check_repeated_total` | Headers the full check had already accepted, mostly from another peer, and accepts again. Their signatures and VRF proof are not verified a second time |
| `dugite_header_check_out_of_place_total` | Headers that do not follow the one the peer sent before them. It ends the session, without blaming the peer; the header itself is not judged |
| `dugite_header_check_unmeasured_no_state_total` | Headers not judged because the header state before them is not known. Each ended its session, without blaming the peer |
| `dugite_header_check_unmeasured_wait_total` | Headers not judged, because our own chain changed after they had waited for it. Each ended its session, without blaming the peer |
| `dugite_header_check_unmeasured_unfinished_total` | Headers whose check did not come to an end: it failed, it found no room for 300 s, or the session was over. Each ended its session, without blaming the peer |
| `dugite_header_check_unmeasured_byron_total` | Byron headers on Byron slots, which the full check does not judge |
| `dugite_header_check_unmeasured_older_era_total` | Headers of the eras from Shelley to Alonzo: the full check looks at their number, slot, predecessor and era, not at their signatures |
| `dugite_header_check_confirmed_total` | Headers on which the full check and the ledger agree: accepted and applied, or refused by both |
| `dugite_header_check_false_refusals_total` | Headers the full check refused although the ledger applied their block. Must stay 0: the rest of the network accepts such a header |
| `dugite_header_check_missed_total` | Headers the full check accepts although the ledger refuses them. Must stay 0 |
| `dugite_header_check_unconfirmed_total` | Headers whose result was forgotten before the ledger got to their block: the sessions that sent them ended or went on. Headers of forks we do not adopt end up here |
| `dugite_header_check_states_compared_total` | Header states of peer chains compared with the ledger's for the same block |
| `dugite_header_check_states_skipped_total` | Header states of peer chains that were not compared, because the ledger was more than k blocks past them |
| `dugite_header_check_state_mismatches_total` | Header states of peer chains that differ from the ledger's. Must stay 0 |
| `dugite_header_history_lost_total` | How often the header states of our own last k blocks were lost. Until k more blocks are applied, headers of a chain that leaves ours before that point cannot be judged. Must stay 0 |
| `dugite_chainsync_own_chain_stalled_total` | ChainSync sessions ended, without blaming the peer, because our own chain did not move for 300 s while one of the peer's headers waited for it. If that happens again and again for more than five minutes, to every peer we follow or to peers on three addresses, and the ledger applied no block in that time, an error in the log says that this node cannot judge the headers and what to do; again every ten minutes while it lasts |
| `dugite_chainsync_headers_refused_total` | ChainSync headers that were refused and ended their session, by `reason`. A warning in the log names the peer, the slot, the hash and the reason of each (a header that does not decode has no slot or hash to name). The peer is disconnected, as by cardano-node. If honest peers are refused, for example for `vrf_proof`, `vrf_key`, `leader` or `unknown_pool`, this node's own ledger state may be wrong; an error in the log then says so and what to do. It comes after refusals from three addresses with no block of another pool applied in between. A node with one or two peers, for example a block producer behind its relays, gets it after five minutes in which no block of a peer was applied and every peer that sent headers was refused; until then it sees one such warning for each relay every 10 to 14 seconds. Either the peers or the node's own state are wrong then: compare the relays with a source that you trust before you make the state again |
| `dugite_era_rule_disagreements_total` | Blocks of our own chain that a replay applied although they start another era than the hard-fork rule gives. It must stay 0: the same block from a peer would be refused |
| `dugite_query_state_builds_total` | Ledger states built for local clients: at most one per block, and only when a client acquires one |
| `dugite_blocks_forged_total` | Total blocks forged by this node |
| `dugite_leader_checks_total` | Total VRF leader checks performed |
| `dugite_leader_checks_not_elected_total` | Leader checks where node was not elected |
| `dugite_forge_slots_missed_total` | Slots that went by without a leadership check while this node was forging, because it was suspended or an earlier block of its own was still being processed, or because it had no ledger state for the tip of its validated chain. A peer's block that is being applied, an epoch boundary for example, does not hold the checks up. Slots in which no check was due, because forging was off or the chain too far behind, are not counted. cardano-node's `slotsMissed` counts one more for each such gap |
| `dugite_forge_failures_total` | Blocks that could not be made, or were made and then refused by this node's own checks or not stored. The ERROR log line gives the reason. A producer whose operational certificate has a wrong counter makes one in each slot it leads (`TraceForgedInvalidBlock`) |
| `dugite_forged_blocks_refused_total` | Blocks this node made and its own header or ledger rules then refused (`TraceForgedInvalidBlock`): a wrong operational certificate counter, for example. They also count in `dugite_forge_failures_total`. Headers and blocks of peers do not count here. Must stay 0 |
| `dugite_blocks_announced_total` | Blocks successfully announced to peers |
| `dugite_forge_race_lost_total` | Forged blocks that lost the race to another pool |
| `dugite_forge_deferred_total` | Forged blocks that were stored but not adopted at once, because the Limit on Eagerness (Genesis mode, while syncing) did not reach them. They lost to no other block |
| `dugite_forge_slot_battles_total` | Slot battles entered |
| `dugite_forge_announce_no_subscribers_total` | Forged blocks with no peer to announce to |
| `dugite_n2n_connections_total` | Total N2N (peer-to-peer) connections accepted |
| `dugite_stranger_events_total` | Failures, slow reads and wrong requests of peers this node did not choose, counted also when the log line was left out. ChainSync, transactions of a wrong era and gRPC streams do not tell who the client is, so those of local clients and local roots count too. See [Logging](./logging.md) |
| `dugite_n2n_connections_refused_total` | Inbound N2N connections closed at once because their address had too many (`PerIpRateLimitN2n`, `MaxInboundPerIp`). At most one a minute is logged |
| `dugite_n2c_connections_total` | Total N2C (client) connections accepted |
| `dugite_apply_mode_reapply_total` | Blocks applied in trust-consensus reapply mode |
| `dugite_apply_mode_validate_all_total` | Blocks applied with full validation |
| `dugite_blockfetch_rx_bytes_total` | Bytes received over BlockFetch |
| `dugite_blockfetch_busy_us_total` | Microseconds BlockFetch spent busy |
| `dugite_blockfetch_send_blocked_us_total` | Microseconds BlockFetch received nothing because the node had no room for more blocks |
| `dugite_blockfetch_idle_no_headers_total` | BlockFetch idle periods caused by header starvation |
| `dugite_snapshot_enqueued_total` | Ledger snapshots enqueued |
| `dugite_snapshot_skipped_busy_total` | Snapshots skipped because the worker was busy |
| `dugite_snapshot_failed_total` | Snapshot attempts that failed |
| `dugite_utxo_flush_failed_total` | UTxO store snapshots that failed in a periodic save or at shutdown. Every failure of the store stops the node, also one this does not count |
| `dugite_utxo_store_flushes_total` | Memtable flushes of the UTxO store's LSM tree that completed |
| `dugite_utxo_store_flush_us_total` | Microseconds spent in those flushes. A flush runs inside the write that sets it off: a block being applied, or a ledger snapshot being saved, which flushes the store first. Both hold the ledger write lock meanwhile. How long others then wait for that lock is not measured here |
| `dugite_utxo_store_write_stalls_total` | Writes to the UTxO store that had to flush its LSM tree first, or whose part of a compaction took 100 ms or more. Shorter parts, which most writes do, are not counted |
| `dugite_utxo_store_write_stall_us_total` | Microseconds those writes waited for the flush and their part of the compaction. Divided by the count above, over a time window, this is the mean stall in that window |
| `dugite_utxo_store_compactions_total` | Compactions of the UTxO store's LSM tree that completed |
| `dugite_utxo_store_compaction_us_total` | Microseconds spent in those compactions. A compaction is done in small parts by many writes, and counted when its last part is done |
| `dugite_rpc_server_failed_total` | Times the UTxO RPC server, or its feed of new blocks, stopped while the node ran on. Above 0, UTxO RPC needs a restart of the node |
| `dugite_validation_errors_total{error="..."}` | Transaction validation errors, broken down by error type |
| `dugite_protocol_errors_total{error="..."}` | Protocol-level errors by type (e.g. handshake failures, connection errors) |
| `dugite_config_reload_total{result="..."}` | SIGHUP-triggered config reloads by result |
| `dugite_chainsync_headers_followed_total{check="..."}` | ChainSync headers that became part of a peer's chain as we follow it, by what the full header check found of them. Their blocks are fetched, unless we have them already. `passed`: it accepts them. `byron` and `older_era`: the check does not verify the headers of those eras. The others, `refused`, `out_of_place`, `no_state` and `wait`, must stay 0: such a header ends its session |
| `dugite_chainsync_sessions_ended_total{reason="..."}` | ChainSync sessions with an upstream peer that ended without a failure. `fork_too_deep`: the peer had none of our last k blocks; `rolled_back_past_intersection`: it rolled back to a point that we cannot follow it to. `own_chain_stalled`: its next header could not be judged, because our own chain did not move for five minutes or the check itself could not be done; look for the reason in this node, not at the peer. If these grow and no peer is followed, the node or its peers may be on the wrong chain |

### Gauges

#### Chain and sync

| Metric | Description |
|--------|-------------|
| `dugite_sync_progress_percent` | Chain sync progress (0-10000; divide by 100 for percentage) |
| `dugite_slot_number` | Current slot number |
| `dugite_block_number` | Current block number |
| `dugite_epoch_number` | Current epoch number |
| `dugite_slot_in_epoch` | Offset of the current slot within the epoch (era-aware) |
| `dugite_epoch_length` | Slots per epoch for the current epoch (era-aware) |
| `dugite_slot_length_ms` | Slot duration in ms from the active Shelley genesis |
| `dugite_active_slots_coeff_x1000` | Praos `f` scaled by 1000 (200 = f=0.20) |
| `dugite_era` | Ledger era index: 0=Byron, 1=Shelley, 2=Allegra, 3=Mary, 4=Alonzo, 5=Babbage, 6=Conway, 7=Dijkstra |
| `dugite_protocol_major_version` / `dugite_protocol_minor_version` | Active protocol version |
| `dugite_network_magic` | 764824073=mainnet, 2=preview, 1=preprod |
| `dugite_tip_age_seconds` | Seconds since the tip slot time |
| `dugite_chainsync_idle_seconds` | Seconds since last ChainSync RollForward event |
| `dugite_max_peer_tip_slot` | Highest tip slot advertised by any peer (unvalidated, never decreases; display only, no node decision reads it) |
| `dugite_utxo_store_write_stall_max_us` | Longest time one write to the UTxO store waited for a flush and its part of a compaction, microseconds. This is the number to read for how long the store held up a block. It is the longest since the node started, so a replay or a bulk sync can have set it; for the node at the tip read `_last_us`, or the rate of the two totals. One above a second is also logged at INFO |
| `dugite_utxo_store_write_stall_last_us` | The most recent such wait, microseconds |
| `dugite_utxo_store_flush_max_us` | Longest LSM flush of the UTxO store since start, microseconds |
| `dugite_utxo_store_flush_last_us` | Most recent LSM flush of the UTxO store, microseconds |
| `dugite_utxo_store_compaction_max_us` | Longest single LSM compaction of the UTxO store since start, microseconds: the sum of its parts, which no write waited for as a whole |
| `dugite_utxo_store_compaction_last_us` | Most recent LSM compaction of the UTxO store, microseconds |
| `dugite_forge_check_delay_last_ms` / `dugite_forge_check_delay_max_ms` | Time from the beginning of the slot to the last leadership check, and the longest since the node started |
| `dugite_query_state_build_last_ms` / `dugite_query_state_build_max_ms` | Duration of the last, and of the longest, build of a ledger state for local clients since the node started |
| `dugite_query_state_locked_last_ms` / `dugite_query_state_locked_max_ms` | The part of a build in which the ledger is locked and a block has to wait |
| `dugite_ledger_replay_duration_seconds` | Duration of last ledger replay in seconds |
| `dugite_gsm_state` | Genesis State Machine state, in both consensus modes: 0=PreSyncing, 1=Syncing, 2=CaughtUp. A Praos node that uses ledger peers or peer sharing and no `bootstrapPeers` stays at 0 for good, at the tip too, as cardano-node does: take `dugite_tip_age_seconds` for its health |
| `dugite_consensus_mode` | 0=Praos, 1=Ouroboros Genesis |
| `dugite_loe_tip_slot` | Limit on Eagerness tip slot published to chain selection |
| `dugite_utxo_count` | Number of entries in the UTxO set |

#### Peers and connections

| Metric | Description |
|--------|-------------|
| `dugite_peers_connected` | Number of peers with a connection, whoever opened it. A peer that connected to us and that the node has not chosen itself is in no other peer count but the inbound ones |
| `dugite_peers_cold` | Number of cold (known but unconnected) peers |
| `dugite_peers_warm` | Number of warm (connected, not syncing) peers |
| `dugite_peers_hot` | Number of hot (actively syncing) peers |
| `dugite_peers_inbound` / `dugite_peers_outbound` / `dugite_peers_duplex` | Peers by connection direction |
| `dugite_conn_inbound` / `dugite_conn_outbound` / `dugite_conn_duplex` / `dugite_conn_full_duplex` / `dugite_conn_unidirectional` / `dugite_conn_terminating` | Connection-manager state counts |
| `dugite_n2n_connections_active` | Currently active N2N connections |
| `dugite_n2n_inbound_places` / `dugite_n2n_inbound_places_by_address` | Connections that count against `AcceptedConnectionsLimit`, and the sum of what each address holds (`MaxInboundPerIp`). The two are equal |
| `dugite_n2n_inbound_open` | The same, counted from the connections themselves. Lower than `dugite_n2n_inbound_places` by those still in the handshake. A difference that stays while no peer connects is a leak |
| `dugite_n2c_connections_active` | Currently active N2C connections |
| `dugite_diffusion_mode` | **0 = InitiatorAndResponder, 1 = InitiatorOnly** |
| `dugite_peer_sharing_enabled` | Whether peer sharing is active (0 or 1) |
| `dugite_blockfetch_active_peers` | Peers currently serving BlockFetch |
| `dugite_gdd_disconnects_total` | Genesis Density Disconnector peer disconnects |
| `dugite_csj_dynamos` / `dugite_csj_objectors` / `dugite_csj_jumpers` / `dugite_csj_disengaged` | ChainSync Jumping peer roles |
| `dugite_peer_rtt_avg_ms` / `_min_ms` / `_max_ms` / `_samples` | EWMA peer RTT summary |
| `dugite_peer_rtt_band_0_50` / `_50_100` / `_100_200` / `_200_plus` | Connected peers bucketed by EWMA RTT |
| `dugite_peer_governor_target{name="..."}` | Peer governor target counts by name |

#### Mempool and transactions

| Metric | Description |
|--------|-------------|
| `dugite_mempool_tx_count` | Number of transactions in the mempool |
| `dugite_mempool_tx_max` | Maximum transaction capacity of the mempool |
| `dugite_mempool_bytes` | Size of the mempool in bytes |
| `dugite_mempool_submitters_queued` | Transaction submissions (peers and local clients) waiting for their turn, being judged, or parked for mempool room. Process-wide |
| `dugite_mempool_submitters_parked` | Of those, the submissions parked because the pool has no room for the tx yet (Haskell's `addTx` waiting on the full pool). A submission parked at the head of the queue holds up those behind it, so a value above zero for a long time (the node also logs an INFO line for every minute a tx stays parked) means the pool is not draining |
| `dugite_n2c_txs_submitted_total` / `_accepted_total` / `_rejected_total` | N2C local tx-submission outcomes |

#### Ledger and governance

| Metric | Description |
|--------|-------------|
| `dugite_delegation_count` | Number of active stake delegations |
| `dugite_vote_delegation_count` | Number of vote delegations |
| `dugite_treasury_lovelace` | Total lovelace in the treasury |
| `dugite_reserves_lovelace` | Total lovelace remaining in the reserves pot |
| `dugite_drep_count` | Registered DReps (active + inactive) |
| `dugite_drep_active` | DReps still within their activity window |
| `dugite_proposal_count` | Number of active governance proposals |
| `dugite_pool_count` | Number of registered stake pools |
| `dugite_committee_total_count` / `_hot_count` / `_resigned_count` | Constitutional Committee membership |
| `dugite_committee_threshold_bps` | CC threshold in basis points |
| `dugite_committee_no_confidence` | 1 when the committee is in a no-confidence state |
| `dugite_constitution_present` | 1 when a constitution is set |
| `dugite_gov_dormant_epochs` | Consecutive epochs with no governance activity |
| `dugite_pparam_drep_deposit_lovelace`, `dugite_pparam_drep_activity_epochs`, `dugite_pparam_gov_action_deposit_lovelace`, `dugite_pparam_gov_action_lifetime_epochs`, `dugite_pparam_committee_min_size`, `dugite_pparam_committee_max_term_length` | Conway governance protocol parameters |

#### Process and host

| Metric | Description |
|--------|-------------|
| `dugite_uptime_seconds` | Seconds since node startup |
| `dugite_is_block_producer` | 1 while the node forges, 0 for a relay, a standby, or a producer demoted by SIGHUP |
| `dugite_kes_current_period` | The KES period of the current slot. This and the three below are shown by a node that has forging keys, from its first leadership check on, also while it is syncing. A relay shows none of them |
| `dugite_kes_remaining_periods` | KES periods until the forging key expires, the current one included. 0: the key has expired, or the operational certificate is not valid yet, and no block is forged |
| `dugite_opcert_start_kes_period` | The KES period the operational certificate starts in (`--kes-period` when it was issued) |
| `dugite_opcert_expiry_kes_period` | The start period plus `maxKESEvolutions`: from this period on the key signs nothing. With `--compat-metrics` the four are also exported under cardano-node's names: `cardano_node_metrics_currentKESPeriod_int`, `cardano_node_metrics_remainingKESPeriods_int`, `cardano_node_metrics_operationalCertificateStartKESPeriod_int` and `cardano_node_metrics_operationalCertificateExpiryKESPeriod_int`. As in cardano-node, the first two of these are 0 for a key that cannot sign |
| `dugite_disk_available_bytes` / `dugite_disk_used_bytes` / `dugite_disk_total_bytes` | Database volume disk usage |
| `dugite_mem_resident_bytes` | Resident set size (RSS) in bytes |
| `dugite_mem_peak_bytes` | Peak RSS in bytes |
| `dugite_mem_total_bytes` | Total physical memory on the host |
| `dugite_cpu_percent` | Process CPU utilisation as a percentage of one core |
| `dugite_cpu_seconds_total` | Cumulative process CPU time in seconds |
| `dugite_snapshot_worker_alive` | 1 when the background snapshot worker is running |
| `dugite_utxo_backend_info{backend="..."}` | Active UTxO storage backend |
| `dugite_pool_id_info{pool_id="..."}` | Block producer pool identity (block producers only) |

### Histograms

| Metric | Buckets (ms) | Description |
|--------|-------------|-------------|
| `dugite_forge_check_delay_ms` | (same as below) | Time from the beginning of a slot to its leadership check |
| `dugite_peer_handshake_rtt_ms` | 1, 5, 10, 25, 50, 100, 250, 500, 1000, 2500, 5000, 10000 | Peer N2N handshake round-trip time |
| `dugite_peer_block_fetch_range_ms` | (same) | BlockFetch range request latency |

Histograms expose `_bucket`, `_count`, and `_sum` suffixes for standard Prometheus histogram queries.

> **Note:** the block-fetch histogram is named `dugite_peer_block_fetch_range_ms`, not `dugite_peer_block_fetch_ms`. The bundled Grafana dashboard still queries the old name — see the caveat under [Grafana Dashboard](#grafana-dashboard).

## Prometheus Configuration

Add the Dugite node as a scrape target in your `prometheus.yml`:

```yaml
scrape_configs:
  - job_name: 'dugite'
    scrape_interval: 15s
    static_configs:
      - targets: ['localhost:12800']    # mainnet; see the port table above
        labels:
          network: 'mainnet'
          node: 'relay-1'
```

A ready-made config is committed at `config/monitoring/prometheus.yml`. It scrapes every well-known dugite port so the dashboard works regardless of which `just run-{bp,relay} <network>` recipe is active — down targets simply show as DOWN in `/targets`. Prometheus runs in a container there. On Linux it reaches the host through a bridge, so start the node with `--metrics-host 0.0.0.0` or the bridge's address:

| Port | Role |
|------|------|
| 12796 | preview relay (also the built-in default) |
| 12797 | preview BP |
| 12798 | cardano-node default |
| 12799 | preprod |
| 12800 | mainnet |

Alert rules live alongside it in `config/monitoring/prometheus-alerts.yml`, covering forge failures, rollback rate, tip age, hot-peer starvation, and RSS growth.

## Grafana Dashboard

Dugite ships with a pre-built Grafana dashboard at `config/monitoring/grafana-dashboard.json`. The dashboard covers all node metrics organized into nine sections:

- **Overview** — Sync progress gauge, block height, epoch, slot, connected peers, blocks forged
- **Node Health** — Uptime, disk available (stat + time series)
- **Sync & Throughput** — Sync progress over time, block apply/receive rate (blk/s), block height, rollbacks
- **Peers** — Connected peer count over time, peer state breakdown (hot/warm/cold stacked)
- **Mempool & Transactions** — Mempool tx count, mempool size (bytes), transaction rate (received/validated/rejected)
- **Ledger State** — UTxO set size, stake delegations, treasury balance (ADA), registered stake pools
- **Governance** — Registered DReps, active governance proposals
- **Block Production** — Total blocks forged, block forge rate (blk/h)
- **Network Latency** — Handshake RTT and block fetch latency percentiles (p50/p95/p99), request counts
- **Validation Errors** — Error breakdown by type (stacked bars), error totals (bar chart)

> **Known stale panel:** the block-fetch latency panels query `dugite_peer_block_fetch_ms_bucket`, but the node emits `dugite_peer_block_fetch_range_ms_bucket`. Those panels render empty until the dashboard JSON is updated. Every other metric referenced by the dashboard matches a metric the node actually emits.

### Quick Start (Docker)

The fastest way to start a local monitoring stack is with the included script:

```bash
# Start Prometheus + Grafana
just monitor-start         # or: ./scripts/monitoring/start.sh

# Open the dashboard (admin/admin)
open http://localhost:3000/d/dugite-node/dugite-node

# Check status
just monitor-status        # or: ./scripts/monitoring/start.sh status

# Stop
just monitor-stop          # or: ./scripts/monitoring/start.sh stop
```

The script starts Prometheus (port 9090) and Grafana (port 3000) as Docker containers, auto-configures the Prometheus datasource, and imports the Dugite dashboard. Prometheus data is persisted in `.monitoring-data/` so metrics survive restarts.

Environment variables for port customization:

| Variable | Default | Description |
|----------|---------|-------------|
| `PROMETHEUS_PORT` | 9090 | Prometheus web UI port |
| `GRAFANA_PORT` | 3000 | Grafana web UI port |
| `DUGITE_METRICS_PORT` | 12798 | Port where Dugite exposes metrics |

### Importing the Dashboard

1. Open Grafana and go to **Dashboards > Import**
2. Click **Upload JSON file** and select `config/monitoring/grafana-dashboard.json`
3. Select your Prometheus data source when prompted
4. Click **Import**

The dashboard includes an `instance` template variable so you can monitor multiple Dugite nodes (relays + block producer) from a single dashboard. It auto-refreshes every 30 seconds.

### Provisioning

To auto-provision the dashboard, copy it into your Grafana provisioning directory:

```bash
cp config/monitoring/grafana-dashboard.json /etc/grafana/provisioning/dashboards/dugite.json
```

Add a dashboard provider in `/etc/grafana/provisioning/dashboards/dugite.yaml`:

```yaml
apiVersion: 1
providers:
  - name: Dugite
    folder: Cardano
    type: file
    options:
      path: /etc/grafana/provisioning/dashboards
      foldersFromFilesStructure: false
```

### Quick Start (macOS)

To quickly preview the dashboard locally with Homebrew:

```bash
# Install Prometheus and Grafana
brew install prometheus grafana

# Configure Prometheus to scrape Dugite
cat > /opt/homebrew/etc/prometheus.yml << 'EOF'
global:
  scrape_interval: 5s

scrape_configs:
  - job_name: dugite
    static_configs:
      - targets: ['localhost:12796']    # match your config's MetricsPort
EOF

# Provision the datasource
cat > "$(brew --prefix)/opt/grafana/share/grafana/conf/provisioning/datasources/dugite.yaml" << 'EOF'
apiVersion: 1
datasources:
  - name: Prometheus
    type: prometheus
    access: proxy
    url: http://localhost:9090
    isDefault: true
    uid: DS_PROMETHEUS
EOF

# Provision the dashboard
cat > "$(brew --prefix)/opt/grafana/share/grafana/conf/provisioning/dashboards/dugite.yaml" << 'EOF'
apiVersion: 1
providers:
  - name: Dugite
    folder: Cardano
    type: file
    options:
      path: /opt/homebrew/var/lib/grafana/dashboards
EOF

mkdir -p /opt/homebrew/var/lib/grafana/dashboards
sed 's/${DS_PROMETHEUS}/DS_PROMETHEUS/g' config/monitoring/grafana-dashboard.json \
  > /opt/homebrew/var/lib/grafana/dashboards/dugite.json

# Start services
brew services start prometheus
brew services start grafana

# Open the dashboard (default login: admin/admin)
open "http://localhost:3000/d/dugite-node/dugite-node"
```

To stop:

```bash
brew services stop prometheus grafana
```

### Key Queries

| Panel | PromQL |
|-------|--------|
| Sync progress | `dugite_sync_progress_percent / 100` |
| Block throughput | `rate(dugite_blocks_applied_total[5m])` |
| Transaction rejection rate | `rate(dugite_transactions_rejected_total[5m])` |
| Treasury balance (ADA) | `dugite_treasury_lovelace / 1e6` |
| Block forge rate (per hour) | `rate(dugite_blocks_forged_total[1h]) * 3600` |
| Handshake RTT p95 | `histogram_quantile(0.95, rate(dugite_peer_handshake_rtt_ms_bucket[5m]))` |
| Block fetch latency p95 | `histogram_quantile(0.95, rate(dugite_peer_block_fetch_range_ms_bucket[5m]))` |
| Validation errors by type | `rate(dugite_validation_errors_total[5m])` |
| Protocol errors by type | `rate(dugite_protocol_errors_total[5m])` |
| Leader election rate | `rate(dugite_leader_checks_total[5m])` |
| Active N2N connections | `dugite_n2n_connections_active` |
| Disk available | `dugite_disk_available_bytes` |

## Console Logging

In addition to the Prometheus endpoint, Dugite logs sync progress to the console every 5 seconds — but only while catching up. Once the node is following the tip (`remaining` would be 0) the line stops being emitted, so silence here means "synced", not "stalled". The fields are:

| Field | Meaning |
|-------|---------|
| `progress` | Sync percentage |
| `epoch` | Current epoch number |
| `block` | Current block number |
| `tip` | Best known tip block number |
| `remaining` | Blocks left to apply |
| `speed` | Blocks-per-second throughput |
| `utxos` | UTxO set size |

Example log line:

```
2026-03-12T12:34:56.789Z  INFO dugite_node::node: Syncing progress="95.42%" epoch=512 block=11283746 tip=11300000 remaining=16254 speed="312 blk/s" utxos=15234892
```

Log output can be directed to stdout, file, or systemd journal. See [Logging](./logging.md) for full details on output targets, file rotation, and log level configuration.
