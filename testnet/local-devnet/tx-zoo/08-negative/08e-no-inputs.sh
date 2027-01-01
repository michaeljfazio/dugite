#!/usr/bin/env bash
# 08e — a transaction whose input set is empty on the wire is refused as one without any unspent
# input: "All inputs are spent". cardano-node's mempool rule asks that first and then stops, so a
# submit cannot reach the rule for an empty input set (InputSetEmptyUTxO). That rule is tested by
# `test_no_inputs` in dugite-ledger (validation/tests.rs) and by fixture 00074 of the
# conformance corpus (tests/conformance/node-diversity/ledger-rules).
#
# cardano-cli builds nothing without --tx-in, so the input is taken out of a built body before it
# is signed.
set -euo pipefail
. "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/lib/tx-zoo-common.sh"

NAME="$(zoo_name)"
zoo_require_devnet
ADDR=$(cat "$ZOO_PAY_ADDR_FILE")
UTXO=$(zoo_largest_ada_only_utxo "$ADDR") || { zoo_record "$NAME" FAIL "" "no-utxo"; exit 1; }
TIP=$(zoo_tip_slot)
ONE_INPUT="$ZOO_BUILT/$NAME.one-input.raw"
RAW="$ZOO_BUILT/$NAME.raw"
SIGNED="$ZOO_BUILT/$NAME.signed"

zoo_build_step "$NAME" cardano-cli conway transaction build-raw \
    --tx-in  "${UTXO%% *}" \
    --tx-out "${ADDR}+2000000" \
    --fee    200000 \
    --ttl    $((TIP + 600)) \
    --out-file "$ONE_INPUT"
zoo_build_step "$NAME" python3 "$ZOO_PY_TX_CBOR" empty-inputs --in "$ONE_INPUT" --out "$RAW"
zoo_build_step "$NAME" cardano-cli conway transaction sign \
    --testnet-magic "$LD_MAGIC" \
    --tx-body-file  "$RAW" \
    --signing-key-file "$ZOO_PAY_SKEY" \
    --out-file "$SIGNED"

# The text of cardano-node 11.2.4 when no input is unspent.
WANT=$(zoo_rule_of_era "All inputs are spent" AllInputsAreSpent)
zoo_expect_failure "$NAME" "no-inputs submit" "$SIGNED" "$WANT"
