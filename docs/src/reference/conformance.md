# Conformance Test Suite

Dugite's correctness story rests on three layers:

1. **Conformance** — byte-exact alignment vs upstream Cardano artefacts, verified by replay. This page.
2. **Feature compatibility** — what protocol features the node implements. See the wiki [Protocol Compliance](https://github.com/michaeljfazio/dugite/wiki/Protocol-Compliance) page.
3. **Operational soak testing** — sustained behaviour on live testnets (preview, preprod) and the local devnet.

This page documents the conformance suite: where the upstream fixtures come from, what each area validates, and how to replay any of them locally.

## The corpus model

```
upstream repos (SHA-pinned in sources.toml)
       │
       ▼
regenerate-conformance-corpus workflow
       │  produces 7 tarballs
       ▼
dugite GitHub release (tag pinned in manifest.toml)
       │
       ▼
just download-upstream-fixtures
       │
       ▼
dugite-conformance test harness (DUGITE_REQUIRE_UPSTREAM=1)
```

Upstream sources are pinned by commit SHA (or tag) in `tests/conformance/upstream/sources.toml`. The `regenerate-conformance-corpus` workflow consumes those pins, materialises the seven fixture areas into tarballs, and publishes them as assets of a single dugite GitHub release. Consumers (CI and local developers alike) then pin to that *release tag* via `tests/conformance/upstream/manifest.toml`, so a single fetch lands every fixture area at a known good combination. `manifest.toml` also pins the SHA-256 of every asset, and the downloader refuses to extract one that does not match. Tarballs are cached by content hash of `manifest.toml`, so bumping the tag invalidates the cache automatically.

This two-level pinning separates "what upstream version we test against" (`sources.toml`, only changes when we want to bump) from "what corpus the test run consumed" (`manifest.toml`, deterministic and cacheable).

Fixtures land in `tests/conformance/upstream/fixtures/`, which is gitignored — nothing in the corpus is committed. To fetch a single area rather than all seven, use `just download-upstream-fixtures-area <AREA>` (equivalently `cargo xtask download-upstream-fixtures --area <AREA>`), where `<AREA>` is one of the seven area names listed below.

## Status

| Area | Source | Coverage | Status |
|---|---|---|---|
| UPLC (Plutus) | IntersectMBO/plutus | 1009 evaluation cases, textual and flat (1915 tests) | passing — skip list empty |
| ouroboros-consensus | IntersectMBO/ouroboros-consensus | Block / header golden files per era | passing |
| cardano-ledger | IntersectMBO/cardano-ledger | Genesis JSON, CDDL schema, golden transactions | passing |
| cardano-node | IntersectMBO/cardano-node | Genesis spec files | passing |
| ledger-rules (ImpSpec) | IntersectMBO/cardano-ledger | Conway-era CBOR STS-rule vectors from ImpSpec, across 11 rule families; LEDGER and NEWEPOCH are applied and compared, the rest decoded | decode checks passing — `SKIP_LIST` empty |
| cardano-base | IntersectMBO/cardano-base | VRF v03 crypto test vectors | passing |
| mithril | input-output-hk/mithril | Certificate fixture JSON | passing |

## Per-area detail

`just test-conformance` is the whole suite: `test-conformance-uplc` (crate
`dugite-uplc`, `--test conformance`) plus `test-conformance-upstream` (crate
`dugite-conformance`, `--test upstream_tests`). The six single-area recipes
below are nextest filters over the latter. Because they are filters, nextest
reports the other areas as **skipped** — that is the filter working, not a
coverage gap.

### UPLC (Plutus)

**Source:** [IntersectMBO/plutus](https://github.com/IntersectMBO/plutus), pinned to tag `1.71.0.0` (the release cardano-node 11.2.4 builds against) in `sources.toml`.

**What's validated:** 1009 evaluation test cases from `plutus-conformance/test-cases/uplc/evaluation/`. Each test case provides a UPLC program and the expected result (a term, a budget exhaustion, or a specific runtime error). The dugite-uplc CEK machine evaluates each program and the harness compares term-for-term, budget-for-budget against the expected output (`<name>.budget.expected`). Since plutus 1.67 most cases also ship a `.flat` encoding with a `.flat.expected` result; each is run as a second test, decoded with `Program::from_flat` (constr/case need program version 1.1.0, a free variable is a decode error), as upstream's harness does. `builtin/parser` and `term/parser` have no flat files upstream; anywhere else a missing `.flat` fails the build.

**Status:** all 1915 tests pass (1009 textual, 906 flat) and the skip list (`crates/dugite-uplc/tests/conformance_skip.txt`) is empty. Both counts are pinned in `crates/dugite-uplc/conformance_support.rs`: a partial or stale corpus fails the build, and so does a missing one when `DUGITE_REQUIRE_UPSTREAM=1`. A skip-listed case still runs and its test fails when it passes; the build also fails on an entry that matches no case. The harness covers normalisation by evaluation (NbE) readback, per-builtin cost model wiring, CIP-122 bit ordering, BLS LE scalar handling with null augmentation, and BIP-340 `verify_raw` semantics (not the SHA-256-wrapped `verify`).

> **This pin is version-coupled, not just a version bump.** The UPLC parser
> (`syn::parser::parse_value_literal`) tracks the corpus's own semantics —
> 1.66.0.0 reworked `builtin/constant/value` (`key-*` → `currencyID-*` /
> `tokenID-*`) and changed non-canonical `value` literals from *normalised* to
> *rejected*; 1.67.0.0 renamed the budget file, changed the parse-error sentinel
> to `parse/decode error` and added the flat cases; 1.71.0.0 re-costed the Value
> builtins (`DEFAULT` in `builtin/cost.rs` follows `builtinCostModelE`).
> `sources.toml` and `manifest.toml` must therefore advance together; bumping
> one alone breaks the suite. A new corpus with more or fewer cases also needs
> the counts in `conformance_support.rs` updated.

**Replay locally:**

```bash
just download-upstream-fixtures
just test-conformance-uplc
```

### ouroboros-consensus

**Source:** [IntersectMBO/ouroboros-consensus](https://github.com/IntersectMBO/ouroboros-consensus), SHA-pinned in `sources.toml`.

**What's validated:** Era-tagged golden files for Cardano blocks and headers. The harness exercises the in-house multi-era CBOR decoder against fixtures captured directly from the upstream Haskell encoders, asserting round-trip and structural equivalence per era.

**Status:** passing across all eras (Byron, Shelley, Allegra, Mary, Alonzo, Babbage, Conway).

**Replay locally:**

```bash
just download-upstream-fixtures
just test-conformance-ouroboros-consensus
```

### cardano-ledger

**Source:** [IntersectMBO/cardano-ledger](https://github.com/IntersectMBO/cardano-ledger), SHA-pinned in `sources.toml`.

**What's validated:** Three classes of fixture. Genesis JSON for each era is parsed and structurally compared. The CDDL schema is loaded and exercised against representative documents. Golden transaction CBOR is decoded and asserted for byte-equality on re-encode.

**Status:** passing.

**Replay locally:**

```bash
just download-upstream-fixtures
just test-conformance-cardano-ledger
```

### cardano-node

**Source:** [IntersectMBO/cardano-node](https://github.com/IntersectMBO/cardano-node), SHA-pinned in `sources.toml`.

**What's validated:** Genesis spec files (`shelley-genesis.json`, `alonzo-genesis.json`, `conway-genesis.json` and their Byron counterpart). The harness asserts that dugite parses each spec into its internal genesis types and that the resulting types preserve every documented field.

**Status:** passing.

**Replay locally:**

```bash
just download-upstream-fixtures
just test-conformance-cardano-node
```

### ledger-rules (ImpSpec)

**Source:** [IntersectMBO/cardano-ledger](https://github.com/IntersectMBO/cardano-ledger) ImpSpec, SHA-pinned in `sources.toml`. The corpus regeneration pipeline builds cardano-ledger from source (GHC 9.6.7 + cabal 3.16, ≈35 min cold / 5 min cached) and runs the upstream ImpSpec conformance suite with `CONFORMANCE_CBOR_DUMP_PATH` set to capture every test vector as CBOR.

**What's validated:** that each captured vector decodes. No ledger rule is applied and no state is compared. Eleven STS-rule families are covered — `NEWEPOCH` and `ConwayNEWEPOCH`, `LEDGER`, `POOL`, `CERT`, `CERTS`, `DELEG`, `GOVCERT`, `GOV`, `ENACT`, and `RATIFY` — across the captured test-case directories. The capture keeps **Conway-era vectors only**: the patched dump records each vector's era (`eraName`), and vectors of other eras (the ImpSpec also runs its Dijkstra specs, whose states do not decode as Conway) are left out and counted, by rule and era, in the corpus's `EXCLUDED_ERAS.txt`. The pinned corpus leaves out 9,471 Dijkstra vectors (8,880 `LEDGER`, 591 `NEWEPOCH`); [#2126](https://github.com/michaeljfazio/dugite/issues/2126) tracks what would let them in. Vector ids keep the dump's numbering. The ledger-rules area ships as `ledger-rules.tar.zst` (zstd, long window) because the gzip tarball exceeds GitHub's 2 GiB release-asset limit. Per rule:

- `LEDGER` and `UTXO`: the signal decodes as a transaction.
- `POOL`, `CERT`, `CERTS`, `DELEG`, `GOVCERT`, `GOV`, `ENACT`, `RATIFY`: the signal has the expected CBOR shape.
- `NEWEPOCH`: the signal epoch is greater than the initial epoch and, when the vector ships a post-state, that post-state's epoch equals the signal (Haskell's output against its own input; no Dugite epoch transition runs).

The state-comparison helper `compare::compare_states` has no caller. A check that applies the rule through dugite's ledger and compares the result is not implemented yet, so a pass here says nothing about ledger-rule conformance.

Note that an empty `SKIP_LIST` means no vector is skipped *by policy*. A vector can still report `Skipped` at runtime if the runner cannot construct its precondition; that is visible in the run output, not hidden by the list.

**LEDGER and NEWEPOCH** (about 8,000 vectors) are the exception: each is decoded with the production Haskell-snapshot decoder, imported through `LedgerState::from_haskell_snapshot`, applied through `LedgerState::apply_block`, and compared with Haskell's `st_out` over an enumerated field list (`ledger_rules_replay/project.rs`, which also lists the fields that are not compared and why). LEDGER accept/reject is dugite's validator's verdict (not `apply_block`'s, which applies Phase-1-invalid transactions of a confirmed block, #1131); a vector Haskell rejected must be rejected by the validator, and its reason is pinned. A transaction dugite's wire decoder refuses is a harness error unless it is listed in `DECODE_REJECT_VECTORS` (`expected.rs`): exact signal bytes (SHA-256), corpus tag, decode error and Haskell's rule verdict, reviewed against the Haskell wire decoder. ImpSpec builds transactions in memory and never decodes them, so a listed vector can be one Haskell's rule *accepted* (a metadata bytes or text leaf over 64 bytes, which `decodeMetadatum` refuses); such vectors are reported as `DECODE_REJECT_RULE_ACCEPTED` and counted separately, with no rule result compared. NEWEPOCH has no coverage of ratification, enactment or expiry until the snapshot import maps `cgsDRepPulsingState` (#1132). A corpus captured from the cardano-ledger of cardano-node 12.0.1 also has the era of each vector (Conway or Dijkstra, both replayed) and the predicate failures of each refused transaction; dugite's failures, as its node would send them, must then be the same bytes, in Dijkstra in the same order. Until such a corpus is adopted, `tests/ledger_rules_checks/recorded_dijkstra.rs` replays ledger states and transactions that a cardano-node 12.0.1 recorded. `DUGITE_REPLAY_SURVEY=1` makes `just ledger-rules-replay-report` count what a corpus that is not pinned yet gives, without judging it. Known divergences are pinned in `tests/conformance/expected/ledger_rules_replay.tsv`; the gate fails on an unknown id, an entry that now matches, a changed observed result and a stale id, and every divergence entry links an open issue.

```bash
just test-conformance-ledger-rules-apply-compare
```

**Status (decode-only rules):** decode checks passing. `SKIP_LIST` in `tests/conformance/src/upstream/ledger_rules_replay/mod.rs` is empty.

**Replay locally:**

```bash
just download-upstream-fixtures
just test-conformance-ledger-rules-decode
```

### cardano-base

**Source:** [IntersectMBO/cardano-base](https://github.com/IntersectMBO/cardano-base), SHA-pinned in `sources.toml`.

**What's validated:** VRF v03 test vectors. Each vector ships an input message, a signing key, an expected proof, and an expected output hash. The harness exercises the dugite VRF implementation against every vector and asserts byte-equality on both the proof and the output, which is what guarantees Praos-compatible leader election.

**Status:** passing.

**Replay locally:**

```bash
just download-upstream-fixtures
just test-conformance-cardano-base
```

### mithril

**Source:** [input-output-hk/mithril](https://github.com/input-output-hk/mithril), SHA-pinned in `sources.toml`.

**What's validated:** Mithril certificate fixture JSON. The harness loads each certificate, verifies the aggregate signature, and asserts structural equivalence against the upstream-captured form.

**Status:** passing.

**Replay locally:**

```bash
just download-upstream-fixtures
just test-conformance-mithril
```

## Known divergences outside the corpora

These are deliberate differences from cardano-node that no corpus covers. Each is a refusal of local configuration at start-up, never of chain data.

| Input | cardano-node 11.2.x | dugite | Why |
|---|---|---|---|
| Shelley genesis `slotLength` that is not a whole number of milliseconds (e.g. `0.0015`), zero, or negative | Loads it: `sgSlotLength :: NominalDiffTimeMicro` (cardano-ledger `Shelley/Genesis.hs`), read through aeson's `FromJSON Micro`, and `validateGenesis` does not check it | Refuses the genesis at load with an error naming the value | The era history, the Plutus `SlotConfig` and the forge clock count whole milliseconds. A sub-millisecond length would make their slot-to-time conversions, and so the validity interval a Plutus script sees in its context, silently differ from cardano-node's. A zero or negative length is a division by zero in every consumer. |
| Shelley genesis `slotLength` over `u32::MAX` ms (about 49.7 days) | Loads it (`Micro` is unbounded) | Refuses it at load | The Plutus `SlotConfig` holds the length as a `u32` of milliseconds. |

Every sub-second length a testnet uses (0.1 s, 0.2 s, 0.25 s, ...) loads exactly. The parse reads the JSON number's own text, with aeson's refusals (a non-number, or a base-10 exponent over 1024) and its flooring below a microsecond (`GenesisSlotLength`, `crates/dugite-primitives/src/time.rs`).

## CI integration

The `upstream-conformance` job in `.github/workflows/ci.yml` runs both the UPLC suite and the upstream tests with the `DUGITE_REQUIRE_UPSTREAM=1` environment variable set. This variable makes a missing fixture a hard failure rather than a silent skip — the gate exists specifically to stop the suite from quietly degrading to a no-op when something is wrong with the fixture cache or download.

The node-diversity `ledger-rules` gate does not read this corpus; only the `upstream-conformance` job (and the coverage job) does.

Fixture tarballs are cached on the CI runner, keyed by the SHA-256 content hash of `tests/conformance/upstream/manifest.toml`. Bumping `[release].tag` in that file invalidates the cache automatically; no separate cache-bust step is needed.

## Updating the corpus

To adopt a new upstream version:

1. Edit `tests/conformance/upstream/sources.toml`, bumping the SHA (or tag for the `plutus` area) of the area you want to refresh.
2. Run the `regenerate-conformance-corpus` workflow. It fires on **three** triggers: weekly cron (Sundays 02:00 UTC), manual dispatch (with optional per-area SHA/tag overrides patched into `sources.toml` for that run), and any push to `main` touching `sources.toml` or `scripts/regenerate-conformance-corpus/**`. It produces a new dugite release tagged `conformance-corpus-v<YYYYmmdd-HHMMSS>` with the seven tarballs plus a `corpus-manifest.json`.
3. The workflow then **opens an adoption PR itself** (`chore/adopt-<NEW_TAG>`, titled `chore(conformance): adopt corpus <NEW_TAG>`) rewriting `[release].tag` and every asset `sha256` in `manifest.toml` (`scripts/pin-conformance-manifest.py`). Opening the PR needs the repository setting "Allow GitHub Actions to create and approve pull requests"; without it the step fails after pushing the branch and prints the link to open the PR by hand. This exists because the workflow used to publish releases nothing pointed at, and the pinned corpus silently drifted about two months stale. If you are adopting by hand, download the release assets and run that script yourself.
4. Run `just download-upstream-fixtures && just test-conformance` locally.
5. Fix any test fallout, then commit the `sources.toml` + `manifest.toml` updates together with the code changes.

To iterate on a capture script without publishing a release, `just regenerate-corpus-local` runs the same pipeline into `target/conformance-corpus/<tag>/`.

### Currently pinned

`[release].tag = "conformance-corpus-v20261217-144327"`, built from:

| Area | Pin |
|---|---|
| ouroboros-consensus | `88ae3dbc203891130b77247d9efd0f5606da1533` (5.5.0.0) |
| cardano-ledger | `8af7a3a915a28ddfb091948dadc90b5609376a07` (cardano-ledger-conway 1.24.0.2) |
| cardano-node | `206291115de9cc2c6661827e60748468062f421b` (11.2.4) |
| plutus | tag `1.71.0.0` |
| ledger-rules | `8af7a3a915a28ddfb091948dadc90b5609376a07` (same tree as cardano-ledger) |
| cardano-base | `c42ce806b7be04108982de6b9cedbbd70caab6c2` (cardano-crypto-class 2.6.0.1) |
| mithril | `bf2724d8e4f000b01814c84dbceb0ab25dca714c` (2650.0) |

Every pin is the release cardano-node 11.2.4 builds against (its cabal bounds and CHaP index-state), not upstream `HEAD`; `sources.toml` records why.

## See also

- Wiki [Protocol Compliance](https://github.com/michaeljfazio/dugite/wiki/Protocol-Compliance) — feature-by-feature compatibility catalogue.
- Wiki [Known Issues](https://github.com/michaeljfazio/dugite/wiki/Known-Issues) — open gaps and follow-ups.
