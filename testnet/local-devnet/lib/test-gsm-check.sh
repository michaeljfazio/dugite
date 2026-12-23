#!/usr/bin/env bash
# Self-test for lib/gsm-check.sh: the Genesis round's GSM readers and its
# pass/fail decision, driven with canned metric and log output (no devnet).
#
# Pins:
#   1. dugite PreSyncing after the window -> FAIL (RED: the stuck relay).
#   2. dugite CaughtUp -> PASS.
#   3. dugite Syncing after the window -> FAIL (the shape a stuck dugite relay
#      actually takes on a fresh devnet; see gsm_verdict).
#   4. Unreadable -> FAIL: no metrics, an unreachable port under
#      `set -euo pipefail` exactly as run-genesis.sh pipes it, a gauge without
#      the consensus-mode line, a garbage value.
#   5. dugite in Praos mode (inert gauge) -> FAIL as not-genesis, never read
#      as a state.
#   6. cardano-node metric (`_int` and bare names) and log-event fallback map
#      to the same verdicts; the LAST log event wins.
#   7. The relay reader and the poll loop, with `curl` replaced: the verdict is
#      the last poll's reading and names its source; the deadline ends the loop.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
. "$SCRIPT_DIR/gsm-check.sh"

FAIL=0
# expect <label> <want: pass|fail> <state-word>
expect() {
    local label="$1" want="$2" state="$3" msg got
    if msg="$(gsm_verdict "$RELAY" "$state")"; then got=pass; else got=fail; fi
    if [ "$got" = "$want" ]; then
        echo "ok:   $label -> $got ($msg)"
    else
        echo "FAIL: $label -> got $got, want $want ($msg)"
        FAIL=1
    fi
}
# expect_word <label> <got-word> <want-word>
expect_word() {
    if [ "$2" = "$3" ]; then echo "ok:   $1 reads '$2'"; else echo "FAIL: $1 read '$2', want '$3'"; FAIL=1; fi
}

dugite_metrics() { # dugite_metrics <consensus_mode> <gsm_state>
    cat <<EOF
# HELP dugite_consensus_mode Active consensus mode: 0=Praos, 1=Ouroboros Genesis
# TYPE dugite_consensus_mode gauge
dugite_consensus_mode $1
# HELP dugite_gsm_state Genesis State Machine state: 0=PreSyncing, 1=Syncing, 2=CaughtUp
# TYPE dugite_gsm_state gauge
dugite_gsm_state $2
dugite_loe_tip_slot 0
EOF
}

RELAY=dugite-relay
echo "== dugite metrics =="
s="$(dugite_metrics 1 0 | gsm_read_dugite_metrics)"; expect_word "genesis, gsm 0" "$s" PreSyncing
expect "1. dugite PreSyncing after the window" fail "$s"
s="$(dugite_metrics 1 2 | gsm_read_dugite_metrics)"; expect_word "genesis, gsm 2" "$s" CaughtUp
expect "2. dugite CaughtUp" pass "$s"
s="$(dugite_metrics 1 1 | gsm_read_dugite_metrics)"; expect_word "genesis, gsm 1" "$s" Syncing
expect "3. dugite Syncing after the window" fail "$s"

s="$(printf '' | gsm_read_dugite_metrics)"; expect_word "empty scrape" "$s" ""
expect "4a. empty scrape" fail "$s"
# Port 1 on loopback: nothing listens, curl exits non-zero. This is the exact
# pipeline shape run-genesis.sh uses, under the same shell options.
s="$(curl -s --max-time 2 "http://127.0.0.1:1/metrics" 2>/dev/null | gsm_read_dugite_metrics || true)"
expect_word "unreachable metrics port" "$s" ""
expect "4b. unreachable metrics port" fail "$s"
s="$(printf 'dugite_gsm_state 2\n' | gsm_read_dugite_metrics)"; expect_word "gauge without consensus mode" "$s" ""
expect "4c. gauge without consensus mode" fail "$s"
s="$(dugite_metrics 1 7 | gsm_read_dugite_metrics)"; expect_word "gsm 7" "$s" ""
expect "4d. out-of-range gauge" fail "$s"
expect "4e. unknown state word" fail "Bogus"

s="$(dugite_metrics 0 0 | gsm_read_dugite_metrics)"; expect_word "praos, gsm 0" "$s" not-genesis
expect "5a. Praos-mode node, inert gauge 0" fail "$s"
s="$(dugite_metrics 0 2 | gsm_read_dugite_metrics)"; expect_word "praos, gsm 2" "$s" not-genesis
expect "5b. Praos-mode node, gauge 2 not trusted" fail "$s"

RELAY=cardano-bp
echo "== cardano-node metrics =="
s="$(printf 'cardano_node_metrics_blockNum_int 12\ncardano_node_metrics_GSM_state_int 2\n' | gsm_read_cardano_metrics)"
expect_word "GSM_state_int 2" "$s" CaughtUp
expect "6a. cardano CaughtUp (metric)" pass "$s"
s="$(printf 'cardano_node_metrics_GSM_state_int 0\n' | gsm_read_cardano_metrics)"
expect_word "GSM_state_int 0" "$s" PreSyncing
expect "6b. cardano PreSyncing (metric)" fail "$s"
s="$(printf 'cardano_node_metrics_GSM_state 1.0\n' | gsm_read_cardano_metrics)"
expect_word "bare GSM_state 1.0" "$s" Syncing
expect "6c. cardano Syncing (metric)" fail "$s"
s="$(printf 'cardano_node_metrics_blockNum_int 12\n' | gsm_read_cardano_metrics)"
expect_word "no GSM metric" "$s" ""
expect "6d. cardano metric absent" fail "$s"

