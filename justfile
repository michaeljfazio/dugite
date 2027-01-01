# Dugite task runner. Install: https://github.com/casey/just
#
# Recipes are grouped: build & dev, run a network, local devnet,
# preview soak, monitoring, validation rigs, dual-decode, upstream
# conformance, dev/release. Run `just` (or `just --list`) to see them all.

set shell := ["bash", "-cu"]
set positional-arguments := true

# devnet-validate release-report scripts. They are local tooling and are not
# tracked in git; point DUGITE_GATE_SCRIPTS at your copy if it lives elsewhere.
gate_scripts := env_var_or_default("DUGITE_GATE_SCRIPTS", justfile_directory() / ".claude/skills/devnet-validate/scripts")

# Show the recipe list.
default:
    @just --list --unsorted

# ─── Build & dev ─────────────────────────────────────────────────────────────

# Release build of every workspace target.
build:
    cargo build --release --workspace --all-targets

# Run all workspace tests under nextest (matches CI).
test:
    cargo nextest run --workspace

# Run doc tests (nextest can't, so this stays cargo test).
test-doc:
    cargo test --workspace --doc

# Lint with clippy; warnings are errors.
clippy:
    cargo clippy --workspace --all-targets -- -D warnings

# Apply rustfmt across the workspace.
fmt:
    cargo fmt --all

# Verify rustfmt is clean (CI gate).
fmt-check:
    cargo fmt --all -- --check

# Compile-guard the fuzz targets (#971).
#
# fuzz/ declares its own `[workspace]`, so `cargo build/clippy --all-targets`
# above never touches it. Without this a crate API change silently breaks a
# fuzz target and the only signal is a nightly job failing to build.
# RUSTFLAGS mirrors ci.yml's job-level env. Without it this recipe passes
# locally and the CI step fails, which is exactly what happened when the guard
# was first added.
fuzz-check:
    cargo fmt --manifest-path fuzz/Cargo.toml --all -- --check
    RUSTFLAGS="-D warnings" cargo check --manifest-path fuzz/Cargo.toml --all-targets
    # Execute the regression tests, not just compile them (#1650). `--lib --test '*'`
    # on purpose: plain `--tests` would also run every [[bin]] libFuzzer harness,
    # which fuzzes forever.
    RUSTFLAGS="-D warnings" cargo test --manifest-path fuzz/Cargo.toml --lib --test '*' --no-fail-fast

# Full CI gate: fmt-check, clippy, build, test, doc-test, fuzz compile guard and fuzz regression tests.
check: fmt-check clippy build test test-doc fuzz-check

# ─── Run a network ───────────────────────────────────────────────────────────

# Run dugite as a block producer on a given network (mainnet|preview|preprod).
run-bp network:
    ./scripts/run/bp-{{network}}.sh

# Run dugite as a relay on a given network (mainnet|preview|preprod).
run-relay network:
    ./scripts/run/relay-{{network}}.sh

# Import a Mithril snapshot to seed the database. NETWORK ∈ preview|preprod|mainnet.
mithril-import network:
    ./scripts/mithril/import.sh {{network}}

# ─── Local devnet (testnet/local-devnet) ─────────────────────────────────────

# First-time setup: render configs, generate keys, fetch reference binaries.
devnet-setup:
    ./testnet/local-devnet/setup.sh

# Start dugite-bp, dugite-relay, and cardano-node-bp on the loopback testnet.
devnet-run:
    ./testnet/local-devnet/run.sh

# Run the 30-minute local-devnet soak.
devnet-soak:
    ./testnet/local-devnet/soak.sh

# Validate evidence captured by the last devnet run/soak.
devnet-verify:
    #!/usr/bin/env bash
    set -euo pipefail
    cd testnet/local-devnet
    # A "round" is a directory holding metadata.json (written by soak.sh at
    # start-up). 09-cli-parity/ and protocols/ also create evidence dirs, but
    # they hold only cli-parity.csv / n2n-trace.csv and must never be picked.
    # setup.sh moves prior rounds to evidence-archive/auto/, so search both.
    latest=$(
      for d in evidence/*/ evidence-archive/auto/*/; do
        [ -f "${d}metadata.json" ] && printf '%s\t%s\n' "$(basename "$d")" "${d%/}"
      done | sort | cut -f2 | tail -1
    )
    [ -z "$latest" ] && { echo "No round evidence (metadata.json) found under testnet/local-devnet/evidence{,-archive/auto}/"; exit 1; }
    ./verify.sh "$latest"

