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
# The replies of both nodes: what submit-raw.py would print for the socket.
LD_RELAY_SOCK=relay LD_CARDANO_BP_SOCK=cbp CARDANO_CLI_BIN=tip
tip() { echo '{"era": "Dijkstra"}'; }
sleep() { :; }
python3() { if [ "$3" = relay ]; then echo "$OURS"; else echo "$THEIRS"; fi; }
WANTED="refused: 820281820781820182ab" SPENT="refused: 8202818207818103"
OURS="$WANTED" THEIRS="$WANTED"
eval "$(sed -n '/^zoo_same_refusal() {$/,/^}$/p' "$ZOO/lib/tx-zoo-common.sh")"
OWN='Error: ShelleyTxValidationError (DijkstraApplyTxError (LedgerFailure (GovCertFailure (RuleName x))))'
TEXT='Error: ShelleyTxValidationError (DijkstraApplyTxError (MempoolFailure "RuleName { x: 1 }" :| []))'
OTHER='Error: ShelleyTxValidationError (DijkstraApplyTxError (LedgerFailure (UtxoFailure (OtherRule x))))'
. "$ZOO/14-gov-negatives/_gov-neg-helper.sh"
. "$ZOO/16-cert-negatives/_cert-neg-helper.sh"
. "$ZOO/18-plutus-edges/_edge-helper.sh"
helper() { # <function> [<reply> <what the row says of it>]
    local out answer want
    for answer in OWN TEXT OTHER; do
        ANSWER="${!answer}"
        case $answer in
            OWN) want="PASS,rejected-RuleName${3:-}" ;;
            TEXT) want="FAIL,degraded-to-mempool-failure-want-RuleName" ;;
            OTHER) want="FAIL,rejected-wrong-reason-want-RuleName" ;;
        esac
        rm -f "$ZOO_RESULTS_CSV"
        # A shell of its own with errexit, as a case is: a helper that dies leaves no row.
        (set -e; "$1" name signed RuleName "${2:-}") >/dev/null 2>&1 &
        wait $! || true
        out=$(tail -n +2 "$ZOO_RESULTS_CSV" 2>/dev/null | cut -d, -f3,5 || true)
        same "$1: $answer" "$out" "$want"
    done
}
helper expect_gov_rejection
BOTH=" dugite-relay=${WANTED#refused: } cardano-bp=${WANTED#refused: }"
helper expect_cert_rejection "^820281820781820182" "$BOTH"
helper expect_utxo_rejection

replies() { # <what> <relay's> <cardano-bp's>: the name was right, the replies compared are not
    ANSWER="$OWN" OURS="$2" THEIRS="$3"
    rm -f "$ZOO_RESULTS_CSV"
    expect_cert_rejection name signed RuleName "^820281820781820182" >/dev/null 2>&1 || true
    same "$1" "$(tail -n +2 "$ZOO_RESULTS_CSV" | cut -d, -f3,5)" \
        "FAIL,replies-differ-or-not-RuleName: dugite-relay=${2#refused: } cardano-bp=${3#refused: }"
}
replies "the replies differ" "$WANTED" "${WANTED}cd"
replies "both say that the inputs are spent" "$SPENT" "$SPENT"
replies "both accept" accepted accepted
replies "both close the connection" "refused: the node closed the connection" "refused: the node closed the connection"

if [ "$failures" -eq 0 ]; then echo "ALL PASS"; else echo "$failures FAILED"; exit 1; fi
