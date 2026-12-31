# Networking

Dugite implements the full Ouroboros network protocol stack, supporting both Node-to-Node (N2N) and Node-to-Client (N2C) communication.

## Protocol Stack

```mermaid
flowchart TB
    subgraph N2N ["Node-to-Node (TCP)"]
        HS[Handshake V14/V15]
        CSP[ChainSync<br/>Headers]
        BFP[BlockFetch<br/>Block Bodies]
        TX[TxSubmission2<br/>Transactions]
        KA[KeepAlive<br/>Liveness]
    end

    subgraph N2C ["Node-to-Client (Unix Socket)"]
        HSC[Handshake]
        LCS[LocalChainSync<br/>Block Delivery]
        LSQ[LocalStateQuery<br/>Ledger Queries]
        LTS[LocalTxSubmission<br/>Submit Transactions]
        LTM[LocalTxMonitor<br/>Mempool Queries]
    end

    MUX[Multiplexer] --> N2N
    MUX --> N2C
```

## Relay Node Architecture

```mermaid
flowchart TB
    subgraph Inbound ["Inbound Connections"]
        IN1[Peer A] -->|N2N| MUX_IN[Multiplexer]
        IN2[Peer B] -->|N2N| MUX_IN
        IN3[Wallet] -->|N2C| MUX_N2C[N2C Server]
    end

    subgraph Outbound ["Outbound Connections"]
        MUX_OUT[Multiplexer] -->|ChainSync| PEER1[Bootstrap Peer]
        MUX_OUT -->|BlockFetch| PEER1
        MUX_OUT -->|TxSubmission| PEER1
    end

    subgraph Core ["Node Core"]
        PM[Peer Manager<br/>Cold→Warm→Hot]
        MP[Mempool<br/>Tx Validation]
        CDB[(ChainDB)]
        LS[Ledger State]
        CONS[Consensus<br/>Ouroboros Praos]
    end

    MUX_IN -->|ChainSync| CDB
    MUX_IN -->|BlockFetch| CDB
    MUX_IN -->|TxSubmission| MP
    MUX_N2C -->|LocalStateQuery| LS
    MUX_N2C -->|LocalTxSubmission| MP
    MUX_N2C -->|LocalTxMonitor| MP

    PEER1 -->|blocks| CDB
    CDB --> LS
    LS --> CONS
    PM -->|manage| MUX_OUT
    PM -->|manage| MUX_IN
```

## Node-to-Node (N2N) Protocol

N2N connections use TCP and carry multiple mini-protocols over a multiplexed connection.

### Handshake (V14/V15)

The N2N handshake negotiates the protocol version and network parameters:
- Protocol version V14 (Plomin HF) and V15 (SRV DNS support)
- Network magic number
- Diffusion mode: `InitiatorOnly` or `InitiatorAndResponder`
- Peer sharing flags

### ChainSync

The ChainSync mini-protocol synchronizes block headers between peers:

- **Client mode:** Requests headers sequentially from a peer to track the chain
- **Server mode:** Serves headers to connected peers, with per-peer cursor tracking

Key messages:
- `MsgFindIntersect` — Find a common chain point
- `MsgRequestNext` — Request the next header
- `MsgRollForward` — Header delivered
- `MsgRollBackward` — Chain reorganization
- `MsgAwaitReply` — Peer has no new headers (at tip)

### BlockFetch

The BlockFetch mini-protocol retrieves block bodies by hash:

- **Client mode:** Requests ranges of blocks from peers
- **Server mode:** Serves blocks to peers, validates block existence before serving

Key messages:
- `MsgRequestRange` — Request blocks in a slot range
- `MsgBlock` — Block delivered
- `MsgNoBlocks` — Requested blocks not available
- `MsgBatchDone` — End of batch

### TxSubmission2

The TxSubmission2 mini-protocol propagates transactions between peers:

