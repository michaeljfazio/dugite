#!/usr/bin/env bash
# 08p — Rule 13: native script evaluation fails (NativeScriptFailed).
# Submits a tx guarded by a time-lock script whose slot window has already passed.
set -euo pipefail
. "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/lib/tx-zoo-common.sh"

NAME="$(zoo_name)"
zoo_require_devnet
ADDR=$(cat "$ZOO_PAY_ADDR_FILE")
UTXO=$(zoo_largest_ada_only_utxo "$ADDR") || { zoo_record "$NAME" FAIL "" "no-utxo"; exit 1; }
TXIN=${UTXO%% *}
AMT=${UTXO##* }
TIP=$(zoo_tip_slot)
FEE=200000
RAW="$ZOO_BUILT/$NAME.raw"
SIGNED="$ZOO_BUILT/$NAME.signed"
LOCK_SCRIPT="$ZOO_BUILT/$NAME.lock.json"
SCRIPT_ADDR="$ZOO_BUILT/$NAME.script.addr"

# Create a time-lock script that requires slot < 10 (already expired)
cat > "$LOCK_SCRIPT" <<SCRIPT
{"type": "before", "slot": 10}
SCRIPT

SCRIPT_ID=$(cardano-cli conway transaction policyid \
    --script-file "$LOCK_SCRIPT" 2>/dev/null || echo "")

if [ -z "$SCRIPT_ID" ]; then
    zoo_record "$NAME" SKIP "" "could-not-derive-script-id"
    exit 0
fi

# Build a script-guarded output — fund it first if no script UTxO exists
# We build a tx that mints a token under the expired time-lock script
ASSET="${SCRIPT_ID}.$(printf '%s' 'timedout' | xxd -p)"

zoo_build_step "$NAME" cardano-cli conway transaction build-raw \
    --tx-in          "$TXIN" \
    --tx-out         "${ADDR}+$((AMT - FEE))+1 $ASSET" \
    --fee            "$FEE" \
    --ttl            $((TIP + 600)) \
    --mint           "1 $ASSET" \
    --mint-script-file "$LOCK_SCRIPT" \
    --out-file       "$RAW"

zoo_build_step "$NAME" cardano-cli conway transaction sign \
    --testnet-magic  "$LD_MAGIC" \
    --tx-body-file   "$RAW" \
    --signing-key-file "$ZOO_PAY_SKEY" \
    --out-file       "$SIGNED"

# Not measured: no refusal of this transaction by cardano-node has been recorded yet.
zoo_expect_failure "$NAME" "native-script-failed submit" "$SIGNED" ""
