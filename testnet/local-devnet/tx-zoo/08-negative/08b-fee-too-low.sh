#!/usr/bin/env bash
# 08b — tx with intentionally insufficient fee. Submission must fail with
# FeeTooSmall.
set -euo pipefail
. "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/lib/tx-zoo-common.sh"

NAME="$(zoo_name)"
zoo_require_devnet
ADDR=$(cat "$ZOO_PAY_ADDR_FILE")
UTXO=$(zoo_largest_ada_only_utxo "$ADDR") || { zoo_record "$NAME" FAIL "" "no-utxo"; exit 1; }
TXIN=${UTXO%% *}
AMT=${UTXO##* }
TIP=$(zoo_tip_slot)
TTL=$((TIP + 600))
FEE=1   # 1 lovelace — well below the minimum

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
zoo_expect_failure "$NAME" "fee-too-low submit" "$SIGNED" ""
