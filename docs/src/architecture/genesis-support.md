# Ouroboros Genesis Support

Dugite includes a Genesis State Machine (GSM) that tracks the node's sync progression through the Ouroboros Genesis protocol states.

## Overview

The GSM implements three states matching the Ouroboros Genesis specification:

- **PreSyncing** — Waiting for enough trusted big ledger peers (BLPs). The Historical Availability Assumption (HAA) requires a minimum number of active BLPs before sync begins.
- **Syncing** — Active block download with density-based peer evaluation. The GSM monitors chain density across peers and can disconnect peers with insufficient chain density (GDD).
- **CaughtUp** — Normal Praos operation. The node is at or near the chain tip and participates in standard consensus.

### Enabling Genesis Mode

Genesis mode is opt-in via the `--consensus-mode genesis` CLI flag:

```bash
dugite-node run \
  --consensus-mode genesis \
  --config config/preview/config.json \
  ...
```

In the default `praos` mode the state machine goes through the same states, as cardano-node's does, but there is no Limit on Eagerness, no density rule and no other Genesis constraint. The state then decides three things only:

- with `bootstrapPeers` in the topology, whether the node may use bootstrap peers and trustable local roots only (below `CaughtUp`);
- with `bootstrapPeers`, that the node is in bulk-sync mode (below `CaughtUp`);
- whether ledger snapshots wait out a random delay (once it has been in `CaughtUp`).

A Praos node that uses ledger peers or peer sharing and has no `bootstrapPeers` stays in `PreSyncing` for good, at the tip too. That is normal and restricts nothing. `praos` is the recommended mode for nodes that sync from Mithril snapshots.

### State Transitions

```mermaid
stateDiagram-v2
    [*] --> PreSyncing: no marker
    [*] --> CaughtUp: marker file present, tip fresh
    [*] --> PreSyncing: marker present but tip too old (marker deleted)
    PreSyncing --> Syncing: HAA satisfied
    Syncing --> PreSyncing: HAA lost
    Syncing --> CaughtUp: at least one peer, all idle, none with a better chain
    CaughtUp --> PreSyncing: tip becomes stale
```

The transitions are those of cardano-node 11.2.4 (`Node/GSM.hs` in ouroboros-consensus 5.5.0.0):

- Losing the HAA takes the node from `Syncing` back to `PreSyncing` at once, however recent its tip,
  and comes first when the node is caught up at the same moment.
- `CaughtUp` is entered whatever the tip's age, but never without a peer.
- After entering `CaughtUp` from `Syncing` the node stays there for at least 20 minutes. After that
  it leaves once its tip is 20 minutes old plus a random 0 to 300 seconds (drawn for each stay), or
  at once if the tip was already 20 minutes old when first looked at.

A `caught_up.marker` file is written to the database directory when the node reaches `CaughtUp` and
removed when it leaves. The startup state is chosen from the marker and the age of the current tip
(for an empty chain, the time since the system start), as in Haskell's `initializationGsmState`:

| Marker | Tip age at startup | Initial state |
|--------|---------------------|----------------|
| Absent | Any | `PreSyncing` |
| Present | Under 20 minutes | `CaughtUp` |
| Present | 20 minutes or more | `PreSyncing`, and the marker is deleted |

In `PreSyncing` the node selects at most k blocks past its immutable tip. A node started from a
Mithril snapshot in Genesis mode has no marker, so it stops there until the HAA holds, as
cardano-node does. Give such a node ledger peers and a recent `peerSnapshotFile`, so that it finds
big ledger peers at once, or run it in the default `praos` mode.

Blocks the Limit on Eagerness keeps from being selected stay stored. Chain selection looks at them
again when the head of the LoE fragment changes in `Syncing`, and when the node starts in or enters
`CaughtUp`, where the LoE is off.

### The Historical Availability Assumption (HAA) in detail

`PreSyncing → Syncing` is gated by `haa_satisfied()`, which is a four-way case split (not a
single "enough BLPs" check), mirroring Haskell's `outboundConnectionsState` (cardano-diffusion
1.4.1.0, the version cardano-node 11.2.4 uses) over the association mode, the bootstrap-peers
setting and the consensus mode.

The **association mode** is derived from the configuration, as Haskell's `readAssociationMode`
derives it. A node is `LocalRootsOnly` when all three of these hold, and `Unrestricted`
otherwise:

- ledger peers are off: the topology's `useLedgerAfterSlot` is negative, `null` or absent;
- peer sharing is off: the `PeerSharing` config key, which defaults to off for a block producer
  and on for a relay (see [Configuration](../running/configuration.md));
- no bootstrap peers: the topology's `bootstrapPeers` is `null` or absent, or an empty list.

A block producer with the usual topology (its relays as `trustable` local roots, no ledger peers,
no bootstrap peers) is therefore `LocalRootsOnly`.