# Stop all local-devnet processes.
devnet-stop:
    ./testnet/local-devnet/stop.sh

# Generate a SINGLE-round report from the most recent evidence dir (optional TAG).
# Deliberately one round: this is the quick post-soak convenience path. For the
# 3-round release report, use the multi-round snippet in
# .claude/skills/devnet-validate/SKILL.md ("Final report").
devnet-report TAG="":
    #!/usr/bin/env bash
    set -euo pipefail
    REPO_ROOT="$(pwd)"
    cd testnet/local-devnet
    # Same round predicate as devnet-verify — see the comment there.
    latest=$(
      for d in evidence/*/ evidence-archive/auto/*/; do
        [ -f "${d}metadata.json" ] && printf '%s\t%s\n' "$(basename "$d")" "${d%/}"
      done | sort | cut -f2 | tail -1
    )
    [ -z "$latest" ] && { echo "No round evidence (metadata.json) found under testnet/local-devnet/evidence{,-archive/auto}/"; exit 1; }
    tag_flag=""
    [ -n "{{TAG}}" ] && tag_flag="--tag {{TAG}}"
    mkdir -p "$REPO_ROOT/reports/devnet-validate"
    # --no-strict: this recipe deliberately reports ONE round from whatever
    # evidence happens to be on disk, so it cannot satisfy the standard
    # preset's manifest (cli-parity / protocols / parity-matrix run once per
    # gate, not once per soak). The flag does not hide the omission — the
    # generated report carries gate_integrity.admissible=false and lists every
    # missing artifact, so this output can never be mistaken for a release
    # gate. For a real gate use the 3-round workflow in
    # .claude/skills/devnet-validate/SKILL.md, which runs strict.
    "{{gate_scripts}}/generate-release-report.sh" \
        --preset standard \
        --no-strict \
        $tag_flag \
        --round-names "soak" \
        --tx-zoo-state tx-zoo/state \
        --output-dir "$REPO_ROOT/reports/devnet-validate" \
        "$latest"
    echo "Report written to reports/devnet-validate/ (NOT a release gate — see gate_integrity)"

# Run smoke devnet-validate (single boot, ~5 min). PR gate for core crates.
devnet-validate-smoke:
    #!/usr/bin/env bash
    set -euo pipefail
    REPO_ROOT="$(pwd)"
    cd testnet/local-devnet
    ./setup.sh
    ./run.sh
    trap './stop.sh 2>/dev/null || true' EXIT
    # Wait for relay socket
    for i in $(seq 1 30); do
        sleep 2
        [ -S "/tmp/ld-$(id -u)/relay.sock" ] && break
    done
    # Wait for 3+ blocks
    for i in $(seq 1 30); do
        sleep 3
        B=$(cardano-cli query tip --testnet-magic 42 --socket-path "/tmp/ld-$(id -u)/relay.sock" 2>/dev/null | jq -r '.block // 0' || echo 0)
        [ "$B" -ge 3 ] && break
    done
    # Smoke = tx-zoo correctness + log-level predicate only.
    # verify.sh's tip-parity / tx-inclusion predicates require sustained soak
    # evidence and live in the standard/extended presets.
    EVD="evidence/smoke-$(date -u +%Y%m%dT%H%M%SZ)"
    mkdir -p "$EVD"
    EVIDENCE_DIR="$EVD" ./tx-zoo/run-all.sh 01-bookkeeping 02-native-scripts 08-negative
    EVIDENCE_DIR="$EVD" ./perf/log-level-predicate.sh
    ./stop.sh 2>/dev/null || true
    "{{gate_scripts}}/generate-release-report.sh" \
        --preset smoke \
        --output-dir "$REPO_ROOT/reports/devnet-validate" \
        "$EVD"
    echo "Smoke report written to reports/devnet-validate/"

