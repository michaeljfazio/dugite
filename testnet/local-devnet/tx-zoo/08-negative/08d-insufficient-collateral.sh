#!/usr/bin/env bash
# 08d — Plutus tx whose declared total collateral is not what its collateral input
# holds. Submission must fail with IncorrectTotalCollateralField. (Collateral that is too
# small for the fee is 18b.)
set -euo pipefail
ZOO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
. "$ZOO_DIR/lib/tx-zoo-common.sh"
. "$ZOO_DIR/03-plutus/_lock-helper.sh"

NAME="$(zoo_name)"
zoo_require_devnet
SCRIPT="$ZOO_DIR/lib/plutus/always-true-v2.plutus"
[ -s "$SCRIPT" ] || { zoo_record_env_skip "$NAME" "missing-script-binary $(basename "$SCRIPT")"; exit 0; }

PAIR=$(plutus_lock "$SCRIPT" inline 5000000) || { zoo_record "$NAME" FAIL "" "lock"; exit 1; }
SCRIPT_TXIN=${PAIR%% *}
COLLAT=$(plutus_collateral) || { zoo_record "$NAME" FAIL "" "collat"; exit 1; }
REDEEMER="$ZOO_BUILT/$NAME.redeemer.json"
echo '{"int": 0}' > "$REDEEMER"
ADDR=$(cat "$ZOO_PAY_ADDR_FILE")
TIP=$(zoo_tip_slot); TTL=$((TIP + 600))
PPARAMS=$(zoo_pparams_file)

# Declare a total_collateral larger than any sane balance — guarantees rejection.
RAW="$ZOO_BUILT/$NAME.raw"
SIGNED="$ZOO_BUILT/$NAME.signed"
zoo_build_step "$NAME" cardano-cli conway transaction build-raw \
    --tx-in         "$SCRIPT_TXIN" \
    --tx-in-script-file "$SCRIPT" \
    --tx-in-inline-datum-present \
    --tx-in-redeemer-file "$REDEEMER" \
    --tx-in-execution-units "(1000000,1000000)" \
    --tx-in-collateral  "$COLLAT" \
    --tx-total-collateral 999999999999 \
    --tx-out        "${ADDR}+4500000" \
    --fee           500000 \
    --ttl           "$TTL" \
    --protocol-params-file "$PPARAMS" \
    --out-file      "$RAW"
zoo_build_step "$NAME" cardano-cli conway transaction sign \
    --testnet-magic "$LD_MAGIC" \
    --tx-body-file  "$RAW" \
    --signing-key-file "$ZOO_PAY_SKEY" \
    --out-file      "$SIGNED"
# The rule as cardano-node 11.2.4 named it. Its answer also has CollectErrors when the TTL is past the horizon.
zoo_expect_failure "$NAME" "insufficient-collateral submit" "$SIGNED" "IncorrectTotalCollateralField"
