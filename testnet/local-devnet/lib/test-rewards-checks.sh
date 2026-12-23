#!/usr/bin/env bash
# Self-test for lib/rewards-checks.sh, on a simulated wallet and with numbers
# recorded on the devnet. No devnet.
#
# Usage: test-rewards-checks.sh [script]   (takes utxo_funding from [script])
#
# Pins:
#   1. Transactions submitted right after each other never get the same input,
#      as long as the one before is not in a block.
#   2. A small leftover is not taken while the change is still to come.
#   3. The input of a refused transaction is given out again, but only after the
#      wait; an empty wallet is an error.
#   4. CP1 passes with rewards on top of the funded amount, and fails without
#      the funded amount, with twice of it, and with numbers it cannot read.
#   5. Delegator-D's own stake must be exact on both sockets.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
. "$SCRIPT_DIR/rewards-checks.sh"
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
if [ -n "${1:-}" ]; then
    awk '/^utxo_funding\(\)/,/^}/' "$1" > "$TMP/override"
    . "$TMP/override"
fi

FAIL=0
expect() { # expect <label> <got> <want>
    if [ "$2" = "$3" ]; then echo "ok:   $1 -> $2"; else echo "FAIL: $1 -> got '$2', want '$3'"; FAIL=1; fi
}

# ── The simulated wallet: a submitted transaction gets into a block at the
# third query after it. Its change is a new UTxO, a little smaller. ──
LD_KEYS="$TMP/keys" LD_MAGIC=42 SOCK="$TMP/none" FUNDING_CLAIMED="$TMP/claimed" FUNDING_POLL=0.01 FUNDING_WAIT=2
mkdir -p "$LD_KEYS/utxo"; echo addr_wallet > "$LD_KEYS/utxo/payment.addr"
wallet() { # wallet <json>
    printf '%s' "$1" > "$TMP/utxo"; : > "$TMP/pending"; : > "$TMP/claimed"; echo 0 > "$TMP/queries"
}
cardano-cli() {
    local n; n=$(( $(cat "$TMP/queries") + 1 )); echo "$n" > "$TMP/queries"
    if [ -s "$TMP/pending" ] && [ "$n" -ge 3 ]; then
        jq --arg k "$(cat "$TMP/pending")" '
            .[$k].value.lovelace as $l | del(.[$k]) | .[$k + "+"] = {value: {lovelace: ($l - 200000)}}' \
            "$TMP/utxo" > "$TMP/next"
        mv "$TMP/next" "$TMP/utxo"; : > "$TMP/pending"
    fi
    cat "$TMP/utxo"
}
submit() { # submit <tx-in> — as the node's mempool answers
    if [ "$(cat "$TMP/pending")" = "$1" ]; then echo conflict; return; fi
    printf '%s' "$1" > "$TMP/pending"; echo 0 > "$TMP/queries"; echo accepted
}

echo "== funding input =="
wallet '{"w#0": {"value": {"lovelace": 30000000000000000}}, "small#0": {"value": {"lovelace": 5000000}}}'
for want in 'w#0' 'w#0+' 'w#0++' 'w#0+++'; do
    fu=$(utxo_funding)
    expect "1./2. input" "$fu" "$want|addr_wallet"
    expect "      submit of ${fu%%|*}" "$(submit "${fu%%|*}")" accepted
done

wallet '{"w#0": {"value": {"lovelace": 30000000000000000}}}'
utxo_funding > /dev/null   # and the transaction is refused
FUNDING_WAIT=1; began=$SECONDS
expect "3. input of a refused transaction" "$(utxo_funding 2>/dev/null)" 'w#0|addr_wallet'
expect "   given out after the wait" "$(( SECONDS - began >= 1 ))" 1
FUNDING_WAIT=0
expect "   more than the wallet holds" "$(utxo_funding 30000000000000001 || echo error)" error
wallet '{}'
expect "   empty wallet" "$(utxo_funding || echo error)" error

echo "== CP1 =="
# verdict <function> <args...> -> pass | fail
verdict() { if "$@" > /dev/null; then echo pass; else echo fail; fi; }
FUND=100000000000000
# Mark at CP1 and the increase of the round of 2026-12-01T16:57Z (cardano-node
# 11.0.1); dugite had the same mark. The others are made from it.
NOW=27100044270467545 BASE=$(( 27100044270467545 - 100022128465326 ))
expect "4. funded amount and rewards"  "$(verdict cp1_delta_verdict $FUND $BASE $NOW)" pass
expect "   funded amount alone"        "$(verdict cp1_delta_verdict $FUND $BASE $(( BASE + FUND )))" pass
expect "   rewards alone"              "$(verdict cp1_delta_verdict $FUND $BASE $(( NOW - FUND )))" fail
expect "   nothing changed"            "$(verdict cp1_delta_verdict $FUND $BASE $BASE)" fail
expect "   one lovelace short"         "$(verdict cp1_delta_verdict $FUND $BASE $(( BASE + FUND - 1 )))" fail
expect "   counted twice"              "$(verdict cp1_delta_verdict $FUND $BASE $(( NOW + FUND )))" fail
expect "   base not read"              "$(verdict cp1_delta_verdict $FUND null $NOW)" fail
expect "   mark not read"              "$(verdict cp1_delta_verdict $FUND $BASE '')" fail
expect "5. own stake exact"            "$(verdict cp1_stake_verdict $FUND $FUND $FUND)" pass
expect "   dugite one lovelace more"   "$(verdict cp1_stake_verdict $FUND $(( FUND + 1 )) $FUND)" fail
expect "   haskell one lovelace less"  "$(verdict cp1_stake_verdict $FUND $FUND $(( FUND - 1 )))" fail
expect "   not read"                   "$(verdict cp1_stake_verdict $FUND '' $FUND)" fail
expect "   not read on both"           "$(verdict cp1_stake_verdict $FUND '' '')" fail
exit "$FAIL"