- Bidirectional handshake (`MsgInit`)
- Flow-controlled transaction exchange with ack/req counts
- Inflight tracking per peer
- Mempool integration for serving transaction IDs and bodies
- Backpressure: a transaction a peer delivers while the mempool is full is held, not dropped.
  The inbound side asks that peer for nothing more, and acknowledges none of the batch, until the
  transaction has been admitted (or rejected by the ledger, judged again against the ledger as it
  is once there is room). This is what `cardano-node` does while `mempoolAddTxs` blocks; the peer
  is idle meanwhile, a state with no protocol timeout.

### KeepAlive

The KeepAlive mini-protocol checks that a connection is alive. The client sends a ping 10 seconds after the answer to the last one. A ping that is not answered within 60 seconds ends the connection. The server ends it when no ping comes for 97 seconds.

### PeerSharing

The PeerSharing mini-protocol enables gossip-based peer discovery. Peers exchange addresses of other known peers to help the network self-organize.

## Node-to-Client (N2C) Protocol

N2C connections use Unix domain sockets and serve local clients (wallets, CLI tools). The N2C handshake supports versions 23 and 24, the ones cardano-node 12.0.1 offers; clients built before cardano-node 10.7.0 can connect to neither.

### LocalStateQuery

Supports the Shelley BlockQuery tags of cardano-node 12.0.1 (0-41) plus cross-era queries, providing full compatibility with cardano-node. The query protocol uses an acquire/query/release pattern:

1. `MsgAcquire` — Lock the ledger state at the current tip, at the immutable tip, or at another block of the volatile window (the last *k* blocks and the one before them)
2. `MsgQuery` — Execute queries against the locked state
3. `MsgRelease` — Release the lock

A point before the window is refused as too old, any other point that is not in it as not on the chain, and the client can acquire again. The immutable tip can be acquired at any time, except when the node had to start the window anew at a later block. That happens after a fault: a rollback deeper than the window, a gap in the stored blocks that had to be bridged, a stored block that the node rejects when it starts, or a ledger that was found apart from the changes recorded for its last blocks. Then the immutable tip and the blocks before the new start are refused as too old, where cardano-node would answer, until *k* blocks have followed.

What a client has acquired it keeps until it releases it or disconnects, also when the node switches to another fork meanwhile: the ledger state and the UTxO set. A local client that never releases its state costs the node memory for the state and keeps old store files on disk, because they are not freed while they can still be read.

A client may have to wait for `MsgAcquired`. The state is built when a client asks for it, and only between two blocks: at an epoch boundary the client waits until the boundary's block is applied, which takes several seconds on mainnet, and during a fork switch until the ledger is on the new chain. A client that has waited 30 seconds for the ledger to arrive at a block is refused: the node closes its connection, and it can connect and try again.

All BlockQuery messages are wrapped in the Hard Fork Combinator (HFC) envelope. Results from era-specific `BlockQuery` tags are returned inside an `array(1)` success wrapper, while `QueryAnytime` and `QueryHardFork` results are returned unwrapped.

#### Shelley BlockQuery Tags 0-38

