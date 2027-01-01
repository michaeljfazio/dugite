#!/usr/bin/env bash
# The core rounds of the devnet-validate skill (SKILL.md: Round 1, 1p, 2 and 3), each on its own
# fresh devnet, one after the other, without anything to type in between.
#
#   ./core-rounds.sh                 1 1p 2 3
#                                    inside Dijkstra: 1 1p 2 endorser 3
#   ./core-rounds.sh 1 3             only these, in this order; 3 always has to be the last
#
# `endorser` is endorser-round.sh: endorser blocks and certificates of both sides. It is no round
# of the skill, and only Dijkstra has it.
#
# LD_START_PV (setup.sh) chooses the protocol version: 11 by default, 12 for rounds inside
# Dijkstra, which also need DUGITE_BIN / DUGITE_CLI built with protocol version 12.
#
# Every command of the rounds gets a line in evidence/round<N>-<time>/steps.csv with its exit
# code. A step that fails does not end the round, so that one run shows all failures; the script
# exits 1 if any step failed. The commands' output is in steps.log beside it.
set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")" || exit 2
. ./lib/common.sh
. ./lib/metrics.sh
require_oracle
export DUGITE_BIN DUGITE_CLI="${DUGITE_CLI:-$LD_REPO_ROOT/target/release/dugite-cli}"

# The skill is not in the repository. A worktree without a copy uses the main checkout's.
SK="${LD_SKILL_SCRIPTS_DIR:-$LD_REPO_ROOT/.claude/skills/devnet-validate/scripts}"
if [ ! -d "$SK" ]; then
    _git="$(git -C "$LD_REPO_ROOT" rev-parse --path-format=absolute --git-common-dir)"
    SK="${_git%/.git}/.claude/skills/devnet-validate/scripts"
fi
[ -d "$SK" ] || die "no devnet-validate scripts at $SK"

FAILED=0
EVD=""

# step <name> <command...>
step() {
    local name="$1" rc t0; shift
    t0=$(date +%s)
    log_info "[$(date +%H:%M:%S)] $name"
    { echo; echo "##### $name: $*"; } >> "$EVD/steps.log"
    "$@" >> "$EVD/steps.log" 2>&1; rc=$?
    echo "$(date -u +%Y-%m-%dT%H:%M:%SZ),$name,$rc,$(($(date +%s) - t0))" >> "$EVD/steps.csv"
    if [ "$rc" -ne 0 ]; then FAILED=$((FAILED + 1)); log_error "$name: exit $rc (see $EVD/steps.log)"; fi
    return "$rc"
}

# start_round <name> [VAR=value...]: a fresh devnet, 30 s old, and the round's evidence directory.
start_round() {
    local name="$1" log; shift
    log="$LD_ROOT/.setup-$name.log"
    if ! { ./stop.sh; env "$@" ./setup.sh && ./run.sh; } > "$log" 2>&1; then
        tail -5 "$log" >&2
        ./stop.sh >/dev/null 2>&1
        die "round $name: the devnet did not start (see $log)"
    fi
    # setup.sh may have changed the era that cardano-cli has to speak.
    . ./lib/common.sh
    EVD="$LD_EVIDENCE/round$name-$(date -u +%Y%m%dT%H%M%SZ)"
    mkdir -p "$EVD"
    mv "$log" "$EVD/setup.log"
    echo "ts,step,exit,seconds" > "$EVD/steps.csv"
    log_info "=== round $name: $EVD"
    sleep 30
}

