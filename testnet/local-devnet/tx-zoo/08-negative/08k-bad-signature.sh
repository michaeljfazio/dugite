#!/usr/bin/env bash
# 08k — wrong signing key. The signature itself is valid; the witness of the input's owner is
# missing.
# Build a valid tx body but sign with a freshly generated throwaway key
# (not the key that owns the UTxO).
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
WRONG_SKEY="$ZOO_BUILT/$NAME.wrong.skey"
WRONG_VKEY="$ZOO_BUILT/$NAME.wrong.vkey"

# Generate a throwaway payment key pair
cardano-cli conway address key-gen \
    --signing-key-file  "$WRONG_SKEY" \
    --verification-key-file "$WRONG_VKEY" >/dev/null

zoo_build_step "$NAME" cardano-cli conway transaction build-raw \
    --tx-in    "$TXIN" \
    --tx-out   "${ADDR}+$((AMT - FEE))" \
    --fee      "$FEE" \
    --ttl      $((TIP + 600)) \
    --out-file "$RAW"

# Sign with the wrong key
zoo_build_step "$NAME" cardano-cli conway transaction sign \
    --testnet-magic  "$LD_MAGIC" \
    --tx-body-file   "$RAW" \
    --signing-key-file "$WRONG_SKEY" \
    --out-file       "$SIGNED"

# Not measured: no refusal of this transaction by cardano-node has been recorded yet.
zoo_expect_failure "$NAME" "bad-signature submit" "$SIGNED" ""