The "established" peers below are the *outbound* warm and hot peers, big-ledger peers aside (as
Haskell's `viewEstablishedPeers`). Inbound connections are not part of the assessment. A
"trustable local root" is a member of a local-root group with `"trustable": true`.

1. **`LocalRootsOnly`, either consensus mode** — satisfied when every established peer is a
   trustable local root. With no established peer at all this holds trivially.
2. **`Unrestricted`, bootstrap peers configured** (any `bootstrapPeers` list) — satisfied when
   every established peer is in `bootstrap ∪ trustable local roots` (a closure condition) **and**
   at least one bootstrap peer is hot (a hot local root does not count).
3. **`Unrestricted`, no bootstrap peers, Praos mode** — always `false`. Haskell treats this as
   ordinary `UntrustedState`, so this is silent (no warning), not an error condition.
4. **`Unrestricted`, no bootstrap peers, Genesis mode** — satisfied purely by the count of active
   (hot) big-ledger peers meeting the configured minimum — untrusted peers don't factor in at all.

Case 4 is the direct "enough BLPs" gate for a from-scratch Genesis bootstrap; case 1 is what lets a
block producer or hidden relay leave `PreSyncing`; case 2 governs a bootstrap-peer-configured
topology; and case 3 means Praos-mode nodes without bootstrap peers never satisfy HAA, so their
GSM stays in `PreSyncing` (which restricts them in nothing).

**Bootstrap peers are not used in Genesis mode.** As cardano-node does (`readTopologyFile` in
`TopologyP2P.hs`), dugite discards the topology's `bootstrapPeers` when it runs in Genesis mode,
any list including the empty one, and logs cardano-node's warning ("Bootstrap peers (field
'bootstrapPeers') are not compatible with Genesis syncing mode, reverting to
'DontUseBootstrapPeers'..."). The list is still validated first (an empty list without a
trustable local root is rejected). After that the node behaves exactly as if the topology had
`"bootstrapPeers": null`: the bootstrap peers are not dialed, not trusted, and the association
mode and HAA case above treat the node as having no bootstrap peers. So in Genesis mode only
cases 1 and 4 occur, and a relay (`Unrestricted`) needs the minimum number of active big-ledger
peers: give it ledger peers (`useLedgerAfterSlot` ≥ 0) and a recent `peerSnapshotFile`.

**The sync-time trusted-only clamp.** While the node is below `CaughtUp`, dugite only establishes
outbound connections to trusted peers (bootstrap peers ∪ trustable local roots) exactly when
cardano-node's `requiresBootstrapPeers` holds: bootstrap peers are configured and the ledger is
too old. A node without bootstrap peers is never clamped, whatever its local roots, so a Genesis
relay with local roots still reaches big-ledger peers. Because Genesis mode discards bootstrap
peers, the clamp only ever engages in Praos mode.

When a node that was `CaughtUp` falls behind, it first gives up all its outbound connections but
those to bootstrap peers, trustable local roots included, and makes no new one meanwhile (Haskell
`waitForSystemToQuiesce`). Then it connects again, to trusted peers only. A peer that follows the
node keeps its half of the connection. (cardano-node sets every target to 0 here, so it may give up
connections to bootstrap peers too; dugite keeps them.) If the connections have not ended after 15 minutes the node
logs an error and shuts down, as cardano-node does (`BootstrapPeersCriticalTimeoutError`): restart
it, since a node that starts has nothing to give up. Once the node is `CaughtUp`, bootstrap peers
that are not connected are forgotten until they are needed again.

A topology reload (SIGHUP) re-reads `useLedgerAfterSlot` and `bootstrapPeers`, after the same
Genesis-mode discarding, and the association mode follows them, as in cardano-node. The
`PeerSharing` input comes from the node configuration, which a topology reload does not change.
The sync-time clamp and the big-ledger-peer request gate follow it too: with another
`bootstrapPeers` list a node that is behind gives up its connections and starts over. A bootstrap
peer that is no longer in the list loses its trust at once, and its connection is given up too. If
only the addresses behind a name change, the node keeps the connection it has to an old address and
trusts that peer until the connection ends. When its connection has ended, a peer of either kind is
forgotten, unless it is a local or public root too, or the ledger or another peer names it.

### Features

- **State tracking**: PreSyncing/Syncing/CaughtUp with automatic transitions
- **Big Ledger Peer identification**: Pools in the top 90% of active stake are classified as BLPs
- **Genesis Density Disconnector (GDD)**: Compares chain density across peers within the genesis window and disconnects peers with insufficient density
- **Limit on Eagerness (LoE)**: Computes the maximum immutable tip slot based on candidate chain tips
- **Peer snapshot loading**: JSON-based peer snapshot for initial peer discovery

## Recommended Deployment

The recommended deployment path uses Mithril snapshot import for fast sync with the default `praos` consensus mode:

```bash
# Import a Mithril snapshot first
dugite-node mithril-import --network-magic 2 --database-path ./db

# Then run in default praos mode
dugite-node run --config config/preview/config.json --database-path ./db ...
```