# Self-test the release-gate reporting layer (no devnet required, ~10s).
# Proves the generator goes RED on absent / short / cross-round evidence and
# that the pinned denominators still match the suites on disk. Run this after
# touching anything under .claude/skills/devnet-validate/.
devnet-gate-selftest:
    #!/usr/bin/env bash
    set -euo pipefail
    "{{gate_scripts}}/test-report-integrity.sh"
    "{{gate_scripts}}/test-denominators.sh"

# Run extended devnet-validate (~75 min). Used for release tagging.
devnet-validate-extended:
    #!/usr/bin/env bash
    set -euo pipefail
    REPO_ROOT="$(pwd)"
    cd testnet/local-devnet
    # Ensure stop.sh fires on any exit path (set -e abort, ^C, normal end).
    # RETURN traps fire only on function return, not on script exit — so the
    # old `trap ... RETURN` left orphan node processes whenever a round failed.
    trap './stop.sh 2>/dev/null || true' EXIT
    ROUND_DIRS=()
    for ROUND in 1 2 3; do
        EVD="evidence/round${ROUND}-$(date -u +%Y%m%dT%H%M%SZ)"
        mkdir -p "$EVD"
        ./setup.sh
        ./run.sh
        for i in $(seq 1 30); do sleep 2; [ -S "/tmp/ld-$(id -u)/relay.sock" ] && break; done
        for i in $(seq 1 30); do
            sleep 3
            B=$(cardano-cli query tip --testnet-magic 42 --socket-path "/tmp/ld-$(id -u)/relay.sock" 2>/dev/null | jq -r '.block // 0' || echo 0)
            [ "$B" -ge 5 ] && break
        done
        EVIDENCE_DIR="$EVD" ./tx-zoo/run-all.sh
        # UTxO RPC (gRPC) suite (#960). REQUIRED: the standard and extended
        # preset manifests declare `rpc|rpc.csv|any`, so a round set without it
        # now fails gate integrity (exit 3) rather than silently omitting the
        # suite. Adding the manifest entry without this line would have broken
        # this recipe.
        ./rpc/run.sh "$EVD"
        CHAOS_SET=extended ./chaos/run.sh "$EVD"
        EVIDENCE_DIR="$EVD" ./sync/bulk-sync-throughput.sh
        EVIDENCE_DIR="$EVD" ./perf/resource-health.sh
        EVIDENCE_DIR="$EVD" ./perf/log-level-predicate.sh
        # cardano-bp legitimately lags after a tx-zoo burst; wait for it.
        #
        # This used to RESTART cardano-bp after 60s of no progress, working
        # around #980 (dugite's ChainSync responder went silent on a downstream
        # peer and never recovered). #980 is fixed, so the restart is gone: a
        # persistent gap is now a hard failure. A workaround that silently
        # repairs the devnet mid-round makes every tip-sensitive suite after it
        # measure a different devnet than the one under test.
        ./wait-catchup.sh --label "catch-up gate" --max-gap 5 --timeout-seconds 180
        EVIDENCE_DIR="$EVD" ./perf/determinism-feasibility.sh
        [ "$ROUND" -eq 2 ] && {
            sleep 300  # extra wait for epoch boundary
            EVIDENCE_DIR="$EVD" ./tx-zoo/run-all.sh 10-gov-lifecycle
        }
        # Pre-soak catch-up gate — Round 2's extra gov-lifecycle re-run puts
        # cardano-bp back under load, and the soak's tip-parity window must
        # open with all three observers in lockstep. Same story as above: this
        # bounced cardano-bp before #980 was fixed; now it just waits, and
        # fails if the gap persists.
        ./wait-catchup.sh --label "pre-soak catch-up gate" --max-gap 5 --timeout-seconds 180
        # Populate the soak-style evidence (tip-samples / blocks /
        # tx-submissions / tip-age-samples) that verify.sh's p1-p5
        # predicates read — without this the predicates fail with "no-data".
        # 180s keeps the soak inside a single epoch (epochLength=400 slots
        # × 1s = 400s). The per-tick tolerance was widened from 2 to 3
        # in `verify.sh` so the natural f=0.5 propagation gaps no longer
        # trip p4.
        EVIDENCE_DIR="$EVD" ./soak.sh 180
        ./verify.sh "$EVD"
        ./stop.sh 2>/dev/null || true
        # `setup.sh` at the top of the next iteration wipes the entire
        # `evidence/` tree (it's part of $LD_EVIDENCE). Move this round's
        # output to a sibling `evidence-kept/` so the release-report
        # generator at the end can still see all 3 rounds.
        mkdir -p evidence-kept
        KEPT="evidence-kept/$(basename "$EVD")"
        cp -R "$EVD" "$KEPT"
        ROUND_DIRS+=("$KEPT")
    done
    "{{gate_scripts}}/generate-release-report.sh" \
        --preset extended \
        --output-dir "$REPO_ROOT/reports/devnet-validate" \
        "${ROUND_DIRS[@]}"
    echo "Extended report written to reports/devnet-validate/"