# end_round: the logs belong to the evidence; the next setup.sh deletes them.
end_round() {
    ./stop.sh >> "$EVD/steps.log" 2>&1
    mkdir -p "$EVD/logs"; cp "$LD_LOGS"/*.log "$EVD/logs/"
    log_info "=== done: $(awk -F, 'NR > 1 && $3 != 0 { n++ } END { print n + 0 }' "$EVD/steps.csv") failed step(s) in $EVD/steps.csv"
}

# One health probe. With f = 0.5 a slot has no leader every second time, so one probe in 64 finds a
# tip older than the 5 s that the probe allows, with every node healthy. Such a probe is repeated
# once after 20 s, which a stalled node does not pass. No other anomaly gets a second chance.
healthy() {
    local out others
    out=$("$SK/health-probe.sh" --verbose 2>&1) && { echo "$out" >> "$EVD/health-probe.log"; return 0; }
    echo "$out" >> "$EVD/health-probe.log"
    others=$(sed -n '/^verdict:/,$p' <<<"$out" | grep '^ *- ' | grep -cvE 'tip_age=|wall-clock NOT advancing')
    [ "$others" = 0 ] || return 1
    grep -q '^verdict: SICK' <<<"$out" || return 1
    sleep 20
    "$SK/health-probe.sh" --verbose >> "$EVD/health-probe.log" 2>&1
}

# The slots of this epoch in which each pool is leader, as cardano-node has them. A gap in the chain is
# chance or a missed block, and only this tells which.
keep_schedule() {
    local pool out epoch
    epoch=$(timeout 20 cardano-cli conway query tip --testnet-magic "$LD_MAGIC" \
        --socket-path "$LD_CARDANO_BP_SOCK" | jq -r .epoch)
    for pool in pool1 pool2; do
        [ "$pool" = pool1 ] || [ -f "$LD_GENESIS/.two-forgers" ] || continue
        out="$EVD/leadership-epoch${epoch:?}-$pool.json"
        [ ! -s "$out" ] || continue
        timeout 60 cardano-cli conway query leadership-schedule --testnet-magic "$LD_MAGIC" \
            --socket-path "$LD_CARDANO_BP_SOCK" --genesis "$LD_GENESIS/shelley-genesis.json" \
            --cold-verification-key-file "$LD_KEYS/$pool/cold.vkey" \
            --vrf-signing-key-file "$LD_KEYS/$pool/vrf.skey" --current --output-json --out-file "$out"
    done
}

# soak_watched <seconds>: soak.sh with the health probe every 55 s. Every probe has to be healthy.
soak_watched() {
    local sick=0 n=0 soak
    EVIDENCE_DIR="$EVD" ./soak.sh "$1" & soak=$!
    sleep 20
    while kill -0 "$soak" 2>/dev/null; do
        n=$((n + 1))
        healthy || sick=$((sick + 1))
        keep_schedule || echo "no leadership schedule at probe $n"
        sleep 55
    done
    wait "$soak" || { echo "soak.sh failed"; return 1; }
    echo "health probes: $n, not healthy: $sick"
    [ "$n" -gt 0 ] && [ "$sick" -eq 0 ]
}

# The chaos suite kills the only forger on purpose, and a block it was forging may then lose:
# TraceDidntAdoptBlock. The allowlist applies only if that kill is in the evidence.
analyze() {
    if grep -q ',sigkill,' "$EVD/chaos-events.csv" 2>/dev/null; then
        "$SK/analyze-evidence.sh" "$EVD" --allowed-errors "$LD_ROOT/chaos/chaos.allowed-errors"
    else
        "$SK/analyze-evidence.sh" "$EVD"
    fi
}

round_1() {
    start_round 1
    step zoo-setup       ./tx-zoo/run-all.sh --setup
    step tx-zoo          env EVIDENCE_DIR="$EVD" ./tx-zoo/run-all.sh
    step cli-parity      ./tx-zoo/09-cli-parity/run.sh "$EVD"
    step cross-validate  ./tx-zoo/cross-validate-cli.sh
    cp tx-zoo/state/cross-validate.csv "$EVD/" 2>/dev/null
    step protocols       ./protocols/run.sh "$EVD"
    step rpc             ./rpc/run.sh "$EVD"
    # Before chaos: a restarted node starts its counters again.
    step metric-audit    "$SK/metric-audit.sh" --verbose
    step forge-checks    forge_checks_on_time "$LD_DUGITE_BP_METRICS_PORT"
    step chaos           ./chaos/run.sh "$EVD"
    step soak            soak_watched 120
    step verify          ./verify.sh "$EVD"
    step analyze         analyze
    end_round
}

round_1p() {
    start_round 1p
    step zoo-setup       ./tx-zoo/run-all.sh --setup
    step parity-matrix   "$SK/bidirectional-parity.sh" --out "$EVD/parity-matrix.csv"
    step soak            soak_watched 120
    step verify          ./verify.sh "$EVD"
    step analyze         analyze
    end_round
}

# Treasury and reserves, as integers, at one moment on both nodes.
pots_equal() {
    local i d_t d_r h h_t h_r
    for i in 1 2 3 4 5; do
        d_t=$(metric_counter "$LD_DUGITE_BP_METRICS_PORT" dugite_treasury_lovelace)
        d_r=$(metric_counter "$LD_DUGITE_BP_METRICS_PORT" dugite_reserves_lovelace)
        h=$(timeout 60 cardano-cli conway query ledger-state --testnet-magic "$LD_MAGIC" \
                --socket-path "$LD_CARDANO_BP_SOCK" --output-json \
            | jq -r '.stateBefore.esChainAccountState // .esChainAccountState | "\(.treasury) \(.reserves)"')
        h_t="${h% *}"; h_r="${h#* }"
        echo "treasury dugite=$d_t haskell=$h_t; reserves dugite=$d_r haskell=$h_r"
        if [ -n "$d_t" ] && [ "$d_t" = "$h_t" ] && [ "$d_r" = "$h_r" ]; then
            [ "$d_t" != 0 ] || { echo "the treasury is still 0: no reward update was applied"; return 1; }
            return 0
        fi
        sleep 10    # one of the two may just have crossed a boundary
    done
    return 1
}

# Three submitters run at once in round 2: soak.sh, the payments and the governance scripts. With
# one wallet they pick each other's inputs, and the node refuses the second, as it has to. So the
# last two pay from a genesis delegator each.
# as_delegator <n> <command...>
as_delegator() {
    local d="$LD_GENESIS/stake-delegators/delegator$1" a="$EVD/delegator$1.addr"; shift
    cardano-cli conway address build --payment-verification-key-file "$d/payment.vkey" \
        --stake-verification-key-file "$d/staking.vkey" --testnet-magic "$LD_MAGIC" --out-file "$a" || return 1
    env ZOO_PAY_ADDR_FILE="$a" ZOO_PAY_SKEY="$d/payment.skey" ZOO_PAY_VKEY="$d/payment.vkey" "$@"
}
# Every payment has to arrive.
payments_ok() {
    local paid others
    paid=$(grep -c ',PASS,' "$EVD/payments.csv"); others=$(grep -cvE ',PASS,|^ts,' "$EVD/payments.csv")
    echo "payments: $paid arrived, $others did not"
    [ "$paid" -ge 20 ] && [ "$others" -eq 0 ]
}

# 600-slot epochs and 1800 s: with 400 the window in which the parameter update is only
# "potential" is too short for the futurePParams sampler (epoch-long.json explains it).
round_2() {
    local payments gov fpp rsp epoch
    export LD_EPOCH_LENGTH=600
    start_round 2 LD_SHELLEY_SPEC_EXTRA="$PWD/config/spec/overlays/epoch-long.json"
    step zoo-setup ./tx-zoo/run-all.sh --setup
    ( while :; do as_delegator 2 env ZOO_RESULTS_CSV="$EVD/payments.csv" ./tx-zoo/01-bookkeeping/01a-simple-pay.sh >> "$EVD/payments.log" 2>&1; sleep 20; done ) & payments=$!
    "$SK/futurepparams-boundary-parity.sh" --seconds 1800 --out "$EVD/futurepparams-parity.csv" > "$EVD/futurepparams.log" 2>&1 & fpp=$!
    "$SK/ratify-state-parity.sh" --seconds 1800 --out "$EVD/ratify-state-parity.csv" > "$EVD/ratify-state.log" 2>&1 & rsp=$!
    as_delegator 3 ./tx-zoo/run-all.sh 04-stake 05-governance-certs 10-gov-lifecycle > "$EVD/gov-lifecycle.log" 2>&1 & gov=$!
    step soak            soak_watched 1800
    kill "$payments" 2>/dev/null
    step payments        payments_ok
    step gov-lifecycle   wait "$gov"
    step futurepparams   wait "$fpp"
    step ratify-state    wait "$rsp"
    epoch=$(cardano-cli query tip --testnet-magic "$LD_MAGIC" --socket-path "$LD_DUGITE_BP_SOCK" | jq -r '.epoch // 0')
    step epoch-2-reached test "$epoch" -ge 2
    step pots            pots_equal
    step forge-checks    forge_checks_on_time "$LD_DUGITE_BP_METRICS_PORT"
    step verify          ./verify.sh "$EVD"
    step analyze         analyze
    end_round
    unset LD_EPOCH_LENGTH
}

round_3() {
    local before after
    start_round 3
    sleep 30
    before=$(cardano-cli query tip --testnet-magic "$LD_MAGIC" --socket-path "$LD_DUGITE_BP_SOCK" | jq -r .block)
    kill "$(cat state/dugite-bp.pid)"
    sleep 90
    step restart         "$SK/restart-dugite-bp.sh"
    sleep 60
    after=$(cardano-cli query tip --testnet-magic "$LD_MAGIC" --socket-path "$LD_DUGITE_BP_SOCK" | jq -r .block)
    echo "block before the restart: ${before:-unreadable}, 60 s after it: ${after:-unreadable}" >> "$EVD/steps.log"
    step tip-advanced    test "${after:-0}" -gt "${before:-999999999}"
    step health-60s      "$SK/health-probe.sh" --verbose
    step soak            soak_watched 60
    step verify          ./verify.sh "$EVD"
    step analyze         analyze
    end_round
}

# It makes its own devnet and evidence directory.
round_endorser() {
    log_info "=== round endorser"
    ./endorser-round.sh || { FAILED=$((FAILED + 1)); log_error "endorser: exit 1"; }
}

if [ $# -eq 0 ]; then
    set -- 1 1p 2 3
    [ "${LD_START_PV:-11}" != 12 ] || set -- 1 1p 2 endorser 3
fi
for r in "$@"; do
    case "$r" in 1|1p|2|3) ;;
        endorser) [ "${LD_START_PV:-11}" = 12 ] || die "the endorser round needs LD_START_PV=12" ;;
        *) die "unknown round '$r' (1, 1p, 2, 3 or endorser)" ;; esac
done
for r in "$@"; do "round_$r"; done
if [ "$FAILED" -eq 0 ]; then log_info "core rounds: all steps passed"; else log_error "core rounds: $FAILED step(s) failed"; exit 1; fi
