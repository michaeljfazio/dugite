#!/usr/bin/env bash
# 08g — the only input does not exist. cardano-node checks this before every other rule:
# a transaction without any unspent input gets "All inputs are spent."
set -euo pipefail
. "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/lib/tx-zoo-common.sh"

NAME="$(zoo_name)"
zoo_require_devnet
ADDR=$(cat "$ZOO_PAY_ADDR_FILE")
TIP=$(zoo_tip_slot)
FEE=200000
RAW="$ZOO_BUILT/$NAME.raw"
SIGNED="$ZOO_BUILT/$NAME.signed"

# Fabricated txin: 32-byte all-zeros txid#0
FAKE_TXIN="0000000000000000000000000000000000000000000000000000000000000000#0"

zoo_build_step "$NAME" cardano-cli conway transaction build-raw \
    --tx-in     "$FAKE_TXIN" \
    --tx-out    "${ADDR}+2000000" \
    --fee       "$FEE" \
    --ttl       $((TIP + 600)) \
    --out-file  "$RAW"

zoo_build_step "$NAME" cardano-cli conway transaction sign \
    --testnet-magic  "$LD_MAGIC" \
    --tx-body-file   "$RAW" \
    --signing-key-file "$ZOO_PAY_SKEY" \
    --out-file       "$SIGNED"

# The text of cardano-node 11.2.4 for a transaction whose inputs are all spent.
WANT=$(zoo_rule_of_era "All inputs are spent" AllInputsAreSpent)
zoo_expect_failure "$NAME" "nonexistent-input submit" "$SIGNED" "$WANT"