# ─── Preview Sandstone soak (BP-pair + bare-BP) ──────────────────────────────

# Launch the 6h orchestrated soak (Haskell relay + dugite BP).
soak-6h:
    ./scripts/soak/run-6h.sh

# Launch the 6h orchestrated soak using a bare BP (no local Haskell relay).
soak-bare-bp:
    ./scripts/soak/run-bare-bp.sh

# Show progress of a running 6h soak.
soak-status:
    ./scripts/soak/status-6h.sh

# ─── Monitoring (Prometheus + Grafana) ───────────────────────────────────────

# Start the local Prometheus + Grafana stack (Docker). Prometheus port defaults to 9090.
monitor-start prometheus_port="9090":
    PROMETHEUS_PORT={{prometheus_port}} ./scripts/monitoring/start.sh

# Stop the monitoring stack.
monitor-stop:
    ./scripts/monitoring/start.sh stop

# Show monitoring container status.
monitor-status:
    ./scripts/monitoring/start.sh status

# Tail the dugite Prometheus endpoint (port defaults to 12798).
watch-metrics port="12798":
    ./scripts/monitoring/watch-metrics.sh {{port}}

# ─── Validation rigs ─────────────────────────────────────────────────────────

# N2C compatibility suite: run dugite-cli queries against both nodes and diff.
compat-n2c *args="":
    ./scripts/validation/n2c-compat-test.sh {{args}}

# Leader-schedule N2C compatibility test.
compat-leader *args="":
    ./scripts/validation/leader-schedule-compat.sh {{args}}

# Submit N self-to-self transactions on preview (default 100).
submit-txs n="100":
    N={{n}} ./scripts/validation/submit-txs.sh

# Mempool stress: spam dugite with txs.
stress-test:
    ./scripts/validation/stress-test.sh

# Relay-fetch stress (long-running chain prefetch).
stress-relay:
    ./scripts/validation/relay-stress-test.sh

# Benchmark sweep over pipeline depths.
benchmark-pipeline:
    ./scripts/validation/benchmark-pipeline-depth.sh

# Enumerate cardano-cli's subcommand surface against dugite-cli's, both
# directions (#1006). Requires cardano-cli on PATH and dugite-cli built
# (cargo build -p dugite-cli); reports INCONCLUSIVE, never PASS, if either
# binary can't run. Override binaries with CARDANO_CLI_BIN / DUGITE_CLI_BIN.
cli-surface-parity:
    ./scripts/validation/cli-surface-parity.sh

# Self-test the surface-parity walker/parser against fixture stubs (no real
# binaries needed) — proves the MISSING/SUPERSET/stale-allowlist paths work,
# including a deliberate RED case.
cli-surface-parity-selftest:
    ./scripts/validation/cli-surface-parity-selftest.sh

# ─── Dual-decode validation (M5 pallas-removal infrastructure) ───────────────

# Local smoke run: serialization tests with DUGITE_DUAL_DECODE=panic (mirrors the PR CI job).
dual-decode-smoke:
    DUGITE_DUAL_DECODE=panic \
    cargo nextest run \
      -p dugite-serialization \
      --features dugite-serialization/pallas-shadow-decode \
      --no-fail-fast

# Run the dual-decode soak (NETWORK ∈ preview|preprod|mainnet|devnet; MAX_BLOCKS=0 is unlimited; FLAGS e.g. --with-mithril).
dual-decode-soak NETWORK="preview" MAX_BLOCKS="0" *FLAGS="":
    ./scripts/validation/dual-decode-soak.sh {{NETWORK}} {{MAX_BLOCKS}} {{FLAGS}}

