#!/usr/bin/env bash
# 18f — the same UTxO declared as BOTH a spent input (--tx-in) and a
# reference input (--read-only-tx-in-reference).
#
# Upstream: tests_plutus_v2/test_spend_ref_inputs_raw.py (~line 239).
#
# No Plutus script needed — disjointness between `inputs` and
# `reference_inputs` is a plain UTXO-level structural rule, independent of
# whether any script is present.
#
# The verdict depends on the protocol version, and both arms are asserted
# (cardano-ledger 12.0.1, eras/babbage/impl/src/Cardano/Ledger/Babbage/Rules/Utxo.hs
# L211-216, `disjointRefInputs`):
#   8 < PV < 11   refused with BabbageNonDisjointRefInputs
#   PV >= 11      accepted. Only a PlutusV3 script in the transaction still
#                 objects (`ReferenceInputsNotDisjointFromInputs`,
#                 eras/conway/impl/src/Cardano/Ledger/Conway/TxInfo.hs), and
#                 this plain payment has none.
# dugite: crates/dugite-ledger/src/validation/phase1.rs, Rule 9.
set -euo pipefail
ZOO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
. "$ZOO_DIR/lib/tx-zoo-common.sh"
. "$ZOO_DIR/18-plutus-edges/_edge-helper.sh"

NAME="$(zoo_name)"
zoo_require_devnet
WANT="BabbageNonDisjointRefInputs"
ADDR=$(cat "$ZOO_PAY_ADDR_FILE")
UTXO=$(zoo_largest_utxo "$ADDR") || { zoo_record "$NAME" FAIL "" "no-utxo"; exit 1; }
IN=${UTXO%% *}

RAW="$ZOO_BUILT/$NAME.raw"
if cardano-cli conway transaction build \
        --testnet-magic "$LD_MAGIC" --socket-path "$ZOO_SOCKET" \
        --tx-in "$IN" \
        --read-only-tx-in-reference "$IN" \
        --tx-out "${ADDR}+2000000" \
        --change-address "$ADDR" \
        --out-file "$RAW" >/dev/null 2> "$ZOO_LOGS/$NAME.err"; then
    SIGNED="$ZOO_BUILT/$NAME.signed"
    cardano-cli conway transaction sign --testnet-magic "$LD_MAGIC" \
        --tx-body-file "$RAW" --signing-key-file "$ZOO_PAY_SKEY" --out-file "$SIGNED" >/dev/null
    PV=$(jq -r '.protocolVersion.major // empty' "$(zoo_pparams_file)")
    [ -n "$PV" ] || { zoo_record "$NAME" FAIL "" "harness: no protocol version from $ZOO_SOCKET"; exit 1; }
    if [ "$PV" -ge 11 ]; then
        zoo_expect_accepted "$NAME" "$SIGNED" "$ADDR"
        exit $?
    fi
    # RED-PROOF: flip WANT above to any other constructor and this must FAIL.
    expect_utxo_rejection "$NAME" "$SIGNED" "$WANT"
    exit $?
fi

if grep -qi "$WANT\|disjoint\|overlap" "$ZOO_LOGS/$NAME.err"; then
    zoo_ok "$NAME: refused at build ($WANT)"
    zoo_record "$NAME" PASS "" "rejected-$WANT-at-build"
    exit 0
fi
zoo_fail "$NAME: build failed for a reason unrelated to $WANT: $(tail -2 "$ZOO_LOGS/$NAME.err")"
zoo_record "$NAME" FAIL "" "build-failed-not-$WANT"
exit 1
