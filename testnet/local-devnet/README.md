# Local Testnet

A 3-node loopback testnet (1 dugite BP, 1 dugite relay, 1 cardano-node
validator) for verifying dugite block production and diffusion against
the Haskell reference implementation. dugite-bp is the sole forger;
cardano-node runs as a passive validator that applies every dugite block
through the Haskell ledger — exact cross-validation with no asymmetric-
fork risk.

## Haskell oracle binaries

`LD_ORACLE` selects the Haskell side of every check. `setup.sh`, `run.sh`, the
tx-zoo and `09-cli-parity` refuse binaries below its floor (`require_oracle` in
`lib/common.sh`):

| `LD_ORACLE` | cardano-node | cardano-cli | rendered `MinNodeVersion` |
|---|---|---|---|
| `11.0.1` (default) | >= 11.0.1 | >= 11.0.0 | 11.0.1 |
| `11.2.2` (opt-in) | >= 11.2.2 | >= 11.7.0.0 | 11.2.2 |

The default line is unchanged. The 11.2.2 oracle is used only when it is
selected explicitly: the default line refuses an 11.2.x cardano-node, so a
newer binary on `$PATH` cannot switch the oracle by accident. cardano-cli
11.7.0.0 is the cli shipped in the cardano-node 11.2.2 release.

Select the 11.2.2 oracle with absolute paths:

```bash
export LD_ORACLE=11.2.2
export CARDANO_NODE_BIN=$HOME/.local/opt/cardano-node-11.2.2/bin/cardano-node
export CARDANO_CLI_BIN=$HOME/.local/opt/cardano-node-11.2.2/bin/cardano-cli
./setup.sh && ./run.sh
```

Unset, each binary defaults to the `cardano-node` / `cardano-cli` on `$PATH`. The
chosen pair is symlinked into `.oracle-bin/` (gitignored), which
`lib/common.sh` puts first on `$PATH`, so every script and tool the devnet
starts uses the same two binaries. `scripts/validation/n2c-compat-test.sh`
honours `CARDANO_CLI_BIN` the same way.

IntersectMBO published no GitHub release assets for 11.2.2. The macOS arm64
build is the `hydraJobs.aarch64-darwin.native.cardano-node-macos` output that
the release's own "Post Release Upload" workflow copies from `cache.iog.io`
(store path `/nix/store/92rzhmmpwdxz0qn58pkpgjw1xa345d71-cardano-node-11.2.2-macos`,
narinfo signed by `hydra.iohk.io`). Its `cardano-node`, `cardano-cli`,
`cardano-submit-api` and `tx-generator` carry ad-hoc signatures that macOS
rejects (`codesign -v`: "code or signature have been modified"; the process is
killed at exec), so re-sign them ad hoc after unpacking:
`codesign --force -s - bin/cardano-node bin/cardano-cli`.

`create-testnet-data` in cardano-cli 11.7 writes the Shelley genesis funds,
pools and delegations under `extraConfig`. `setup.sh` moves them back to the
top-level `initialFunds` / `staking` that dugite reads today (Step D.1); both
places are read by cardano-node 11.2.2. With cardano-cli 11.0 there is no
`extraConfig` and the step only checks the counts.

Against the 11.2.2 oracle, the devnet's stake snapshots and first rewards
diverge from dugite: ouroboros-consensus 5.4 seeds the genesis stake snapshots
on an epoch-0 hard-fork trigger (`seedInitialStakeSnapshots`) and dugite does
not, so cardano-node pays rewards one epoch earlier. Until dugite matches it,
`09-cli-parity` and `rewards-round.sh` fail under `LD_ORACLE=11.2.2`.

See the published documentation page for setup, usage, and verification:
<https://michaeljfazio.github.io/dugite/running/local-testnet.html>
(or `docs/src/running/local-testnet.md` in this repo).

Design spec: `docs/superpowers/specs/2026-05-16-local-testnet-design.md`