# Summarise dual-decode mismatch artefacts (exit 0 = clean, 1 = mismatches found).
dual-decode-report DIR="./dual_decode_mismatches":
    python3 ./scripts/validation/dual-decode-report.py {{DIR}}

# ─── Upstream conformance ────────────────────────────────────────────────────
#
# Corpus republished from upstream Cardano repositories.  Pinned tag lives in
# tests/conformance/upstream/manifest.toml.  Workflow: download → run.

# Refresh vendored utxorpc/spec proto files to a specific upstream tag.
# Usage: just bump-utxorpc-spec v0.19.2
bump-utxorpc-spec TAG:
    bash scripts/dev/bump-utxorpc-spec.sh {{TAG}}

# Download every upstream fixture area at the pinned release tag.
download-upstream-fixtures:
    cargo xtask download-upstream-fixtures

# Download a single fixture area for iteration (e.g. plutus, ledger-rules, mithril).
download-upstream-fixtures-area AREA:
    cargo xtask download-upstream-fixtures --area {{AREA}}

# Run the full upstream conformance suite (UPLC + upstream_tests; reports real 0 skipped).
test-conformance: test-conformance-uplc test-conformance-upstream

# UPLC: 1009 plutus-core evaluation vectors (IntersectMBO/plutus 1.71.0.0), textual and flat.
test-conformance-uplc:
    DUGITE_REQUIRE_UPSTREAM=1 cargo nextest run -p dugite-uplc --features upstream-conformance --test conformance

# Every upstream golden test (cardano-base, cardano-ledger, cardano-node, ledger-rules, mithril, ouroboros-consensus, fixtures-status) in one binary.
test-conformance-upstream:
    DUGITE_REQUIRE_UPSTREAM=1 cargo nextest run -p dugite-conformance --features upstream-conformance --test upstream_tests

# Regenerate the conformance corpus tarballs locally (target/conformance-corpus/).
regenerate-corpus-local:
    bash scripts/regenerate-conformance-corpus/regenerate.sh --local

# ─── Conformance per-area filters (iteration only) ───────────────────────────
#
# Each recipe filters the `upstream_tests` binary to one area's tests.  The
# "N skipped" line nextest prints here is the count of tests for OTHER areas
# that the filter excluded — NOT a coverage gap.  Use `test-conformance-upstream`
# (or `test-conformance`) for the unfiltered run that reports 0 skipped.

# cardano-base: VRF v03 / v13 test vectors (`vrf*.txt`).
test-conformance-cardano-base:
    DUGITE_REQUIRE_UPSTREAM=1 cargo nextest run -p dugite-conformance --features upstream-conformance --test upstream_tests -E 'test(/^upstream_cardano_base_/) + test(cardano_base_vrf_checks)'

# cardano-ledger: golden block/tx decode + CDDL/PParams round-trips.
test-conformance-cardano-ledger:
    DUGITE_REQUIRE_UPSTREAM=1 cargo nextest run -p dugite-conformance --features upstream-conformance --test upstream_tests -E 'test(/^upstream_cardano_ledger_/) + test(cardano_ledger_golden_decodes)'

# cardano-node: genesis-spec JSON decode (Byron + Shelley + Alonzo + Conway).
test-conformance-cardano-node:
    DUGITE_REQUIRE_UPSTREAM=1 cargo nextest run -p dugite-conformance --features upstream-conformance --test upstream_tests -E 'test(/^upstream_cardano_node_/) + test(cardano_node_genesis_decodes)'

# ledger-rules: ImpSpec signal DECODE for the ExecSpecRule rules (POOL, CERT, ...). Applies no ledger rule.
test-conformance-ledger-rules-decode:
    DUGITE_REQUIRE_UPSTREAM=1 cargo nextest run -p dugite-conformance --features upstream-conformance --test upstream_tests -E 'test(/^upstream_ledger_rules_decode_/) + test(ledger_rules_signal_decode)'

# ledger-rules: every LEDGER and NEWEPOCH vector APPLIED through dugite and COMPARED with Haskell's st_out or its failures (~21,000), plus the checker's own tests.
test-conformance-ledger-rules-apply-compare:
    DUGITE_REQUIRE_UPSTREAM=1 cargo nextest run -p dugite-conformance --features upstream-conformance --test upstream_tests -E 'test(/^upstream_ledger_rules_apply_compare_/) + test(ledger_rules_apply_and_compare) + test(/^ledger_rules_bites::/) + test(/^ledger_rules_contract::/)'

