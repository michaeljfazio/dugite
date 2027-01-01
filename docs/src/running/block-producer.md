# Block Producer

Dugite can operate as a block-producing node (stake pool). This requires KES keys, VRF keys, and an operational certificate.

## Architecture

A block producer is never directly exposed to the public internet. Instead, it sits behind one or more [relay nodes](./relay.md) that handle all external network connectivity. The relays forward blocks and transactions to the BP over a private network, and the BP announces forged blocks back through the relays.

> **Status:** Dugite block forging is operational and on-chain verified. Block 4265661 at slot 111661041 was forged by Dugite, accepted by the network, and confirmed on the canonical chain (Conway era, 1 tx, built upon by a subsequent block). Ongoing soak testing runs via Sandstone Pool [SAND] on both public testnets — preview (pool ID `6954ec11cf7097a693721104139b96c54e7f3e2a8f9e7577630f7856`) and preprod. Forged blocks are additionally cross-validated byte-for-byte against cardano-node on the [local devnet](./local-testnet.md) before every release.

See the [Complete Deployment](#complete-deployment) section at the bottom of this page for the full architecture diagram and setup checklist.

## Overview

A block producer is a node that has been registered as a stake pool and is capable of minting new blocks when it is elected as a slot leader. The block production pipeline involves:

1. **Slot leader check** — Each slot, the node uses its VRF key and the epoch nonce to determine if it is elected to produce a block.
2. **Block forging** — If elected, the node assembles a block from pending mempool transactions, signs it with the KES key, and includes the VRF proof.
3. **Block announcement** — The forged block is propagated to connected peers via the N2N protocol.

## Required Keys

### Cold Keys (Offline)

Cold keys identify the stake pool and should be kept offline (air-gapped) after initial setup.

Generate cold keys using the CLI:

```bash
dugite-cli node key-gen \
  --cold-verification-key-file cold.vkey \
  --cold-signing-key-file cold.skey \
  --operational-certificate-issue-counter-file opcert.counter
```

> `--operational-certificate-issue-counter-file` is the cardano-cli canonical
> spelling. The bare `--operational-certificate-issue-counter` and the legacy
> dugite spelling `--operational-certificate-counter-file` are both still
> accepted as aliases.

### KES Keys (Hot)

KES (Key Evolving Signature) keys are rotated periodically. Each KES key is valid for `maxKESEvolutions` periods of `slotsPerKESPeriod` slots each. On mainnet, preprod, and preview alike this is **62 periods of 129,600 slots** — about 93 days.

Generate KES keys:

```bash
dugite-cli node key-gen-KES \
  --verification-key-file kes.vkey \
  --signing-key-file kes.skey
```

### VRF Keys

VRF (Verifiable Random Function) keys are used for slot leader election. They are generated once and do not need rotation.

Generate VRF keys:

```bash
dugite-cli node key-gen-VRF \
  --verification-key-file vrf.vkey \
  --signing-key-file vrf.skey
```

> `key-gen-KES`, `key-gen-VRF`, and `key-hash-VRF` use cardano-cli's canonical
> mixed-case spelling. All-lowercase forms are accepted as aliases.

## Operational Certificate

The operational certificate binds the cold key to the current KES key. It must be regenerated each time the KES key is rotated.

Issue an operational certificate:

```bash
dugite-cli node issue-op-cert \
  --kes-verification-key-file kes.vkey \
  --cold-signing-key-file cold.skey \
  --operational-certificate-issue-counter-file opcert.counter \
  --kes-period <current-kes-period> \
  --out-file opcert.cert
```

The `--kes-period` should be set to the current KES period at the time of issuance. You can calculate the current KES period as:

```
current_kes_period = current_slot / slots_per_kes_period
```

`slotsPerKESPeriod` is 129,600 on mainnet, preprod, and preview.

Rather than computing it by hand, ask a running node:

```bash
dugite-cli query kes-period-info \
  --op-cert-file opcert.cert \
  --socket-path ./node.sock \
  --testnet-magic 1
```

This reads the opcert, decodes its counter and issue period, takes the KES parameters, the tip and the counter the chain holds for your pool from the node, and reports whether the certificate is valid, expired, or not yet valid, and whether its counter is one the chain accepts. The output is that of `cardano-cli query kes-period-info`; the exit code is 0 even for an expired certificate.

Two things it does not tell you:

- The verdict is relative to the node's own tip. A node that is still syncing measures against an old slot and can report an expired certificate as valid, so check `dugite-cli query tip` first.
- It reads the certificate only. It does not compare the KES signing key on disk with the certificate's KES key, so a certificate next to the wrong `kes.skey` still looks valid.

## Running as Block Producer

Pass the key and certificate paths when starting the node:

```bash
dugite-node run \
  --config config.json \
  --topology topology.json \
  --database-path ./db \
  --socket-path ./node.sock \
  --host-addr 0.0.0.0 \
  --port 3001 \
  --shelley-kes-key kes.skey \
  --shelley-vrf-key vrf.skey \
  --shelley-operational-certificate opcert.cert
```

When all three arguments are provided, the node enters block production mode. Without them, it operates as a relay-only node.

### Key File Permissions

As cardano-node does, the node looks at the permissions of the VRF key file when it starts:

| VRF key file | Result |
|---|---|
| Users other than the owner and the group have any permission (for example mode `0644`) | The node does not start |
| The group has any permission (for example mode `0640`) | A warning; the node starts |
| Only the owner has permissions (for example mode `0600` or `0400`) | The node starts |

Set the mode with `chmod 600 vrf.skey`. `dugite-cli` and `cardano-cli` create the file with mode `0600`. Older versions of `dugite-cli` used your umask, which usually gave `0644`: change the mode of such a file before you start the node.

A Kubernetes secret is mounted with mode `0644` unless `defaultMode` says otherwise. The Helm chart sets `0400`; with its `fsGroup` the file then shows as `0440`, which gives the warning. In your own manifest set `defaultMode: 0400`. A key file mounted into a Docker container has the mode it has on the host.

Only the start makes this check. A `SIGHUP` that re-reads the credential files does not. The KES key file is not checked, but protect it in the same way.

### Standby Producers: Switching Forging with SIGHUP

`StartAsNonProducingNode: true` in the config starts the node without forging even when all three are given. This is cardano-node's setting for a standby producer. The credentials are still loaded and checked at startup, so a broken key file is still refused.

> **Warning: any `SIGHUP` starts a standby whose credential files are in place.** It does not matter why the signal was sent: a topology change, a log-level change and `Ctrl+R` in `dugite-config` all start it forging, and two nodes then forge for one pool. Keep a standby's key files somewhere else until it should forge. `StartAsNonProducingNode` does not prevent this: it is read at startup only, so setting it to `true` and sending `SIGHUP` does not stop a producer either.
>
> **A `SIGHUP` during startup does not change forging.** As in cardano-node, the topology is read at once and used when startup ends; config changes wait until then; forging is not reconfigured at all. So a producer whose key files you moved away during its startup **still forges** when startup ends, and if you have promoted another node meanwhile, two producers forge for one pool. Send `SIGHUP` again once the node has started and wait for `block forging is disabled` in the log, or stop the node, before you promote another.

> **The role of a node is fixed when it starts.** As in cardano-node, a node started with the three credential options is a block producer for the `PeerSharing` default (off) and for the topology notices, whether or not it forges, and a `SIGHUP` that starts or stops forging changes neither. A node started without them is a relay: no `SIGHUP` makes it forge, and it shares its peers by default. So start a node that is to be a producer with its key files, or restart it once with them.

As in cardano-node, every `SIGHUP` re-reads the credential files, the BLS key file among them if there is one, from the paths given on the command line:

| Credential files at the SIGHUP | Result |
|--------------------------------|--------|
| All present and valid | Forging is **enabled** with what was read, on a standby too |
| Any one missing | Forging is **disabled** |
| Present but unreadable, malformed or mismatched | Nothing changes; the error is logged |

To demote a producer, move, rename or delete one of the files, send `SIGHUP`, and wait for `block forging is disabled` in the log. From that line on the node runs no leadership check and forges no block, one in progress included. To promote a standby, put the files in place and send `SIGHUP`. A rotated KES key and certificate are picked up the same way.

Nor does the node make a block in the slot in which it starts, because it may have made one in that slot before. cardano-node checks that slot again. It does not know the slots of its last run beyond that one: if you set the clock of the machine back, wait until it has passed the time at which the node stopped before you start the node, or it can make a second block in a slot.

`dugite_is_block_producer` is 1 while forging is enabled and 0 otherwise. A block of its own that the node refuses, or cannot store, is an `ERROR` in the log and counts in `dugite_forge_failures_total`; the node goes on with the next slot. The blocks that its own header or ledger rules refused also count in `dugite_forged_blocks_refused_total`, apart from the headers of peers.

From the Dijkstra era on a pool can vote on endorser blocks. Give the node the pool's BLS signing key with `--shelley-bls-key <FILE>`, and register its public key with the pool. The file has the text envelope that `cardano-cli node key-gen-BLS` writes, or a JSON array of several. While you replace a key, give both: the registration of the new one takes effect at an epoch boundary, and the node votes with each key that has a seat. The node does not check the permissions of this file, as cardano-node does not. Protect it like the KES key. A `SIGHUP` disables forging if the file cannot be read, whatever the reason.

The node votes for an endorser block if the tip of its chain announces it, the announcement came in time, the node has the whole endorser block, and every transaction in it is valid. So a node that is syncing or behind does not vote. A key without a seat in the committee, or one that is not registered, does nothing and causes no warnings.

The node makes endorser blocks as well, and needs no option for it. What is valid in the mempool and does not fit the block goes into an endorser block, up to the limits of the protocol parameters, and the block announces it. The node makes none while the pools with voting keys do not have enough stake to certify one, and none for a block whose transactions it did not choose before the slot began. Peers hear of it at once and can fetch it when the node has it on its disk.

Run a voting key on one node only. Two nodes with the same key both vote, and nothing stops them from voting for two different endorser blocks in one slot. The other nodes count only the first vote of a seat in a slot that reaches them. The node remembers its own votes only while it runs. After a restart it does not vote for an endorser block that was complete before, but it can vote a second time in a slot if another endorser block of that slot arrives then. cardano-node 12.0.1 behaves in the same way.

Another optional flag, `--shelley-cold-key <FILE>`, points at the cold *signing* key and is used only to derive the pool ID for logging and the `dugite_pool_id_info` metric. It is not required for forging — and on a properly secured setup the cold key lives on an air-gapped machine, so most operators leave it unset.

## Block Producer Topology

A block producer should not be directly exposed to the public internet. Instead, it should connect only to your relay nodes:

```json
{
  "bootstrapPeers": null,
  "localRoots": [
    {
      "accessPoints": [
        { "address": "relay1.example.com", "port": 3001 },
        { "address": "relay2.example.com", "port": 3001 }
      ],
      "advertise": false,
      "hotValency": 2,
      "warmValency": 3,
      "trustable": true
    }
  ],
  "publicRoots": [{ "accessPoints": [], "advertise": false }],
  "useLedgerAfterSlot": -1
}
```

Key points:
- **No bootstrap peers** — The block producer syncs exclusively through your relays.
- **No public roots** — No connections to unknown peers.
- **Ledger peers disabled** — `useLedgerAfterSlot: -1` disables ledger-based peer discovery.
- **Only local roots** — All connections are to your own relay nodes.
- **`DiffusionMode` stays `InitiatorAndResponder`**, the default. Relays fetch blocks from the producer. With `InitiatorOnly` they cannot: the producer follows the chain and forges, but its blocks do not reach the network. The node then logs `relays cannot fetch the blocks it forges` when it starts. Keep strangers out with a firewall instead, which lets only your relays connect to the N2N port.
- **Each relay lists the producer** as a local root too, with an address and port at which the relay can reach it; see [Relay Topology](./relay.md#relay-topology).
- **Peer sharing is off** by default on a node with forging keys. Leave it off.

#### After a restart of the producer

A relay pulls blocks from the producer only over a connection that its own peer governor
uses. When the producer goes down, the relay tries again after 10 to 14 s and then at
growing intervals, up to 160 s, as cardano-node does. A producer that comes back connects to
its relays at once and gets their blocks, but each relay takes blocks from it only at its
own next try. If all relays are waiting, a block forged in that time reaches nobody.

- Do not restart the producer in the minutes before a scheduled block.
- Keep it down for a short time. After a restart of a few seconds the relays are back
  within about 20 s; after a long stop it can take up to 160 s.
- Before the next scheduled block, look into the log of a relay for `cold -> warm complete`
  with the producer's address after the restart.

## Leader Schedule

You can compute your pool's leader schedule against a running node:

```bash
dugite-cli query leadership-schedule \
  --socket-path ./node.sock \
  --testnet-magic 1 \
  --genesis config/preprod/shelley-genesis.json \
  --vrf-signing-key-file vrf.skey \
  --stake-pool-id <pool-id> \
  --current
```

Required: `--genesis` (Shelley genesis path) and `--vrf-signing-key-file`. Identify the pool with `--stake-pool-id`, `--cold-verification-key-file` or `--stake-pool-verification-key`. Choose the epoch with `--current` or `--next`; one of them is required. Output defaults to JSON; use `--output-text` for the human-readable table or `--output-yaml`, and `--out-file` to write to disk.

This outputs all slots where your pool is elected to produce a block in the given epoch. The nonce, epoch boundaries, and stake distribution are read from the node — they are not passed as flags.

`--next` has an answer only near the end of the epoch, when the next epoch's nonce and stake
distribution are fixed. Before that the command exits with an error that says why, as
`cardano-cli` does:

- `Error while calculating the slot range`: the node's era history does not reach the next epoch
  yet.
- `The current stake distribution is currently unstable`: the tip is not yet within `4k/f` slots
  of the end of the epoch (172,800 on mainnet and preprod). The message gives the slot to wait
  for.
- `Candidate nonce is still evolving`: the next epoch's nonce is not fixed yet.

With either option, `The stake pool: "..." has no stake` means that the pool is not in that epoch's
stake distribution, so it leads no slot. For `--next` the command also says this for a pool that has
delegators who together hold nothing; `cardano-cli` prints an empty schedule for such a pool.

## KES Key Rotation

KES keys must be rotated before they expire. A key issued at period `N` is valid for periods `N` through `N + 61` (`maxKESEvolutions = 62`). At 129,600 slots per period and 1-second slots, that is roughly **93 days**.

### When to rotate

Check where you stand at any time:

```bash
dugite-cli query kes-period-info \
  --op-cert-file opcert.cert \
  --socket-path ./node.sock \
  --testnet-magic 1
```

Run it against a node that is in sync: the answer is relative to the node's tip.

Plan the rotation about two weeks before the expiry period. Missing it is not a soft failure: once the current KES period reaches `startPeriod + 62`, the node can no longer sign headers and the pool stops producing blocks.

### What the node tells you

A node with forging keys exports the KES periods while it runs, also while it is syncing:

| Metric | Meaning |
|---|---|
| `dugite_kes_current_period` | The KES period of the current slot |
| `dugite_kes_remaining_periods` | Periods until the key expires, the current one included. 0 means that no block is forged |
| `dugite_opcert_start_kes_period` | The period the operational certificate starts in |
| `dugite_opcert_expiry_kes_period` | The first period in which the key signs nothing |

With `--compat-metrics` the same four are exported under cardano-node's names (`cardano_node_metrics_remainingKESPeriods_int` and so on). A relay exports none of them and is never warned.

The log says the same:

- From 7 periods left on, one `WARN` line when each period begins: `The KES key expires in N KES periods`.
- One `WARN` line when the last period begins: `The KES key is in its LAST period`.
- An `ERROR` line (`TraceNodeCannotForge`) every ten minutes while the key has expired, or while the operational certificate is not valid yet (its `--kes-period` is later than the current period). No block is forged in either state.

An example alert rule for Prometheus, a week and a half before the end and again when forging has stopped:

```yaml
- alert: DugiteKesKeyExpiresSoon
  expr: dugite_kes_remaining_periods <= 7
  for: 10m
  labels:
    severity: warning
  annotations:
    summary: "The KES key of {{ $labels.instance }} expires in {{ $value }} KES periods"

- alert: DugiteKesKeyCannotSign
  expr: dugite_kes_remaining_periods == 0
  for: 2m
  labels:
    severity: critical
  annotations:
    summary: "{{ $labels.instance }} forges no blocks: its KES key has expired or its certificate is not valid yet"
```

The repository's `config/monitoring/prometheus-alerts.yml` has both.

### A pool that cannot lead

A producer whose pool can lead no slot says so once at `INFO`, with the reason, and again when the reason changes:

- the pool is not registered on this chain (it never was, or it has retired);
- the pool is registered and has no stake in the epoch's distribution (a delegation counts from the second epoch boundary after it);
- the ledger has no stake distribution for the epoch yet.

`dugite_leader_checks_total` stands still in that time. When the pool has stake again, one more line says that it can lead.

### Rotation procedure

1. Generate new KES keys:
   ```bash
   dugite-cli node key-gen-KES \
     --verification-key-file kes-new.vkey \
     --signing-key-file kes-new.skey
   ```

2. Issue a new operational certificate with the new KES key (on the air-gapped machine, where `cold.skey` lives):
   ```bash
   dugite-cli node issue-op-cert \
     --kes-verification-key-file kes-new.vkey \
     --cold-signing-key-file cold.skey \
     --operational-certificate-issue-counter-file opcert.counter \
     --kes-period <current-kes-period> \
     --out-file opcert-new.cert
   ```

   `issue-op-cert` increments the counter file in place. Carry the **updated** `opcert.counter` back to the air-gapped store — with an old counter file the next certificate can get a number below the chain's, which the network rejects.

3. Copy `kes-new.skey` and `opcert-new.cert` to the block producer, replace the live files, and send `SIGHUP` or restart:
   ```bash
   cp kes-new.skey kes.skey
   cp opcert-new.cert opcert.cert
   # Send SIGHUP, or restart the node (SIGTERM, never SIGKILL — see the warning below)
   ```

4. Confirm the new cert took effect:
   ```bash
   dugite-cli query kes-period-info --op-cert-file opcert.cert --socket-path ./node.sock --testnet-magic 1
   ```

   The node also logs the operational certificate sequence number and KES period at startup.

### Practicalities

- **A `SIGHUP` is enough.** It re-reads the key and the certificate, as described [above](#standby-producers-switching-forging-with-sighup). Replace both files first: with only one of them new they do not match, and nothing changes. If you restart instead, choose a time in which you are not expected to be leader.
- **Stop with `SIGTERM`, never `SIGKILL`.** A hard kill can leave the ImmutableDB's active-chunk index unflushed. The node reconciles this at open, but a clean shutdown avoids the recovery path entirely.
- **The counter is the state that matters.** KES keys are cheap to regenerate; a desynchronised issue counter is what actually locks you out. Back up `opcert.counter` alongside the cold key.
- **Rotate the KES key, not the VRF key.** VRF keys are permanent — regenerating one changes your leader schedule and effectively orphans the pool's registration.

### A Certificate with a Wrong Counter

Each operational certificate carries a counter. A block is valid only if its certificate's counter is equal to the one the chain holds for your pool, or one higher. The chain takes over the counter of each of your blocks. A pool that has no counter on the chain yet counts as 0.

`issue-op-cert` puts the number from the counter file into the certificate and raises the number in the file by one. So if you issue two certificates and never make a block with the first, the second is two above the chain and every block made with it is refused. A counter file from an old backup can give a number that is too low.

The node checks its own blocks before it stores or announces them. It logs a refused one as an `ERROR`, counts it in `dugite_forge_failures_total`, and goes on with the next slot:

```
TraceForgedInvalidBlock: forged block refused — NOT announced: Operational cert counter over-incremented: got 2, last seen 0 (max increment is 1)
```

If the counter is too low, the reason begins with `Operational cert sequence number regression`. Other reasons after `NOT announced:` have nothing to do with the counter. Every slot your pool leads is lost until the certificate is replaced:

1. Read the chain's counter, on a node that is at the tip:
   ```bash
   dugite-cli query kes-period-info \
     --op-cert-file opcert.cert \
     --socket-path ./node.sock \
     --testnet-magic 1
   ```
   `qKesNodeStateOperationalCertificateNumber` is the chain's counter, `qKesOnDiskOperationalCertificateNumber` the certificate's. The first is `null` if the chain has none for your pool.

2. Write a new counter file, on the air-gapped machine. The value is the chain's counter plus one, or 0 if it was `null`:
   ```bash
   dugite-cli node new-counter \
     --cold-verification-key-file cold.vkey \
     --counter-value <chain-counter-plus-one> \
     --operational-certificate-issue-counter-file opcert.counter
   ```
   This replaces the file.

3. Follow the [rotation procedure](#rotation-procedure) with this counter file, and run `issue-op-cert` **once**. If you have to run it again before the pool has made a block with the certificate, write the counter file again first.

4. Run the command of step 1 with the new certificate. The line on the counter must begin with `✓`. If the chain has no counter for your pool, it says `No blocks minted so far` instead, and that is no error here.

## Security Recommendations

- Keep cold keys on an air-gapped machine. They are only needed to issue new operational certificates.
- Restrict access to the block producer machine. Only your relay nodes should be able to connect.
- Monitor your pool's block production. Use the [Prometheus metrics endpoint](./monitoring.md) to track `dugite_blocks_forged_total` (blocks *this node minted*) alongside `dugite_leader_checks_total` and `dugite_forge_failures_total`. `dugite_blocks_applied_total` counts every block applied from any source, so it tells you nothing about your own forging.
- Set up KES key rotation reminders well before expiry (2 weeks in advance is a good practice).
- Use firewalls to ensure the block producer is not reachable from the public internet.

## Snapshot Recovery & Block Forging Readiness

When a block producer starts up, several subsystems must be initialized before it can begin forging blocks. The path to readiness depends on how the node was bootstrapped.

### Epoch Nonce

The epoch nonce is critical for VRF leader election. It is serialized in the ledger snapshot alongside the consensus state (`epoch_nonce`, `evolving_nonce`, `candidate_nonce`, `last_epoch_block_nonce`), so it is immediately authoritative after a snapshot load or Mithril import — matching the Haskell cardano-node's treatment of `praosStateEpochNonce`. Forging is enabled as soon as the node catches up to the chain tip and its pool has non-zero stake in the "set" snapshot; no additional epoch boundary is required.

### Pool Stake Reconstruction

On startup, after loading a ledger snapshot, the node rebuilds the stake distribution from the UTxO store to ensure consistency:

1. It adds up the stake of every credential from the UTxO store, and compares it with the stake in the ledger snapshot. If they differ, [the start stops](../reference/troubleshooting.md#the-start-stops-the-stake-is-not-that-of-the-utxo-set).
2. `recompute_snapshot_pool_stakes()` updates the mark/set/go snapshots so that the "set" snapshot (used for leader election) reflects the rebuilt distribution.

This runs automatically when the UTxO store is non-empty. After completion, the node logs the pool's stake in the "set" snapshot:

```
Block producer: pool stake in 'set' snapshot (used for leader election)
  pool_id=<hash>, pool_stake_lovelace=<n>, total_active_stake_lovelace=<n>, relative_stake=<f>
```

If your pool shows zero stake after startup, verify:

- The pool registration certificate transaction is confirmed on-chain.
- At least one stake address is delegated to the pool and that delegation is confirmed.
- The UTxO store was properly attached (the node logs `Rebuilding stake distribution from UTxO store` on startup).
- The "set" snapshot epoch is recent enough to include your pool's registration and delegation.

## Epoch Numbering

Each network has its own epoch length defined in the Shelley genesis configuration:

| Network  | `epoch_length` | Approximate Duration |
|----------|---------------|----------------------|
| Mainnet  | 432,000       | 5 days               |
| Preview  | 86,400        | 1 day                |
| Preprod  | 432,000       | 5 days               |

When a ledger snapshot is loaded, the node recalculates the current epoch from the tip slot using the genesis parameters. If the snapshot was saved with incorrect epoch parameters (for example, using mainnet's default 432,000 instead of preview's 86,400), the epoch number baked into the snapshot will be wrong. The node detects this automatically and corrects it:

```
Snapshot epoch differs from computed epoch — correcting
  snapshot_epoch=<wrong>, correct_epoch=<right>, tip_slot=<slot>
```

Without this correction, `apply_block` would attempt to process hundreds of spurious epoch transitions, and the stake snapshots would land at wrong epochs, causing `pool_stake=0` for block producers.

## Fork Recovery

When a block producer forges a block but another pool wins the slot battle (their block is adopted by the network instead), the forged block becomes orphaned. Dugite detects this situation during chain synchronization and recovers automatically.

### How Fork Detection Works

During ChainSync, the node presents historical chain points (up to 10 ancestors, walked backwards through the volatile DB) to the upstream peer. If the local tip is an orphaned forged block that the peer does not recognize, the ancestor blocks provide fallback intersection points.

### Recovery Cases

**Case A: Full Reset.** The intersection falls back to Origin despite having a non-trivial ledger tip. This means no peer recognizes any of the node's chain points. The node:

1. Clears the volatile DB.
2. Rolls back the ledger state to Origin.
3. Disables strict VRF verification (so replay can proceed without rejecting blocks due to stale nonce).
4. Reconnects and replays from the ImmutableDB.

**Case B: Targeted ImmutableDB Replay.** The intersection is behind the ledger tip but not at Origin. The node:

1. Clears the volatile DB.
2. Detaches the LSM UTxO store (switches to fast in-memory replay).
3. Replays the ImmutableDB from genesis up to the intersection slot.
4. Reattaches the UTxO store and resumes syncing from the canonical chain.

In both cases, orphaned forged blocks are not propagated to downstream peers. The node resumes normal operation on the canonical chain after recovery completes.

## Troubleshooting Block Producer Issues

### "Block producer has ZERO stake"

```
Block producer has ZERO stake in 'set' snapshot — will not be elected slot leader.
```

This warning appears at startup when the "set" snapshot contains no stake for your pool. Possible causes:

- **Pool not registered:** Submit a pool registration certificate transaction and wait for it to be confirmed.
- **No delegations:** At least one stake address must delegate to the pool. Submit a delegation certificate and wait for confirmation.
- **Snapshot too old:** The "set" snapshot reflects stake from two epoch boundaries ago. A newly registered pool must wait 2 epoch transitions before appearing in the "set" snapshot.
- **UTxO store not attached:** If the node started without a UTxO store, stake reconstruction is skipped. Check for the `Rebuilding stake distribution from UTxO store` log message.

### "VRF leader eligibility check failed"

VRF leader check failures during the first few epochs after a full replay are non-fatal and expected. The mark/set/go snapshot rotation means the "set" snapshot needs up to 3 epoch transitions to stabilize with correct stake distributions derived from the replayed state. During this window:

- The node may compute incorrect leader eligibility for some slots.
- Your pool may miss some leader slots — this is temporary and self-correcting.

### Pool Registered but No Forge Attempts

If your pool is registered on-chain but the node never logs any forge attempts:

1. **Check the "set" snapshot log:** Look for the startup message `Block producer: pool stake in 'set' snapshot`. Verify that `pool_stake_lovelace` is greater than zero.
2. **Check the "set" snapshot availability:** If you see `Block producer: no 'set' snapshot available — leader election disabled until epoch transition`, the node has not yet completed enough epoch transitions. Wait for at least 2 epoch boundaries.
3. **Verify key files:** Ensure `--shelley-kes-key`, `--shelley-vrf-key`, and `--shelley-operational-certificate` are all provided and point to valid files. Without all three, the node runs in relay-only mode.
4. **Check KES period:** If the KES key has expired (current KES period exceeds the operational certificate's start period plus `maxKESEvolutions`), rotate the KES key and issue a new operational certificate.

### macOS App Nap (macOS only)

macOS can suspend background processes via "App Nap" to save power. A suspended node misses every leader slot during the freeze window. Wrap the node in `caffeinate` to prevent this:

```bash
caffeinate -dimsu dugite-node run \
  --config config.json \
  --topology topology.json \
  --database-path ./db \
  --socket-path ./node.sock \
  --shelley-kes-key kes.skey \
  --shelley-vrf-key vrf.skey \
  --shelley-operational-certificate opcert.cert
```

The `-dimsu` flags prevent disk-idle, display, idle, system, and user-idle sleep from suspending the process. Required for reliable block production on macOS development machines.

## Complete Deployment

A full stake pool deployment consists of one block producer and one or more relay nodes working together:

```mermaid
graph TB
    subgraph Public Network
        Peers["Cardano Peers"]
    end

    subgraph Your Infrastructure
        subgraph Relay Tier
            R1["Relay 1<br/>Port 3001<br/>Public IP"]
            R2["Relay 2<br/>Port 3001<br/>Public IP"]
        end

        subgraph Private Network
            BP["Block Producer<br/>Port 3001<br/>Private IP<br/>KES + VRF + OpCert"]
        end
    end

    Peers <-->|N2N| R1
    Peers <-->|N2N| R2
    R1 <-->|Private| BP
    R2 <-->|Private| BP
```

### Deployment Checklist

1. **Set up relay nodes** ([Relay Node guide](./relay.md))
   - Install Dugite on relay machines
   - Import Mithril snapshot for fast initial sync
   - Configure relay topology with bootstrap peers and BP as local root
   - Open port 3001 to the public
   - Start relay nodes and verify they sync to tip

2. **Set up the block producer** (this page)
   - Install Dugite on the BP machine
   - Import Mithril snapshot
   - Generate cold keys, VRF keys, and KES keys
   - Issue an operational certificate
   - Configure BP topology with relays as local roots (no public peers)
   - Restrict firewall to relay IPs only
   - Start the BP node with `--shelley-kes-key`, `--shelley-vrf-key`, `--shelley-operational-certificate`

3. **Register the stake pool** on-chain (requires a transaction with pool registration certificate)

4. **Verify block production**
   - Confirm sync progress is 100% on all nodes
   - Check `dugite_peers_connected` metrics on relays and BP
   - Monitor `dugite_blocks_forged_total` metric on the BP after epoch transition
   - Set up [monitoring](./monitoring.md) and KES rotation reminders
