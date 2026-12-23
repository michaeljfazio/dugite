# config/bp-pair/

Configuration for the **preview Sandstone soak rig** — a dugite-node block
producer paired with either a Haskell relay (default) or a dugite relay,
running against the public preview testnet. This is the long-running rig that
forges blocks for the Sandstone pool
(`6954ec11cf7097a693721104139b96c54e7f3e2a8f9e7577630f7856`).

## Files

| File | Used by |
|------|---------|
| `dugite-bp.config.json` | dugite-node block-producer settings (BP-tuned peer targets, log levels). |
| `dugite-bp.topology.json` | Bootstrap peers + on-chain ledger peer discovery for a bare BP, which has no relay. Not a template for a producer behind relays, see below. |
| `dugite-relay.config.json` | dugite-node relay settings used when pairing two dugite nodes. |
| `dugite-relay.topology.json` | Relay topology (public roots + churn-bound targets). |
| `haskell-relay.config.json` | cardano-node relay settings used when pairing dugite-BP with a Haskell relay. |
| `haskell-relay.topology.json` | Haskell relay topology pointing at the dugite BP on localhost. |

All four `*.config.json` files reference preview genesis files via the
relative path `../preview/{era}-genesis.json`, so the rig stays consistent
with the canonical preview network configuration.

**A producer behind its own relays needs another topology:** `"bootstrapPeers": null`,
`"useLedgerAfterSlot": -1`, and the relays as a local root group with `"trustable": true`
(see `docs/src/running/block-producer.md`). With `bootstrapPeers` set, a node whose chain
is too old connects only to those and to trustable local roots.

## How to launch

See `scripts/soak/run-bp-pair.sh` (Haskell relay + dugite BP, default for
`just soak-6h`) and `scripts/soak/launch-bare-bp.sh` (bare BP, default for
`just soak-bare-bp`).
