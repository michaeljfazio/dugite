# Local Testnet

A 3-node loopback testnet (1 dugite BP, 1 dugite relay, 1 cardano-node
validator) for verifying dugite block production and diffusion against
the Haskell reference implementation. dugite-bp is the sole forger;
cardano-node runs as a passive validator that applies every dugite block
through the Haskell ledger — exact cross-validation with no asymmetric-
fork risk.

## Haskell oracle binaries

`LD_ORACLE` selects the Haskell side of every check. `setup.sh`, `run.sh`, the
tx-zoo, `09-cli-parity`, `verify.sh` and every `*-round.sh` refuse binaries
outside the selected line (`require_oracle` in `lib/common.sh`):

| `LD_ORACLE` | cardano-node | cardano-cli | binaries when `CARDANO_*_BIN` unset | rendered `MinNodeVersion` |
|---|---|---|---|---|
| `12.0.1` (default) | 12.0.x, >= 12.0.1 | 12.0.x | `$HOME/.cache/dugite-oracle/cardano-node-12.0.1/bin/` | 12.0.1 |
| `11.2.2` (opt-in) | 11.2.x, >= 11.2.2 | 11.7.x | `$HOME/.local/opt/cardano-node-11.2.2/bin/` | 11.2.2 |
| `11.0.1` (opt-in) | >= 11.0.1, < 11.2 | >= 11.0.0, < 11.7 | `cardano-node` / `cardano-cli` on `$PATH` | 11.0.1 |

The 11.x lines stay available and are used only when selected explicitly:

```bash
export LD_ORACLE=11.2.2      # optional: CARDANO_NODE_BIN / CARDANO_CLI_BIN
./setup.sh && ./run.sh
```

Each line caps both binaries, so a node or cli from the other line is refused
whichever way round it is mixed in. That is necessary: cardano-node 12.0.1 refuses
node-to-client versions up to 22, and cardano-cli 11.x cannot read several of its
replies. cardano-cli 12.0.0.0 is the cli shipped in the cardano-node 12.0.1 release,
11.7.0.0 the one of 11.2.2.

The chosen pair is symlinked into `.oracle-bin/<line>-<checksum>/` (gitignored),
one directory per line and binary pair, which `lib/common.sh` puts first on
`$PATH`, so every script and tool the devnet starts uses the same two binaries.
`require_oracle` checks on every call that `cardano-node` / `cardano-cli` on
`$PATH` still resolve to the binaries it verified.
`scripts/validation/n2c-compat-test.sh` honours `CARDANO_CLI_BIN` the same way.

`setup.sh` records the line and both binaries in `state/oracle.env` and
`evidence/oracle.json`. `run.sh` refuses to start a devnet that was set up with
another line or other binaries; switching lines means re-running `setup.sh`.

IntersectMBO published no GitHub release assets for 11.2.2. The macOS arm64
build is the `hydraJobs.aarch64-darwin.native.cardano-node-macos` output that
the release's own "Post Release Upload" workflow copies from `cache.iog.io`
(store path `/nix/store/92rzhmmpwdxz0qn58pkpgjw1xa345d71-cardano-node-11.2.2-macos`,
narinfo signed by `hydra.iohk.io`). Its `cardano-node`, `cardano-cli`,
`cardano-submit-api` and `tx-generator` carry ad-hoc signatures that macOS
rejects (`codesign -v`: "code or signature have been modified"; the process is
killed at exec), so re-sign them ad hoc after unpacking:
`codesign --force -s - bin/cardano-node bin/cardano-cli`. Unpack it under
`$HOME/.local/opt/cardano-node-11.2.2/` to use the default location.

`create-testnet-data` in cardano-cli 11.7 writes the Shelley genesis funds,
pools and delegations under `extraConfig`. `setup.sh` moves them back to the
top-level `initialFunds` / `staking` that dugite reads today (Step D.1); both
places are read by cardano-node 11.2.2. An `extraConfig` entry of `{}` (nothing
injected) is accepted as empty. With cardano-cli 11.0 there is no
`extraConfig` and the step only checks the counts.

## Protocol version and era

`LD_START_PV` gives the genesis its protocol version: 11 (default, what mainnet runs),
10, or 12 for a devnet that is in Dijkstra from its first block:

```bash
LD_START_PV=12 DUGITE_BIN=... DUGITE_CLI=... ./core-rounds.sh
```

dugite follows a chain only up to `HIGHEST_PROTOCOL_VERSION`
(`crates/dugite-serialization/src/supported.rs`), so 12 needs binaries built with 12
there. `DUGITE_BIN` and `DUGITE_CLI` name binaries outside `target/release/`.

