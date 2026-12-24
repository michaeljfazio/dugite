#!/usr/bin/env bash
# 08o — a mint whose policy script is not in the transaction must be rejected.
# cardano-cli refuses to build one, so the mint is built and signed with its script, and the
# script is then taken out of the witnesses. The body does not change, so the signature stays valid.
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

WITH_SCRIPT="$ZOO_BUILT/$NAME.with-script.signed"

# A script that asks for nothing: its absence is the only thing wrong.
POLICY_SCRIPT="$ZOO_BUILT/$NAME.policy.json"
echo '{"type": "all", "scripts": []}' > "$POLICY_SCRIPT"
POLICY_ID=$(cardano-cli conway transaction policyid --script-file "$POLICY_SCRIPT")
ASSET="${POLICY_ID}.$(printf '%s' 'token01' | xxd -p)"

zoo_build_step "$NAME" cardano-cli conway transaction build-raw \
    --tx-in    "$TXIN" \
    --tx-out   "${ADDR}+$((AMT - FEE))+1 $ASSET" \
    --fee      "$FEE" \
    --ttl      $((TIP + 600)) \
    --mint     "1 $ASSET" \
    --mint-script-file "$POLICY_SCRIPT" \
    --out-file "$RAW"

zoo_build_step "$NAME" cardano-cli conway transaction sign \
    --testnet-magic  "$LD_MAGIC" \
    --tx-body-file   "$RAW" \
    --signing-key-file "$ZOO_PAY_SKEY" \
    --out-file       "$WITH_SCRIPT"
zoo_build_step "$NAME" python3 "$ZOO_PY_TX_CBOR" drop-witness --key 1 --in "$WITH_SCRIPT" --out "$SIGNED"

# Not measured: no refusal of this transaction by cardano-node has been recorded yet.
zoo_expect_failure "$NAME" "mint-without-policy submit" "$SIGNED" ""
