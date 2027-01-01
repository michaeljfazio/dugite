#!/usr/bin/env bash
# Self test of the tx-zoo's results, without a node: does every case leave a row, and does a refusal
# count only as the constructor that the case asks for?
set -euo pipefail
ZOO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../tx-zoo" && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

failures=0
same() { # <what> <got> <want>
    if [ "$2" = "$3" ]; then echo "ok   $1"; else
        echo "FAIL $1: '$2', want '$3'"
        failures=$((failures + 1))
    fi
}
export ZOO_LOGS="$TMP" ZOO_RESULTS_CSV="$TMP/results.csv"
ZOO_SOCKET=none LD_MAGIC=42 ZOO_LIB="$ZOO/lib"
zoo_ok() { :; }
zoo_fail() { :; }
eval "$(sed -n '/^zoo_record() {$/,/^}$/p; /^zoo_run_case() {$/,/^}$/p' "$ZOO/lib/tx-zoo-common.sh")"

case_() { # <what> <body of the case> <want: exit, then the rows>
    local rc=0
    printf '#!/bin/bash\n%s\n' "$2" > "$TMP/99a-case.sh"; chmod +x "$TMP/99a-case.sh"
    : > "$ZOO_RESULTS_CSV.rows"; echo "ts,name,status,txid,detail" > "$ZOO_RESULTS_CSV"
    echo "t,99a-case,PASS,,of an earlier run" >> "$ZOO_RESULTS_CSV"
    zoo_run_case "$TMP/99a-case.sh" || rc=$?
    same "$1" "$rc$(tail -n +3 "$ZOO_RESULTS_CSV" | cut -d, -f3,5 | sed 's/^/ /' | tr -d '\n')" "$3"
}
ROW='echo "t,99a-case,%s,,why" >> "$ZOO_RESULTS_CSV"'
case_ "a pass" "${ROW/\%s/PASS}" "0 PASS,why"
case_ "a failure" "${ROW/\%s/FAIL}; exit 1" "1 FAIL,why"
case_ "an end without a row" "exit 1" "1 FAIL,harness: no result: exit 1 without a row"
case_ "exit 0 without a row" "exit 0" "1 FAIL,harness: no result: exit 0 without a row"

# The three helpers, with a cardano-cli that gives a fixed answer.
cardano-cli() { printf '%s\n' "$ANSWER"; return 1; }
OWN='Error: ShelleyTxValidationError (DijkstraApplyTxError (LedgerFailure (GovCertFailure (RuleName x))))'
TEXT='Error: ShelleyTxValidationError (DijkstraApplyTxError (MempoolFailure "RuleName { x: 1 }" :| []))'
OTHER='Error: ShelleyTxValidationError (DijkstraApplyTxError (LedgerFailure (UtxoFailure (OtherRule x))))'
. "$ZOO/14-gov-negatives/_gov-neg-helper.sh"
. "$ZOO/16-cert-negatives/_cert-neg-helper.sh"
. "$ZOO/18-plutus-edges/_edge-helper.sh"
helper() { # <function>
    local out answer want
    for answer in OWN TEXT OTHER; do
        ANSWER="${!answer}"
        case $answer in
            OWN) want="PASS,rejected-RuleName" ;;
            TEXT) want="FAIL,degraded-to-mempool-failure-want-RuleName" ;;
            OTHER) want="FAIL,rejected-wrong-reason-want-RuleName" ;;
        esac
        rm -f "$ZOO_RESULTS_CSV"
        # A shell of its own with errexit, as a case is: a helper that dies leaves no row.
        (set -e; "$1" name signed RuleName) >/dev/null 2>&1 &
        wait $! || true
        out=$(tail -n +2 "$ZOO_RESULTS_CSV" 2>/dev/null | cut -d, -f3,5 || true)
        same "$1: $answer" "$out" "$want"
    done
}
helper expect_gov_rejection
helper expect_cert_rejection
helper expect_utxo_rejection

if [ "$failures" -eq 0 ]; then echo "ALL PASS"; else echo "$failures FAILED"; exit 1; fi