echo "== cardano-node log fallback =="
s="$(printf '%s\n' \
    '{"ns":"Consensus.GSM.InitializedInPreSyncing","data":{"kind":"GsmEventInitializedInPreSyncing"}}' \
    '{"ns":"Consensus.GSM.PreSyncingToSyncing","data":{"kind":"GsmEventPreSyncingToSyncing"}}' \
    '{"ns":"Consensus.GSM.EnterCaughtUp","data":{"kind":"GsmEventEnterCaughtUp"}}' | gsm_read_cardano_log)"
expect_word "log ends EnterCaughtUp" "$s" CaughtUp
expect "6e. cardano CaughtUp (log)" pass "$s"
s="$(printf '%s\n' \
    '{"data":{"kind":"GsmEventEnterCaughtUp"}}' \
    '{"data":{"kind":"GsmEventLeaveCaughtUp"}}' | gsm_read_cardano_log)"
expect_word "log ends LeaveCaughtUp" "$s" PreSyncing
expect "6f. cardano left CaughtUp (log, last event wins)" fail "$s"
s="$(printf '%s\n' '{"data":{"kind":"GsmEventInitializedInPreSyncing"}}' | gsm_read_cardano_log)"
expect_word "log only InitializedInPreSyncing" "$s" PreSyncing
expect "6g. cardano PreSyncing (log)" fail "$s"
s="$(printf '%s\n' '{"ns":"ChainDB.AddBlockEvent"}' | gsm_read_cardano_log)"
expect_word "log without GSM events" "$s" ""
expect "6h. cardano log has no GSM event" fail "$s"

echo "== relay named in the message =="
msg="$(gsm_verdict cardano-bp PreSyncing || true)"
case "$msg" in
    *cardano-bp*PreSyncing*) echo "ok:   failure message names the relay: $msg" ;;
    *) echo "FAIL: failure message does not name the relay: $msg"; FAIL=1 ;;
esac

echo "== relay reader and poll loop =="
LD_DUGITE_RELAY_METRICS_PORT=1
CARDANO_BP_PROM_PORT=2
LD_LOGS="$(mktemp -d)"
trap 'rm -f "$LD_LOGS/cardano-bp.log" "$LD_LOGS/reads"; rmdir "$LD_LOGS"' EXIT
printf '%s\n' '{"data":{"kind":"GsmEventEnterCaughtUp"}}' > "$LD_LOGS/cardano-bp.log"
# The dugite relay answers CaughtUp once and then times out; cardano-bp serves
# no GSM metric, so its log is read.
curl() {
    case "$*" in
        *:1/metrics*)
            echo x >> "$LD_LOGS/reads"
            [ "$(grep -c x "$LD_LOGS/reads")" = 1 ] || return 28
            dugite_metrics 1 2 ;;
        *) return 7 ;;
    esac
}
: > "$LD_LOGS/reads"
if out="$(gsm_wait "$(($(date -u '+%s') + 30))" 1 dugite-relay cardano-bp)"; then got=pass; else got=fail; fi
expect_word "7a. both CaughtUp in one poll ($out)" "$got" pass
expect_word "7b. reads of the dugite relay" "$(grep -c x "$LD_LOGS/reads")" 1
case "$out" in
    *"dugite-relay GSM state CaughtUp (read from the metric)"*"cardano-bp GSM state CaughtUp (read from the log)"*)
        echo "ok:   7c. each verdict names its source" ;;
    *) echo "FAIL: 7c. sources missing: $out"; FAIL=1 ;;
esac

curl() { case "$*" in *:1/metrics*) dugite_metrics 1 1 ;; *) return 7 ;; esac; }
start="$(date -u '+%s')"
if out="$(gsm_wait "$((start + 3))" 1 dugite-relay cardano-bp)"; then got=pass; else got=fail; fi
expect_word "7d. a relay stays in Syncing" "$got" fail
took=$(($(date -u '+%s') - start))
if [ "$took" -ge 3 ] && [ "$took" -le 20 ]; then
    echo "ok:   7e. the deadline ended the loop after ${took}s"
else
    echo "FAIL: 7e. the loop took ${took}s for a 3s deadline"; FAIL=1
fi

curl() { return 7; }
: > "$LD_LOGS/cardano-bp.log"
if out="$(gsm_wait 0 1 dugite-relay cardano-bp)"; then got=pass; else got=fail; fi
expect_word "7f. nothing readable, deadline already past" "$got" fail
case "$out" in
    *"dugite-relay GSM state could not be read"*"cardano-bp GSM state could not be read"*)
        echo "ok:   7g. both are reported as unread" ;;
    *) echo "FAIL: 7g. $out"; FAIL=1 ;;
esac
unset -f curl

if [ "$FAIL" = 0 ]; then
    echo "ALL PASS"
else
    echo "SELF-TEST FAILED"
    exit 1
fi
