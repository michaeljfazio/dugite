#!/usr/bin/env bash
# 08i — Rule 6: transaction exceeding max_tx_size must be rejected (TxTooLarge).
# We pad the tx with a large metadata blob to exceed the default 16384-byte limit. A metadata
# string holds at most 64 bytes, and the fee has to cover the size, or it is refused for the fee.
set -euo pipefail
. "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/lib/tx-zoo-common.sh"

NAME="$(zoo_name)"
zoo_require_devnet
ADDR=$(cat "$ZOO_PAY_ADDR_FILE")
UTXO=$(zoo_largest_ada_only_utxo "$ADDR") || { zoo_record "$NAME" FAIL "" "no-utxo"; exit 1; }
TXIN=${UTXO%% *}
AMT=${UTXO##* }
TIP=$(zoo_tip_slot)
FEE=2000000
RAW="$ZOO_BUILT/$NAME.raw"
META="$ZOO_BUILT/$NAME.meta.json"
SIGNED="$ZOO_BUILT/$NAME.signed"

# 20 KiB of metadata, more than max_tx_size
python3 -c "
import json
print(json.dumps({'0': {'msg': ['A' * 64] * 320}}))
" > "$META"

zoo_build_step "$NAME" cardano-cli conway transaction build-raw \
    --tx-in       "$TXIN" \
    --tx-out      "${ADDR}+$((AMT - FEE))" \
    --fee         "$FEE" \
    --ttl         $((TIP + 600)) \
    --metadata-json-file "$META" \
    --out-file    "$RAW"

zoo_build_step "$NAME" cardano-cli conway transaction sign \
    --testnet-magic  "$LD_MAGIC" \
    --tx-body-file   "$RAW" \
    --signing-key-file "$ZOO_PAY_SKEY" \
    --out-file       "$SIGNED"

# Not measured: no refusal of this transaction by cardano-node has been recorded yet.
zoo_expect_failure "$NAME" "tx-too-large submit" "$SIGNED" ""