# ledger-rules: the whole LEDGER/NEWEPOCH replay (parallel threads, one fresh thread per vector) with a summary; DUGITE_UPDATE_EXPECTED_RESULTS=1 rewrites the expected-results file (local only; refuses under CI).
ledger-rules-replay-report:
    cargo nextest run -p dugite-conformance --features upstream-conformance --test upstream_tests --run-ignored only -E 'test(ledger_rules_replay_report)' --no-capture

# mithril: certificate fixture verification.
test-conformance-mithril:
    DUGITE_REQUIRE_UPSTREAM=1 cargo nextest run -p dugite-conformance --features upstream-conformance --test upstream_tests -E 'test(/^upstream_mithril_/) + test(mithril_certificate_checks)'

# ouroboros-consensus: per-era golden block/header decode round-trips.
test-conformance-ouroboros-consensus:
    DUGITE_REQUIRE_UPSTREAM=1 cargo nextest run -p dugite-conformance --features upstream-conformance --test upstream_tests -E 'test(/^upstream_ouroboros_consensus_/) + test(ouroboros_consensus_golden_decodes)'

# fixtures-status: verify every required fixture file is present at the manifest-pinned release tag.
test-conformance-status:
    DUGITE_REQUIRE_UPSTREAM=1 cargo nextest run -p dugite-conformance --features upstream-conformance --test upstream_tests -E 'test(upstream_fixtures_status)'

# ─── Dev / release ───────────────────────────────────────────────────────────

# Regenerate docs/src/reference/third-party-licenses.md.
licenses:
    python3 ./scripts/dev/generate-licenses.py > docs/src/reference/third-party-licenses.md

# Prune stale worktree branches.
clean-worktrees:
    ./scripts/dev/cleanup-worktree-branches.sh

# Query the connected dugite-node socket for tip info.
query-tip *args="":
    ./scripts/dev/query-tip.sh {{args}}

# ─── Node-diversity conformance (#1114) ──────────────────────────────────────
#
# The four shared scenarios of https://pragma-org.github.io/node-diversity-conformance/.
# Pins: tests/conformance/node-diversity/corpora.toml.  Corpora land in the gitignored
# target/node-diversity/corpora; reports in target/node-diversity/reports.  Reporting never
# fails on a score, only a harness failure fails.  Phase 1 runners are stubs: the reports are
# schema-valid and carry NO result (see the .status.json beside each).

# Fetch and verify every pinned corpus (idempotent; fails on any pin mismatch).
ndc-fetch *components:
    scripts/node-diversity/fetch-corpora.sh {{components}}

# Offline self-test: a corrupted pin must fail the fetch, for the right reason.
ndc-selftest:
    scripts/node-diversity/test-fetch-corpora.sh

# The strict `ledger-rules` gate (#1125): verify the corpus, run the 368 fixtures through dugite's own
# validation path and compare with the committed expected-results contract, then check that every
# entry's issue is still open.  `DUGITE_NDC_UPDATE_SNAPSHOT=1 just ndc-gate` rewrites the raised-failure
# snapshot after a reviewed change.
ndc-gate:
    scripts/node-diversity/fetch-corpora.sh ledger-rules
    DUGITE_NDC_REQUIRE=1 cargo nextest run -p dugite-conformance --test ndc_ledger_rules --no-tests=fail
    scripts/node-diversity/check-expected-issues.sh

