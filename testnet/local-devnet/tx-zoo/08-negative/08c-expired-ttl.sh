#!/usr/bin/env bash
# 08c — tx with TTL already in the past. Submission must fail because
# the slot is outside the validity interval.
set -euo pipefail
. "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/lib/tx-zoo-common.sh"

NAME="$(zoo_name)"
zoo_require_devnet
ADDR=$(cat "$ZOO_PAY_ADDR_FILE")
UTXO=$(zoo_largest_ada_only_utxo "$ADDR") || { zoo_record "$NAME" FAIL "" "no-utxo"; exit 1; }
TXIN=${UTXO%% *}
AMT=${UTXO##* }
TIP=$(zoo_tip_slot)
TTL=1   # well in the past
FEE=200000

RAW="$ZOO_BUILT/$NAME.raw"
SIGNED="$ZOO_BUILT/$NAME.signed"
zoo_build_step "$NAME" cardano-cli conway transaction build-raw \
    --tx-in     "$TXIN" \
    --tx-out    "${ADDR}+$((AMT - FEE))" \
    --fee       "$FEE" \
    --ttl       "$TTL" \
    --out-file  "$RAW"
zoo_build_step "$NAME" cardano-cli conway transaction sign \
    --testnet-magic "$LD_MAGIC" \
    --tx-body-file  "$RAW" \
    --signing-key-file "$ZOO_PAY_SKEY" \
    --out-file      "$SIGNED"
# Not measured: no refusal of this transaction by cardano-node has been recorded yet.
zoo_expect_failure "$NAME" "expired-ttl submit (tip=$TIP, ttl=$TTL)" "$SIGNED" ""