| Tag | Query | Description |
|-----|-------|-------------|
| 0 | GetLedgerTip | Current slot, hash, and block number |
| 1 | GetEpochNo | Active epoch number |
| 2 | GetCurrentPParams | Live protocol parameters (positional `array(31)` CBOR encoding matching Haskell `ConwayPParams EncCBOR`) |
| 3 | GetProposedPParamsUpdates | Proposed parameter updates (empty map in Conway) |
| 4 | GetStakeDistribution | Pool stake distribution with pledge |
| 5 | GetNonMyopicMemberRewards | Estimated rewards per pool for given stake amounts |
| 6 | GetUTxOByAddress | UTxO set filtered by address (Cardano wire format `Map<[tx_hash, index], {0: addr, 1: value, 2: datum}>`) |
| 7 | GetUTxOWhole | Entire UTxO set (expensive; used by testing tools) |
| 8 | DebugEpochState | Simplified epoch state summary (treasury, reserves, active stake totals) |
| 9 | GetCBOR | Meta-query that wraps the result of an inner query in CBOR `tag(24)`, returning raw bytes |
| 10 | GetFilteredDelegationsAndRewardAccounts | Delegation targets and reward balances for a set of stake credentials |
| 11 | GetGenesisConfig | System start, epoch length, slot length, and security parameter |
| 12 | DebugNewEpochState | Simplified new epoch state summary (epoch number, block count, snapshot state) |
| 13 | DebugChainDepState | Chain-dependent state summary (last applied block, operational certificate counters) |
| 14 | GetRewardProvenance | Not supported: answered with an error |
| 15 | GetUTxOByTxIn | UTxO set filtered by transaction inputs |
| 16 | GetStakePools | Set of all registered pool key hashes |
| 17 | GetStakePoolParams | Registered pool parameters (owner, cost, margin, pledge, relays, metadata) |
| 18 | GetRewardInfoPools | `(RewardParams, Map pool RewardInfoPool)`: `nOpt`, `a0`, the reward pot and total stake, then per registered pool its stake, pledge, owner stake, cost, margin and a performance estimate (`Double`) |
| 19 | GetPoolState | `QueryPoolStateResult` encoded as `array(4)`: `[poolParams, futurePoolParams, retiring, deposits]` |
| 20 | GetStakeSnapshots | Mark/set/go stake snapshots used for leader schedule calculation |
| 21 | GetPoolDistr | Pool stake distribution with VRF verification key hashes |
| 22 | GetStakeDelegDeposits | Deposit amounts per registered stake credential |
| 23 | GetConstitution | Constitution anchor (URL + hash) and optional guardrail script hash |
| 24 | GetGovState | `ConwayGovState` encoded as `array(7)` CBOR: active proposals, committee state, constitution, current/previous protocol parameters, future parameters, and DRep pulse state |
| 25 | GetDRepState | Registered DReps with their delegation counts and deposit balances (supports credential filter) |
| 26 | GetDRepStakeDistr | Total delegated stake per DRep (lovelace) |
| 27 | GetCommitteeMembersState | Constitutional committee members, iterating `committee_expiration` entries with `hot_credential_type` for each member |
| 28 | GetFilteredVoteDelegatees | Vote delegation map per stake credential |
| 29 | GetAccountState | Treasury and reserves balances |
| 30 | GetSPOStakeDistr | Per-pool stake distribution filtered by a set of pool IDs |
| 31 | GetProposals | Active governance proposals with optional governance action ID filter |
| 32 | GetRatifyState | Enacted and expired proposals along with the `ratify_delayed` flag |
| 33 | GetFuturePParams | Pending protocol parameter changes scheduled for the next epoch (if any) |
| 34 | GetLedgerPeerSnapshot | SPO relay addresses weighted by relative stake, used for P2P ledger-based peer discovery |
| 35 | QueryStakePoolDefaultVote | Default vote per pool derived from its DRep delegation (AlwaysAbstain, AlwaysNoConfidence, or specific DRep vote) |
| 36 | GetPoolDistr2 | Extended pool distribution including `total_active_stake` alongside per-pool entries |
| 37 | GetStakeDistribution2 | Extended stake distribution including `total_active_stake` |
| 38 | GetMaxMajorProtocolVersion | Maximum supported major protocol version — sourced from the loaded network's protocol-version config, not hardcoded (currently 10 on mainnet, 11 on preview) |

#### Cross-Era Queries

In addition to the Shelley BlockQuery tags, the following queries operate outside the HFC era-specific envelope:

| Query | Description |
|-------|-------------|
| GetCurrentEra | Active era (Byron through Conway) |
| GetChainBlockNo | Current chain height, `WithOrigin` encoded as `[1, blockNo]` for `At` or `[0]` for `Origin` |
| GetChainPoint | Current tip point, encoded as `[]` for `Origin` or `[slot, hash]` for a specific point |
| GetSystemStart | Network genesis time as `UTCTime` encoded `[year, dayOfYear, picosOfDay]` |
| GetEraHistory | Indefinite array of `EraSummary` entries (Byron `safe_zone = k*2`, Shelley+ `safe_zone = 3k/f`) |

#### CBOR Encoding Notes

- **PParams** are encoded as a positional `array(31)` with integer keys 0-33, matching Haskell's `EncCBOR` instance (not JSON string keys).
- **CBOR Sets** (e.g., pool IDs, stake key owners) use `tag(258)` and elements must be sorted for canonical encoding.
- **Value encoding**: plain integer for ADA-only UTxOs, `[coin, multiasset_map]` for multi-asset UTxOs.

