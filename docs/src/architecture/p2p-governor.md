# P2P Governor

This document describes Dugite's peer management architecture, implementing the
Ouroboros P2P peer selection governor.

---

## Architecture

Two modules implement peer management in `dugite-network`:

### PeerManager (`manager.rs`)

The data layer. Tracks every known peer in a `HashMap<SocketAddr, PeerInfo>` keyed by socket
address, with `PeerInfo.state` holding each peer's temperature.

| Feature | Description |
|---|---|
| `PeerState` | `Cold < Cooling < Warm < Hot`, mirroring Haskell's `PeerStatus` — `Cooling` is a lingering-connection state between Hot and Cold (dugite's TCP `TIME_WAIT` analogue), not a fourth independent bucket |
| `PeerSource` | `Topology` (topology-file config), `Dns` (SRV/A/AAAA resolution), `Ledger` (SPO relays from `pool_params`), `PeerSharing` (gossip) |
| Big-ledger-peer / local-root tracking | Tracked as separate `HashSet<SocketAddr>` / group lists passed into the governor, not as a per-peer category enum |
| Fetch bandwidth ("GSV"/"fetchyness") | EWMA bytes/sec per peer from completed BlockFetch ranges, used to rank peers for the single bulk-sync fetch slot (see [Sync Pipeline](./sync-pipeline.md)) |
| Exponential backoff | 5s → 10s → 20s → 40s → 80s → 160s (capped) ± 2s fuzz after a failed dial |
| Fixed delay | 10 s plus 0.1 to 4 s after an established connection has failed; 120 or 180 s instead of the 10 s if the node had already ended ChainSync with the peer: see [Failure Handling](./networking.md#failure-handling) |
| Inbound connection limit | Configurable max inbound connections |
| `DiffusionMode` | InitiatorOnly / InitiatorAndResponder |
| Failure count | Not decayed with time; cleared 120 s after the peer is made hot (cardano-node's `policyClearFailCountDelay`), unless it fails first. A peer that is not a root is forgotten on its sixth failure in a row |

### Governor (`governor.rs`)

The policy layer. Its decision function is called on a 2-second `tokio::interval` in
`dugite-node`; churn timers (below) run on their own, much longer independent cadences checked on
every tick.

| Feature | Description |
|---|---|
| `PeerTargets` | root/known/established/active + BLP variants |
| Sync-state-aware target switching | A separate, smaller `sync_target_*` set applies during Genesis-mode PreSyncing/Syncing |
| Big-ledger-peer promotion priority | BLPs promoted first during sync |
| Active (hot) peer target enforcement | Promotes/demotes to meet active target |
| Established (warm+hot) target enforcement | Maintains established peer count |
| Surplus reduction | Demotes as described under [Which peer is taken](#which-peer-is-taken), local-root protected |
| Three independent churn timers | Hot churn (rotate one hot peer), cold churn (forget cold peers once the pool exceeds 150% of `max_cold`), warm churn (rotate one warm peer) |
| Default targets | active=20, established=30, known=150 (matching cardano-node) |

---

## Wiring

The governor runs inline in the main `select!` loop in `node/mod.rs` — not as a separate spawned
task. Every 2 seconds (`governor_ticker`) it:

1. Acquires a read lock on `Arc<RwLock<PeerManager>>`, snapshots local-root groups, the
   big-ledger-peer set, and the peer currently holding the BlockFetch fetch slot (so the governor
   never demotes the peer actively downloading blocks), then calls
   `governor.compute_actions_with_blp(...)`, which returns a `Vec<GovernorAction>`. Churn
   decisions are folded into this same call — there is no separate churn step.
2. `GovernorAction::PromoteToWarm(addr)` is dispatched via a background `tokio::spawn` (through
   `lifecycle.spawn_connect(...)`) so a slow TCP connect never blocks the block-processing side of
   the same `select!` loop.
   A peer that has a duplex connection with us already is not dialled: that connection is used.
3. All other actions (`PromoteToHot`, `DemoteToWarm`, `DemoteToCold`, `ForgetPeer`,
   `PeerShareRequest`, `DiscoverMore`) are fast, O(1) operations applied inline under a write lock
   on the same tick.

---

## Peer Selection State Machine

Peers progress through a formal state machine (`PeerState`, mirroring Haskell's `PeerStatus`):

```mermaid
stateDiagram-v2
    [*] --> Cold
    Cold --> Warm: TCP connect + handshake
    Warm --> Hot: Activate mini-protocols
    Hot --> Warm: Deactivate mini-protocols
    Warm --> Cold: Disconnect
    Hot --> Cooling: Forceful disconnect
    Cooling --> Cold: Cooldown elapsed
```

`Cooling` sits between `Hot`/`Warm` and `Cold` — a peer whose connection is being torn down but
hasn't fully released yet (the outbound-governor reflection of the connection manager's
`TerminatingState`, dugite's analogue of TCP `TIME_WAIT`). It is not eligible for re-promotion
until it reaches `Cold`.

---

## Target Counts

The governor maintains six independent target counts:

| Target | Default |
|---|---|
| Known peers | 150 |
| Established peers | 30 |
| Active peers | 20 |
| Known big-ledger peers | 15 |
| Established big-ledger peers | 10 |
| Active big-ledger peers | 5 |

When any target is not met, the governor attempts to satisfy the deficit.
When any target is exceeded, surplus peers are demoted.

### Which peer is taken

The choice follows cardano-node's policies (`simplePeerSelectionPolicy` in
ouroboros-network, `simpleChurnModePeerSelectionPolicy` in cardano-diffusion):

| Decision | Peer taken |
|---|---|
| Hot to warm, at the tip | The one that was first to deliver the fewest headers and blocks over the last 180 slots with one. Between equals, one that never delivered any goes first, then the one that has delivered for longest |
| Hot to warm, while syncing | The one that the fewest bytes were fetched from |
| Cold to warm | At random |
| Warm to hot | At random; one that the governor demoted from hot before is less likely |
| Warm to cold | At random; one that the governor demoted from hot before is more likely |
| Forgetting a cold peer | At random; the more often it has failed, the more likely |

Latency does not count: a peer that is near and delivers nothing useful has no
advantage. A header counts only once it has passed the full check, signatures
included, and a block only if it is the one that was asked for. dugite does not
verify the signatures of headers from before Babbage when they arrive, so those
do not count; they are met only while syncing, where the bytes decide.

A second difference from cardano-node, which counts every header it has
validated: the full check follows the chain of each ChainSync session. When a
header has to be left out (it came before the ledger could judge it, it does
not connect to the header before it, or its check did not finish), the check
has no state for the later headers of that session either, until the peer and
the node agree on a new intersection. An honest peer earns nothing for its
headers in the meantime, and ranks as one that delivers none; its blocks still
count.

Every demotion of a hot peer by these rules writes a debug line with the rule,
the score, the slot since which the peer has been delivering (it decides
between equal scores) and the peer that holds the BlockFetch slot. The churn
and the active target never take that peer.

The known, established and active targets count only peers that are not big
ledger peers, and their rules never promote a big ledger peer; big ledger
peers have their own three targets and rules (cardano-node's
`peerSelectionStateToView` builds the ordinary counts without them). A
promotion already in progress counts toward its target.

The targets in force are the sync targets while a Genesis node's ledger is
too old, the deadline targets otherwise. A SIGHUP reloads the deadline
targets: they apply at once when in force, and at CaughtUp otherwise; the
sync targets are never reloaded. cardano-node reloads no target on SIGHUP,
so this is a dugite extension.

---

## Local Root Peer Pinning

Local root peers (from `localRoots` in the topology file) have pinned targets
that override the normal target counts. Local roots are never demoted for
surplus reduction and are never churned.

---

## Churn

The governor performs periodic churn to rotate peers:

- **Deadline churn (normal mode)** — Approximately every 55 minutes, a fraction
  of established and active peers are replaced.
- **Bulk sync churn** — During active block download, churn cycles are more
  aggressive (~15 minutes) to shed peers with poor block-fetch performance.

The ordinary churn never takes out or brings in a big ledger peer; as in
cardano-node, those are churned through their own targets.

---

## Big Ledger Peer Preference During Sync

Big ledger peers are the relays of the pools that hold the top 90% of stake
(every pool, largest first, while the stake before it is at most 90%), taken
from the peer snapshot while its slot is at or past the immutable tip, and from
the immutable ledger after that. They serve as trusted anchors during bulk
block download. The governor maintains a separate target bucket for BLPs. When
`SyncState` is `Syncing` or `PreSyncing`, BLP targets take priority.

As in cardano-node's governor, big ledger peers are requested, not rebuilt:
below the known-BLP target the governor asks for `target - known` of them (the
first request at once, the next after the answer's 5 s TTL, or after
`2^min(n, 8)` s when `n` answers in a row added nothing), and above the target
it forgets cold ones, those with more failures first. Warm and hot big ledger
peers are never forgotten for being above target, and the set is never
cleared. Above the established and active big-ledger-peer targets (for
example when the sync targets give way to the caught-up ones), warm big
ledger peers are demoted to cold and hot ones to warm, as described
under [Which peer is taken](#which-peer-is-taken). While the worker has no source yet (no usable snapshot and a ledger
before `useLedgerAfterSlot`), a request returns the topology's public roots
instead, and any new one becomes a public root; a request that fails backs
off `2^min(n, 8)` s for `n` failures in a row. The requests stop only while
bootstrap peers are in use (configured, and not in Genesis mode) and the
ledger is too old, that is, the node is not `CaughtUp`
(`requiresBootstrapPeers`).
Big ledger peers and roots (local roots, configured peers, bootstrap peers)
are disjoint, as cardano-node keeps them: a peer that becomes a root, also on
a SIGHUP reload, stops being a big ledger peer, and an answer never makes a
root one; debug builds assert this after every change of either set. A
request never forgets a big ledger peer whose promotion is in progress, the
ones the same governor tick starts included. The ordinary 300 s ledger-peer
pass does not run under the sync targets, whose root-peer target is 0, so a
syncing Genesis node takes no ordinary ledger peer. Big ledger peers take the ledger-peer address checks: a relay at
the node's own address, a non-public IP or port 0 is not added.
cardano-node has no such filter; dugite keeps it because pool relays are
registered by anyone (SSRF hardening). For a devnet whose pools register
private relays, `AllowNonPublicLedgerPeers: true` turns off the non-public-IP
check for ledger and big ledger peers (the node warns at startup); the
own-address and port-0 checks stay. A relay name is looked up with the queries of the node's
listening socket's family (A for IPv4, AAAA for IPv6), each with its own 3 s
timeout, as cardano-node chooses them by its bound sockets.
A SIGHUP rereads the peer snapshot with the startup checks, but none of them
stops the node: a snapshot older than `useLedgerAfterSlot` is refused and the
current one stays, and an unusable one leaves the node without a snapshot.

---

## Thread Safety

The `PeerManager` is wrapped in `Arc<RwLock<PeerManager>>`. Each governor tick acquires a read
lock to snapshot peer state and compute `GovernorAction`s, then a separate write lock only to
apply the fast, inline actions (background connects are dispatched as their own tasks and never
hold the lock), keeping the write-lock window minimal.

---

## Files

| File | Purpose |
|---|---|
| `crates/dugite-network/src/peer/governor.rs` | Policy decisions and target enforcement |
| `crates/dugite-network/src/peer/manager.rs` | Peer state, latency and failure tracking |
| `crates/dugite-network/src/peer/selection.rs` | Which peer a decision takes |
| `crates/dugite-network/src/peer/metrics.rs` | Who delivers headers and blocks first |
| `crates/dugite-network/src/peer/discovery.rs` | Peer discovery (topology, DNS, ledger, peer-sharing) |
| `crates/dugite-node/src/node/mod.rs` | Governor tick wiring (inline in the main `select!` loop) |
| `crates/dugite-node/src/config.rs` | Topology parsing, target defaults |
