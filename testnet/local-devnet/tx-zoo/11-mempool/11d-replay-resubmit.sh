#!/usr/bin/env bash
# 11d — replay/resubmit an already-included tx. Upstream: cardano-node-tests
# test_duplicated_tx (#1032, cardano-node-tests adoption P0.1).
#
# Submit a tx, wait for it to be confirmed on all 3 observers, then resubmit
# the IDENTICAL signed file to both the dugite relay socket AND the Haskell
# cardano-bp socket. Both must reject it because its inputs are already spent,
# and with the SAME reason: the same cardano-cli decodes both replies, so its
# message for one node must equal its message for the other. cardano-node says
# `ConwayMempoolFailure "All inputs are spent. Transaction has probably already
# been included"` and nothing else (#2150: dugite said BadInputsUTxO, and this
# case passed because it only looked for a reason of that kind). In Dijkstra it is
# a constructor of its own, `AllInputsAreSpent`.
set -euo pipefail
ZOO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
. "$ZOO_DIR/lib/tx-zoo-common.sh"

NAME="$(zoo_name)"
zoo_require_devnet

ADDR=$(cat "$ZOO_PAY_ADDR_FILE")
# Wait for the mempool to drain BEFORE selecting an input.
#
# `zoo_largest_utxo` queries the LEDGER's UTxO set, which is blind to mempool claims, and
# every script in this category selects from the SAME shared genesis address. So an
# earlier script's still-pending transaction leaves an input that looks spendable and is
# not: building on it yields an unavoidable input-conflict rejection, the tx is dropped,
# and the symptom is "tx on 0/3 observers after 120s" — a node-looking failure with a
# harness cause.
#
# This is #918's mechanism, which 11c already guards against for exactly this reason
# ("it inherited 11a/11b's in-flight transactions"). The remedy simply had not been
# applied to the rest of the category, so the failure stayed intermittent — it depends on
# whether the previous script's tx happened to be included in time. Measured: 11d failed
# this way in a single-batch zoo run after passing the two before it.
zoo_wait_mempool_quiet 60 || true

UTXO=$(zoo_largest_utxo "$ADDR") || { zoo_record "$NAME" FAIL "" "no-utxo"; exit 1; }
TXIN=${UTXO%% *}
AMT=${UTXO##* }
TIP=$(zoo_tip_slot)
FEE=200000

RAW="$ZOO_BUILT/$NAME.raw"
SIGNED="$ZOO_BUILT/$NAME.signed"
cardano-cli conway transaction build-raw \
    --tx-in     "$TXIN" \
    --tx-out    "${ADDR}+$((AMT - FEE))" \
    --fee       "$FEE" \
    --ttl       $((TIP + 600)) \
    --out-file  "$RAW" >/dev/null
cardano-cli conway transaction sign \
    --testnet-magic "$LD_MAGIC" \
    --tx-body-file  "$RAW" \
    --signing-key-file "$ZOO_PAY_SKEY" \
    --out-file      "$SIGNED" >/dev/null

TXID=$(zoo_submit "$SIGNED") || { zoo_record "$NAME" FAIL "" "submit"; exit 1; }
if ! zoo_wait_all_observers "$TXID" 120; then
    zoo_record "$NAME" FAIL "$TXID" "not-included-before-replay"
    exit 1
fi

# ── Resubmit the identical signed bytes to both a dugite socket and the
#    Haskell cardano-bp socket. Both must reject, for the same reason. ─────
# RED-PROOF: run it against a dugite that answers BadInputsUTxO: both sides
# reject, and the case must FAIL with "reasons-differ".
SPENT=$(zoo_rule_of_era "All inputs are spent" AllInputsAreSpent)
DETAIL=""
BAD=0
MISSING=""
RELAY_REASON=""
BP_REASON=""
for label_sock in "relay:$ZOO_SOCKET" "cardano-bp:$LD_CARDANO_BP_SOCK"; do
    label=${label_sock%%:*}
    sock=${label_sock#*:}
    if [ ! -S "$sock" ]; then
        DETAIL="$DETAIL $label=socket-missing"
        MISSING="$MISSING $label"
        continue
    fi
    OUT=$(cardano-cli conway transaction submit \
            --testnet-magic "$LD_MAGIC" --socket-path "$sock" \
            --tx-file "$SIGNED" 2>&1) && RC=0 || RC=1
    # One line, without the socket path, the only part that may differ.
    REASON=$(printf '%s' "${OUT//"$sock"/SOCKET}" | tr -s '[:space:]' ' ')
    SHORT=${REASON:0:300}
    if [ "$RC" -eq 0 ]; then
        zoo_fail "$label: resubmit of already-included tx $TXID was ACCEPTED"
        DETAIL="$DETAIL $label=ACCEPTED(bad)"
        BAD=1
        continue
    fi
    case "$label" in
        relay) RELAY_REASON="$REASON" ;;
        cardano-bp) BP_REASON="$REASON" ;;
    esac
    # Which of the two wordings is right is cardano-node's to say (compared
    # below); either way it must be about spent inputs, not a lost connection.
    if grep -qE "BadInputsUTxO|$SPENT" <<<"$OUT"; then
        zoo_ok "$label: rejected replay ($SHORT)"
        DETAIL="$DETAIL $label=rejected[$SHORT]"
    else
        zoo_fail "$label: rejected, but not for spent inputs: $SHORT"
        DETAIL="$DETAIL $label=wrong-reason[$SHORT]"
        BAD=1
    fi
done

if [ -n "$RELAY_REASON" ] && [ -n "$BP_REASON" ] && [ "$RELAY_REASON" != "$BP_REASON" ]; then
    zoo_fail "the two nodes reject for different reasons"
    zoo_fail "  relay:      $RELAY_REASON"
    zoo_fail "  cardano-bp: $BP_REASON"
    DETAIL="reasons-differ$DETAIL"
    BAD=1
fi

if [ "$BAD" -eq 0 ] && [ -n "$MISSING" ]; then
    # Nothing was compared, so this is no PASS.
    zoo_record_env_skip "$NAME" "socket-missing:$MISSING" "$TXID"
elif [ "$BAD" -eq 0 ]; then
    zoo_record "$NAME" PASS "$TXID" "${DETAIL# }"
else
    zoo_record "$NAME" FAIL "$TXID" "${DETAIL# }"
    exit 1
fi