### LocalTxSubmission

Submits transactions from local clients to the node's mempool:

| Message | Description |
|---------|-------------|
| `MsgSubmitTx` | Submit a transaction (era ID + CBOR bytes) |
| `MsgAcceptTx` | Transaction accepted into mempool |
| `MsgRejectTx` | Transaction rejected with reason |

Submitted transactions undergo both Phase-1 (structural) and Phase-2 (Plutus script) validation before mempool admission.

When the mempool has no room the client simply waits, as with `cardano-node`: nothing is sent
until the transaction is admitted (`MsgAcceptTx`) or the ledger rejects it (`MsgRejectTx`). Waiting
submitters queue in arrival order, and a local client is served ahead of the peers queued behind
another peer's transaction. The UTxO-RPC `SubmitTx` waits the same way.

### LocalTxMonitor

Monitors the transaction mempool:

| Message | Description |
|---------|-------------|
| `MsgAcquire` | Acquire a mempool snapshot |
| `MsgHasTx` | Check if a transaction is in the mempool |
| `MsgNextTx` | Get the next transaction from the mempool |
| `MsgGetSizes` | Get mempool capacity, size, and transaction count |

## P2P Networking

Dugite implements the full Ouroboros P2P peer selection governor, enabled by default (`EnableP2P: true`). The governor manages peer connections through a target-driven state machine that continuously maintains optimal connectivity.

### Diffusion Mode

The `DiffusionMode` config field controls how the node participates in the network:

