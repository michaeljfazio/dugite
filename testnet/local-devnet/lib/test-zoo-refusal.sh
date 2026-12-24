#!/usr/bin/env bash
# Self test of the tx-zoo's negative cases, without a node: when does a failed submit count as a
# refusal, and do the transactions that cardano-cli cannot build come out right?
set -uo pipefail
LIB="$(cd "$(dirname "${BASH_SOURCE[0]}")/../tx-zoo/lib" && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

failures=0
same() { # <what> <got> <want>
    if [ "$2" = "$3" ]; then echo "ok   $1"; else
        echo "FAIL $1: '$2', want '$3'"
        failures=$((failures + 1))
    fi
}

# The helpers as the cases use them, with a cardano-cli that gives a fixed answer.
ZOO_LIB="$LIB" ZOO_LOGS="$TMP" LD_MAGIC=42 ZOO_SOCKET=none
zoo_ok() { :; }
zoo_fail() { :; }
zoo_record() { echo "$2 $4"; }
zoo_record_env_skip() { echo "SKIP env:$2"; }
cardano-cli() { echo submitted >> "$TMP/submits"; printf '%s\n' "$ANSWER"; return "$EXIT"; }
OLD="$TMP/$(basename "$0" .sh).refusal.txt"
echo old > "$OLD"
eval "$(sed -n '/^# ---- Negative-test helpers ----$/,/^}$/p' "$LIB/tx-zoo-common.sh")"
eval "$(sed -n '/^zoo_expect_failure() {$/,/^}$/p' "$LIB/tx-zoo-common.sh")"

same "an old answer is gone before the case starts" "$(cat "$OLD" 2>/dev/null)" ""

GOOD="$TMP/good.signed"
echo '{"type": "Tx ConwayEra", "cborHex": "84a0a0f5f6"}' > "$GOOD"
: > "$TMP/empty.signed"
echo '{"type": "Tx ConwayEra", "cborHex": ""}' > "$TMP/hollow.signed"

RULE=ValueNotConservedUTxO
# cardano-node 11.2.4 on a transaction with one spent and one unspent input, shortened.
REFUSED='Error: Error while submitting tx: ShelleyTxValidationError ShelleyBasedEraConway (ConwayApplyTxError (ConwayUtxowFailure (UtxoFailure (BadInputsUTxO x)) :| [ConwayUtxowFailure (UtxoFailure (ValueNotConservedUTxO y))]))'
# cardano-cli 11.7 without a node.
NO_SOCKET='Error: Error while submitting tx: Network.Socket.connect: <socket: 13>: does not exist (No such file or directory)'

expect() { # <what> <want-exit> <want-record> <signed> <rule> <submit-exit> <submit-answer>
    local got rc
    EXIT="$6" ANSWER="$7"
    got=$(zoo_expect_failure case "$1" "$4" "$5"); rc=$?
    same "$1" "$rc $got" "$2 $3"
}
expect "missing file" 1 "FAIL harness: no-signed-tx: none.signed does not exist" "$TMP/none.signed" "$RULE" 1 "$REFUSED"
expect "empty file" 1 "FAIL harness: no-signed-tx: empty.signed is empty" "$TMP/empty.signed" "$RULE" 1 "$REFUSED"
expect "file without a transaction" 1 "FAIL harness: no-signed-tx: hollow.signed holds no transaction" "$TMP/hollow.signed" "$RULE" 1 "$REFUSED"
expect "missing file, no rule" 1 "FAIL harness: no-signed-tx: none.signed does not exist" "$TMP/none.signed" "" 1 "$REFUSED"
same "nothing was submitted without a transaction" "$(cat "$TMP/submits" 2>/dev/null)" ""
expect "the expected rule" 0 "PASS rejected-$RULE" "$GOOD" "$RULE" 1 "$REFUSED"
same "the answer is kept" "$(cat "$TMP/case.refusal.txt")" "$REFUSED"
expect "another rule" 1 "FAIL rejected-wrong-reason-want-MaxTxSizeUTxO" "$GOOD" MaxTxSizeUTxO 1 "$REFUSED"
expect "accepted" 1 "FAIL accepted-but-should-reject" "$GOOD" "$RULE" 0 "Transaction successfully submitted."
expect "accepted, no rule" 1 "FAIL accepted-but-should-reject" "$GOOD" "" 0 "Transaction successfully submitted."
expect "no recorded reason is no pass" 0 "SKIP env:not-measured: refused; but no recorded reason to compare with (see case.refusal.txt)" "$GOOD" "" 1 "$REFUSED"
expect "no socket" 1 "FAIL harness: no ledger refused it: ${NO_SOCKET:0:120}" "$GOOD" "" 1 "$NO_SOCKET"
expect "no socket, rule in the text" 1 "FAIL harness: no ledger refused it: Error: $RULE" "$GOOD" "$RULE" 1 "Error: $RULE"
expect "no answer at all" 1 "FAIL harness: no ledger refused it: " "$GOOD" "$RULE" 1 ""

got=$(zoo_build_step case false; echo "went on"); rc=$?
same "a failed build ends the case" "$rc $got" "1 FAIL harness: transaction not built: "
got=$(zoo_build_step case true; echo "went on")
same "a good build goes on" "$got" "went on"

# One input and one output; a signature and a native script.
INPUT="82582011111111111111111111111111111111111111111111111111111111111111110a"
TX() { echo "{\"type\": \"Tx ConwayEra\", \"cborHex\": \"84a200d901028${1}021a00030d40a${2}f5f6\"}"; }
TX "1$INPUT" "200d9010281824101410201d9010281820180" > "$TMP/tx"
python3 "$LIB/tx-cbor-tool.py" empty-inputs --in "$TMP/tx" --out "$TMP/got"
same "inputs taken out" "$(jq -r .cborHex "$TMP/got")" "$(TX 0 "200d9010281824101410201d9010281820180" | jq -r .cborHex)"
python3 "$LIB/tx-cbor-tool.py" drop-witness --key 1 --in "$TMP/tx" --out "$TMP/got"
same "script taken out" "$(jq -r .cborHex "$TMP/got")" "$(TX "1$INPUT" "100d90102818241014102" | jq -r .cborHex)"
rm -f "$TMP/got"
python3 "$LIB/tx-cbor-tool.py" drop-witness --key 3 --in "$TMP/tx" --out "$TMP/got" 2>/dev/null
same "a script that is not there is an error" "$? $(ls "$TMP/got" 2>/dev/null)" "1 "

# Every call names its case and its signed transaction, and says so when it has no rule.
calls=$(grep -rhE '^[^#]*\bzoo_expect_failure "' "$LIB"/../[0-9]*/)
same "all calls have the same form" "$(grep -vcE '^zoo_expect_failure "\$NAME" "[^"]+" "\$SIGNED" "[^"]*"( "[^"]*")?$' <<<"$calls")" 0
same "number of calls" "$(grep -c . <<<"$calls")" 18
same "no build or sign step is allowed to fail" "$(grep -lE '^zoo_expect_failure ' "$LIB"/../[0-9]*/*.sh | xargs grep -hE '^cardano-cli conway transaction (build|sign)|\|\| true$')" ""

if [ "$failures" -eq 0 ]; then echo "ALL PASS"; else echo "$failures FAILED"; exit 1; fi