# Write one scenario's schema-validated report (ledger-rules, cbor-decoding, uplc-conformance, uplc-turbo).
# A generator that fails still leaves an error report (so the scenario can be published), and the recipe FAILS.
ndc-report scenario:
    #!/usr/bin/env bash
    set -euo pipefail
    # Verify the pins first, unless `ndc-reports` already did.
    [[ "${DUGITE_NDC_FETCHED:-}" == 1 ]] || scripts/node-diversity/fetch-corpora.sh >/dev/null
    out="${DUGITE_NDC_REPORTS_DIR:-target/node-diversity/reports}"
    case "$out" in /*) ;; *) out="$PWD/$out" ;; esac   # absolute or relative: the test runs in another directory
    mkdir -p "$out"
    case "{{scenario}}" in
        ledger-rules | uplc-conformance | uplc-turbo) targets=("{{scenario}}:{{scenario}}.json:conway") ;;
        cbor-decoding) targets=("cbor-decoding:cbor-decoding-conway.json:conway" "cbor-decoding:cbor-decoding-dijkstra.json:dijkstra") ;;
        *) echo "unknown scenario '{{scenario}}' (ledger-rules, cbor-decoding, uplc-conformance, uplc-turbo)" >&2; exit 2 ;;
    esac
    rc=0
    for target in "${targets[@]}"; do
        IFS=: read -r scenario file era <<<"$target"
        report="$out/$file"
        rm -f "$report" "$report.status.json"
        # A failing run still writes its report; carry on to the other era, fail at the end.
        # uplc-turbo measures time: it needs the release profile (the runner refuses a debug build).
        profile=(); [[ "$scenario" == uplc-turbo ]] && profile=(--cargo-profile release)
        DUGITE_NDC_REQUIRE=1 DUGITE_NDC_CBOR_ERA="$era" DUGITE_NDC_REPORT="$report" \
            cargo nextest run ${profile[@]+"${profile[@]}"} -p dugite-conformance --test ndc_reports --no-tests=fail \
            -E "test(=ndc_report_${scenario//-/_})" || { echo "ndc-report: the $scenario ($era) run FAILED" >&2; rc=1; }
        # A test that was skipped would pass without writing anything: insist on the file.
        if [[ ! -s "$report" || ! -s "$report.status.json" ]]; then
            echo "ndc-report: $report was not written" >&2
            rc=1
            continue
        fi
        status=$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["status"])' "$report.status.json")
        echo "ndc-report: $report ($status)"
        if [[ "$status" == error ]]; then
            echo "ndc-report: $report is an ERROR report: the generator failed (see $report.status.json)" >&2
            rc=1
        fi
    done
    # The README's claim, as a check: every budget equals cardano-node's and Amaru's published budget.
    if [[ "{{scenario}}" == uplc-turbo && -z "${DUGITE_NDC_TURBO_SAMPLE:-}" ]]; then
        DUGITE_NDC_REQUIRE=1 cargo nextest run --cargo-profile release -p dugite-conformance \
            --test ndc_uplc_turbo --run-ignored only --no-tests=fail \
            || { echo "ndc-report: the uplc-turbo budgets differ from the published reports" >&2; rc=1; }
    fi
    exit $rc

# A QUICK, NOT PUBLISHABLE uplc-turbo run: every 40th program, written to reports-quick/ so it can
# never be mistaken for the real report (its status is `stub`).  The full run is `just ndc-report uplc-turbo`.
ndc-turbo-quick:
    DUGITE_NDC_TURBO_SAMPLE=40 DUGITE_NDC_REPORTS_DIR=target/node-diversity/reports-quick just ndc-report uplc-turbo

# The ndc_reports and ndc_cbor_decoding test binaries against NDC's real schema.json files and the cbor dataset, with the corpus REQUIRED
# (a missing corpus fails instead of skipping): the red-proofs of the schema validation run here.
ndc-harness-test: ndc-fetch
    DUGITE_NDC_REQUIRE=1 cargo nextest run -p dugite-conformance --test ndc_reports --test ndc_cbor_decoding --no-tests=fail

# Write all four reports, schema-validated (cbor-decoding once per era), and run the harness tests
# with the corpus required.  Every step runs; the recipe fails if any step failed.
ndc-reports: ndc-fetch
    #!/usr/bin/env bash
    set -uo pipefail
    rc=0
    for scenario in ledger-rules cbor-decoding uplc-conformance uplc-turbo; do
        DUGITE_NDC_FETCHED=1 just ndc-report "$scenario" || rc=1
    done
    just ndc-harness-test || rc=1
    [[ $rc -eq 0 ]] || echo "ndc-reports: FAILED (see above)" >&2
    exit $rc

# Score the reports with NDC's own site builder (--preview) and print one line per scenario.
ndc-score:
    scripts/node-diversity/score-reports.sh