- **`InitiatorAndResponder`** (default) — The node opens a listening port and accepts inbound N2N connections from other peers, in addition to making outbound connections. This is the correct mode for relays and for block producers.
- **`InitiatorOnly`** — The node only makes outbound connections and never opens a listening port. This is for a node that only follows the chain, such as one behind a wallet. **Do not use it for a block producer.** Blocks are pulled: a relay fetches them from the producer as a client, and a node in this mode tells its peers that they cannot do that. cardano-node then never fetches from it. See [how to protect a block producer](../running/block-producer.md#block-producer-topology) instead.

### Peer Sharing

The PeerSharing mini-protocol enables gossip-based peer discovery. The node exchanges addresses of known routable peers with the peers that have it enabled too: the two sides agree on it in the handshake, and without that agreement the node does not ask a peer, and disconnects one that asks.

Peer sharing behaviour is auto-configured by default:
- **Relays** — Peer sharing is enabled, allowing the node to both request and serve peer addresses.
- **Block producers** — Peer sharing is disabled (when `--shelley-kes-key` is provided) to avoid leaking the BP's network position.

Override with the `PeerSharing` config field (`true`/`false`) if needed.

The setting also feeds the Genesis Honest-Availability-Assumption: a node with peer sharing off,
no ledger peers and no bootstrap peers is `LocalRootsOnly`, and is trusted while every outbound
peer it has established is a `trustable` local root (see
[Genesis support](genesis-support.md)).

Each request is answered with at most 10 addresses, the same ones for about 14 minutes. Only
peers that the node has reached itself, and that have not failed since, are shared:

- Local roots with `advertise: true`. One that dialled this node from the address in the topology
  counts as reached.
- Peers that are in no other source: those learned from other peers, of which there are none until
  the node asks for addresses, and those that first dialled this node, once it has reached them.

Local roots with `advertise: false`, bootstrap peers and ledger peers are not shared, nor are peers
that only dialled this node. Unlike cardano-node, public roots are not shared even with
`advertise: true`.

`advertise: false` hides the IP address of the local root at every port, except for a local root
with `advertise: true` at exactly that address and port. A `SIGHUP` changes the flags at once. An
address stays hidden after the root is taken out of the topology or its name moves to another
address, until a restart. While the name of a hidden local root has not resolved yet, only
local roots with `advertise: true` are shared, because any other peer could be the hidden one.

The PeerSharing protocol filters out non-routable addresses (RFC1918, CGNAT, loopback, link-local, IPv6 ULA) before sharing.

## Peer Manager

The peer manager (`crates/dugite-network/src/peer/manager.rs`) classifies peers into four
temperature states, mirroring Haskell's `PeerStatus` (`Cold < Cooling < Warm < Hot`):

- **Cold** — Known but not connected; candidate for promotion
- **Cooling** — Cold in effect but the connection still lingers (the governor's analogue of the
  connection manager's `TerminatingState` — dugite's version of TCP `TIME_WAIT`). Not eligible
  for re-promotion until it transitions to `Cold`.
- **Warm** — TCP connected, keepalive running, but not actively syncing
- **Hot** — Fully active with ChainSync, BlockFetch, and TxSubmission2

### Peer Lifecycle

```mermaid
stateDiagram-v2
    [*] --> Cold: Discovered
    Cold --> Warm: TCP connect + handshake
    Warm --> Hot: Mini-protocols activated
    Hot --> Warm: Demotion (poor performance / churn)
    Warm --> Cold: Disconnection / backoff
    Hot --> Cooling: Forceful disconnect
    Cooling --> Cold: Cooldown elapsed
```

### Peer Sources

Peers enter the Cold pool from four sources:

| Source | Description |
|--------|-------------|
| **Topology** | Bootstrap peers, local roots, and public roots from the topology file |
| **DNS** | A/AAAA resolution of hostname-based topology entries |
| **Ledger** | SPO relay addresses from pool registration certificates (after `useLedgerAfterSlot`) |
| **PeerSharing** | Addresses received via the gossip protocol from connected peers |

### Peer Selection

Which peer is promoted, demoted or forgotten follows cardano-node's policies: at the tip a hot
peer keeps its place by delivering headers and blocks first, while syncing by the bytes fetched
from it, and every other choice is a weighted draw. Latency plays no part. See
[P2P Governor](./p2p-governor.md#which-peer-is-taken).

`PeerManager` also tracks a per-peer EWMA
**fetch bandwidth** ("GSV"/"fetchyness", bytes/sec from completed BlockFetch ranges). This is
what the single-fetcher BlockFetch worker uses to pick the fastest peer during bulk sync — see
[Sync Pipeline](./sync-pipeline.md).

### Failure Handling

- **Exponential backoff** after a failed dial: 5s → 10s → 20s → 40s → 80s → 160s (capped), with ±2s random fuzz
- **Fixed delay** after an established connection has failed: 10 s plus 0.1 to 4 s, however often it happens. The
  10 s are longer if the node had already ended ChainSync with this peer: 180 s if the peer rolled back to before the
  last common block, 120 s if there is no common block in the last *k* or the node's own chain stood still too long
- **Forgotten peers**: at the sixth failure with no clearing of the count in between a peer is removed from the
  peer table, except local and public roots
- **Failure count**: not decayed with time; cleared 120 s after the peer is made hot, unless it fails first

### The Source Address of a Dial

A node in `InitiatorAndResponder` mode dials from its listen address (`--host-addr`, `--port`), so that the peer
sees the address it has in its topology. If such a dial fails, it is not repeated from another port: the peer would
take us for an unknown node. The next attempt comes after the delay above, as in cardano-node.

- **Several network interfaces:** with a specific listen IP the node reaches only the peers that are routed from
  that address. Listen on `0.0.0.0` (or `::`) and the system picks the right source address for each peer. A failed
  dial names its source: `connect to ... failed: ... (dialled from 10.0.0.5:3001)`, at Info for local roots and at
  Debug for others. `delay_secs` in that line is the wait before the next attempt, random part included, and
  `failures` the number of failures in a row. The line about a lost connection has both too
- **A loopback listen address, or a peer of the other IP version:** the system picks the source port, and such peers
  take this node for an unknown peer. The log says so once, at WARN for a loopback address and at Info otherwise. With
  a loopback address cardano-node reaches no other host at all; dugite does, so that a local node can sync
- **A listen address that the host has lost**, for example a failover address: every dial fails, as in cardano-node.
  The log has a WARN, `The node cannot dial its peers`, once a minute while it lasts, and an Info line when a dial
  from that address is possible again

### Inbound Connections

- One address may open 5 connections a minute (`PerIpRateLimitN2n`) and hold 32 (`MaxInboundPerIp`), local
  roots excepted. cardano-node has neither limit. This makes it harder to take all inbound places, not
  impossible: at the defaults 16 addresses are enough
- A peer that connects to us takes no place among the peers we choose: it does not count towards the targets
  for known, established and active peers, as in cardano-node. If we promote a peer that has a duplex
  connection with us already, that connection is used and the peer is not dialled. When we give the peer up,
  its connection stays open for it
- N2N server handles handshake, ChainSync, BlockFetch, KeepAlive, TxSubmission2, and PeerSharing
- `DiffusionMode` controls whether inbound connections are accepted

## P2P Governor

The governor runs as a tokio task on a 2-second interval, continuously evaluating peer counts against configured targets and emitting promotion/demotion/connect/disconnect actions. (Churn — periodic rotation of otherwise-healthy peers — runs on its own, much longer cadence; see below.)

### Target Counts

The governor maintains six independent target counts (matching cardano-node defaults):

| Target | Default | Description |
|--------|---------|-------------|
| `TargetNumberOfKnownPeers` | 150 | Total peers in the peer table (cold + warm + hot) |
| `TargetNumberOfEstablishedPeers` | 30 | Warm + hot peers (TCP connected) |
| `TargetNumberOfActivePeers` | 20 | Hot peers (fully syncing) |
| `TargetNumberOfKnownBigLedgerPeers` | 15 | Known big ledger peers |
| `TargetNumberOfEstablishedBigLedgerPeers` | 10 | Established big ledger peers |
| `TargetNumberOfActiveBigLedgerPeers` | 5 | Active big ledger peers |

During Genesis-mode sync (`PreSyncing`/`Syncing`), a separate, smaller set of `sync_target_*`
values applies instead (active=5, established=10, known=150), concentrating the peer set on
big-ledger peers until the node catches up.

When any target is not met, the governor promotes peers to fill the deficit. When any target is exceeded, the governor demotes the surplus. Local root peers are never demoted.

### Sync-State-Aware Targeting

The governor adjusts behaviour based on sync state:
- **PreSyncing / Syncing** — Big ledger peers are prioritised for fast block download
- **CaughtUp** — Normal target enforcement with balanced peer selection

### Churn

The governor periodically rotates a subset of peers to discover better alternatives:
- **Normal (caught-up) cadence**: every 3300s (55 minutes), matching cardano-node's `ChurnIntervalNormalSecs`
- **Bulk-sync cadence**: every 900s (15 minutes) while the tip is 1000 slots or more behind the wall clock, while bootstrap peers are required, or below `CaughtUp` in Genesis mode, matching `ChurnIntervalSyncSecs` — more aggressive so peers with poor block-fetch performance are shed faster
- Both cadences are reloadable at runtime via `SIGHUP`
- Local root peers are exempt from churn
- Churn ensures the node explores the peer landscape rather than settling on suboptimal connections

See [P2P Governor](./p2p-governor.md) for the full peer-manager and governor implementation details.

### Prometheus Metrics

The P2P subsystem exports the following metrics:

| Metric | Description |
|--------|-------------|
| `dugite_diffusion_mode` | Current diffusion mode (0=InitiatorAndResponder, 1=InitiatorOnly) |
| `dugite_peer_sharing_enabled` | Whether peer sharing is active (gauge: 0 or 1) |
| `dugite_peers_cold` | Number of cold (known, unconnected) peers |
| `dugite_peers_warm` | Number of warm (established) peers |
| `dugite_peers_hot` | Number of hot (active) peers |

### Peer Discovery

Peers are discovered through multiple channels:
1. **Topology file** — Bootstrap peers, local roots, and public roots
2. **PeerSharing protocol** — Gossip-based discovery from connected peers
3. **Ledger-based discovery** — SPO relay addresses extracted from pool registration certificates

#### Ledger-Based Peer Discovery

Once the node has synced past the slot threshold configured by `useLedgerAfterSlot` in the topology file, it activates ledger-based peer discovery. This mechanism extracts SPO relay addresses directly from pool registration parameters (`pool_params`) stored in the ledger state.

The discovery process runs on a periodic 5-minute interval and works as follows:

1. **Slot check** — The current ledger tip slot is compared against `useLedgerAfterSlot`. If the topology sets this value to a negative number or omits it entirely, ledger peer discovery remains disabled.
2. **Relay extraction** — All registered pool parameters are iterated, extracting relay entries of three types:
   - `SingleHostAddr` — IPv4 address and port
   - `SingleHostName` — DNS hostname and port
   - `MultiHostName` — DNS hostname with default port 3001
3. **Sampling** — A deterministic subset (up to 20 relays) is sampled from the full relay set to avoid resolving thousands of addresses at once. The sample offset rotates based on the current slot for coverage diversity.
4. **DNS resolution** — Hostnames are resolved to socket addresses via async DNS lookup.
5. **Peer manager integration** — Resolved addresses are added as cold peers with `PeerSource::Ledger` classification, alongside existing bootstrap and public root peers.

This pass finds ordinary ledger peers only. Big ledger peers come from the governor's requests (see the P2P governor chapter).

As pool registrations change over time (new pools register, existing pools update relay addresses, pools retire), the ledger peer set evolves dynamically. This provides a protocol-native discovery mechanism that does not depend on any centralized directory.

## Block Relay

Dugite implements full relay node behavior, propagating blocks received from upstream peers to all downstream N2N connections. This ensures that blocks flow through the network without requiring every node to sync directly from the block producer.

### Broadcast Architecture

Block propagation uses a `tokio::sync::broadcast` channel with a capacity of 512 announcements
(raised from an original 64 to absorb burst fork events without triggering the receiver's lagged
path, which would otherwise hand a downstream peer an incorrect rollback point). A parallel
rollback-announcement channel has capacity 256 (raised from 16). The architecture has three
components:

1. **Sender** — The node core holds a `broadcast::Sender<BlockAnnouncement>` obtained from the N2N server at startup. When the sync pipeline processes new blocks or the forge module produces a new block, it sends an announcement containing the slot, block hash, and block number.
2. **Receivers** — Each N2N server connection spawns with its own `broadcast::Receiver` subscription. The connection handler uses `tokio::select!` to concurrently service mini-protocol messages and listen for block announcements.
3. **Delivery** — When a downstream peer is waiting at the tip (having received `MsgAwaitReply` from ChainSync), an incoming block announcement triggers a `MsgRollForward` message to that peer, along with the block header. The peer can then fetch the full block body via BlockFetch.

### Relay vs. Forger Announcements

Both synced and forged blocks flow through the same broadcast channel:

- **Synced blocks** — When the pipelined ChainSync client receives blocks from an upstream peer and the node is following the tip (strict mode), each batch's final block is announced to all downstream connections. This enables relay behavior where blocks received from one upstream peer propagate to all other connected peers.
- **Forged blocks** — When the block producer creates a new block, it is announced through the same channel after being written to ChainDB and applied to the ledger.

A parallel `broadcast::Sender<RollbackAnnouncement>` handles chain rollbacks, sending `MsgRollBackward` to downstream peers when the node's chain selection switches to a different fork.

### Lagged Receivers

If a downstream peer falls behind (e.g., slow network or processing), the broadcast channel's bounded capacity means the receiver may lag. Lagged receivers skip missed announcements and log the gap, ensuring a slow peer does not block propagation to others.

## Multiplexer

All mini-protocols run over a single TCP connection (N2N) or Unix socket (N2C), multiplexed by protocol ID:

| Protocol ID | Mini-Protocol |
|-------------|---------------|
| 0 | Handshake |
| 2 | ChainSync (N2N) |
| 3 | BlockFetch (N2N) |
| 4 | TxSubmission2 (N2N) |
| 8 | KeepAlive (N2N) |
| 10 | PeerSharing (N2N) |
| 5 | LocalChainSync (N2C) |
| 6 | LocalTxSubmission (N2C) |
| 7 | LocalStateQuery (N2C) |
| 9 | LocalTxMonitor (N2C) |

The multiplexer uses length-prefixed frames with protocol ID headers, matching the Ouroboros specification.
