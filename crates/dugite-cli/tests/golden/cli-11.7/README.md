# cardano-cli 11.7.0.0 goldens

`tests/cli_11_7_golden.rs` byte-compares dugite-cli against the files in this directory.

Every expected output here was written by the real cardano-cli 11.7.0.0, the cli shipped with cardano-node 11.2.2, git rev `875ce5c93fb46ae6ce81d7f30cf68bf430efd5e4`. Two scripts produced them:

- `gen-certificates.sh` writes `keys/` and `certs/`.
- `gen-subtx.sh` writes `subtx/`, `badaddr/` and `byron/`. It also replaces the `pay`, `pay2` and `byron` keys.

What a BLS key of a pool is part of is in `../cli-12.0/`, written by cardano-cli 12.0.0.0: cardano-cli 11.7 wrote such a key in another form.

To regenerate, run `export CARDANO_CLI=/path/to/cardano-cli-11.7.0.0 && ./gen-certificates.sh && ./gen-subtx.sh`. Both scripts read `CARDANO_CLI`, so it must be exported, not set for the first command only. Keys are random, so a re-run changes every file.

`bech32.py` builds the malformed addresses in `badaddr/` (bech32m and non-zero padding bits among them), because no cardano-cli command will write them.

## The keys are throwaway test keys

`keys/` contains signing keys (`*.skey`). They are **test-only**. `gen-*.sh` generated them for these fixtures, and no address derived from them has ever been funded.

**Never use them on any network**, mainnet or test. Anyone with this repository has them.

The repository's `.gitignore` excludes `keys/`, `*.skey`, `*.vkey`, `*.signed` and `*.raw` everywhere. A negation at the end of `.gitignore` re-includes this one directory and nothing else.