The scripts write `cardano-cli conway ...`. In Dijkstra, `cardano-cli` on `$PATH` is
`lib/cardano-cli-era.sh`, which turns that into `cardano-cli dijkstra ...`. In a shell
that sourced `lib/common.sh` before `setup.sh`, source it again after it.

## Rounds

`./core-rounds.sh` runs the rounds 1, 1p, 2 and 3 of the devnet-validate skill, each on
a fresh devnet, and lists every command with its exit code in `evidence/round*/steps.csv`.

`./hardfork-round.sh` enacts the hard fork 10 to 11 by governance; `--from 11` the one
from 11 to 12, Conway to Dijkstra.

See the published documentation page for setup, usage, and verification:
<https://michaeljfazio.github.io/dugite/running/local-testnet.html>
(or `docs/src/running/local-testnet.md` in this repo).

Design spec: `docs/superpowers/specs/2026-05-16-local-testnet-design.md`

## Fork-depth round (`fork-depth-round.sh`)

Rolls two followers (dugite-relay and cardano-arbiter) back exactly N blocks,
without sudo: the producers are kept apart by topology, stopped with SIGSTOP and
joined by SIGHUP. Run it at k and at k+1:

```sh
./fork-depth-round.sh --depth 40   # both followers switch and log a rollback of 40
./fork-depth-round.sh --depth 41   # both refuse the longer chain
```

It runs `setup.sh` itself. Exit 0 pass, 1 fail, 3 nothing measured. Logs go to
`evidence-archive/fork-depth/`.

`--key-deposit` takes the fork across the epoch boundary that enacts a new `keyDeposit`
(depth 30 unless given). Each fork registers one stake credential with the new deposit and
deregisters one that paid the old deposit. After the switch every dugite node has to have the
deposits, the refunds and the whole ledger state of cardano-node. It takes about 25 minutes.

## Endorser-block round (`endorser-round.sh`)

Inside Dijkstra, with dugite-bp and cardano-bp both making blocks and both voting:

```bash
DUGITE_BIN=... DUGITE_CLI=... ./endorser-round.sh   # about 25 minutes
```

The binaries have to be built with protocol version 12. Each side has to announce endorser
blocks, and each side's blocks have to certify endorser blocks of its own and of the other side.
No pool has enough stake for a certificate alone, so each one has votes of both nodes. The ledger
state and the whole UTxO set of dugite and cardano-node have to be the same. Without the round's
settings in `setup.sh` (`LD_VOTING_POOLS`, `LD_DIJKSTRA_SPEC_EXTRA`) no genesis pool can vote.

## Simultaneous-open round (`simultaneous-open-round.sh`)

dugite and cardano-node 12.0.1 open one TCP connection to each other at the same
time, and must agree on it. macOS only; no root and no packet filter:

```sh
./simultaneous-open-round.sh
```

`tools/hold_syns.py` listens on `127.0.0.1` at both nodes' ports with full accept
queues, next to the nodes' own listeners on `0.0.0.0`. The kernel then drops every
SYN to these ports, so a connection between the two can only come from two dials
that met. The holder checks at the end that this was true for the whole run.

It runs `setup.sh` itself, with the pinned binaries of the Genesis round, and uses
its own ports (3111, 3112, 13111 to 13113). Exit 0 pass, 1 fail, 3 not measured. Logs
go to `evidence-archive/simultaneous-open/`.

## Producer without peers (`gsm-alone-round.sh`)

dugite and cardano-node 12.0.1 each forge in Genesis mode without a reachable peer,
and must do the same: once from an empty database, and once after a restart with the
caught-up marker present and a tip older than 20 minutes.

```sh
./gsm-alone-round.sh   # about 35 minutes
```

It compares the states of the Genesis State Machine, the block at which the tip stops,
whether the marker is removed and whether blocks are forged. It runs `setup.sh` itself,
with the pinned binaries of the Genesis round, and uses its own ports (3121 to 3123,
13121 to 13123). Exit 0 pass, 1 fail, 3 not measured. Logs go to
`evidence-archive/gsm-alone/`.

## Genesis round (`run-genesis.sh`)

This round runs one oracle only, the cardano-node 12.0.1 release copy in
`LD_GENESIS_ORACLE_DIR` (default `$HOME/.cache/dugite-oracle/cardano-node-12.0.1`,
macOS arm64). `lib/oracle-12.0.1.sha256` holds the SHA-256 of its binaries and dylibs;
the script checks them first.

```bash
./setup.sh
./run-genesis.sh
```

It passes when every relay reaches GSM CaughtUp and then all three nodes agree on
one block, by hash, at block 5 or later. Run `setup.sh` before each run: the
script refuses relay databases of an earlier run.
