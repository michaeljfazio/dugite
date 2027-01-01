#!/usr/bin/env bash
# 11g — submit over inputs that a tx still in the mempool has spent.
#
# 11d resubmits a tx once a block has it. Here the first tx is still pooled
# when three more arrive: the same file again, another tx over the same
# inputs, and a tx over one of them and a fresh one. cardano-node validates
# each on the ledger with the pooled txs applied, so none of them gets in, and
# the third is refused for the spent input AND for the value it lacks without
# it. Both nodes must give the SAME answers: the same cardano-cli decodes
# them, so its messages must be equal once the socket path and the tx ids are
# taken out. Each node gets its own three inputs, because the first tx sent to
# one node reaches the other.
#
# A block between the first and the last submission would make this 11d. The
# node's tip is read before and after, and the round is repeated with fresh
# inputs when it moved.
set -euo pipefail
ZOO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
. "$ZOO_DIR/lib/tx-zoo-common.sh"

NAME="$(zoo_name)"
zoo_require_devnet

ATTEMPTS=5
HOLDS=5000000
FEE=250000

for sock in "$ZOO_SOCKET" "$LD_CARDANO_BP_SOCK"; do
    if [ ! -S "$sock" ]; then
        # Nothing can be compared, so this is no PASS.
        zoo_record_env_skip "$NAME" "socket-missing: $sock"
        exit 0
    fi
done

# The funder's largest output may be claimed by an earlier script's pending tx
# (the 11c lesson, #918).
zoo_wait_mempool_quiet 90 || true

ADDR=$(cat "$ZOO_PAY_ADDR_FILE")
UTXO=$(zoo_largest_utxo "$ADDR") || { zoo_record "$NAME" FAIL "" "no-utxo"; exit 1; }

# ── Setup: three outputs per node and attempt, all in one tx. ─────────────
OUTS=()
for _ in $(seq $((2 * 3 * ATTEMPTS))); do
    OUTS+=(--tx-out "${ADDR}+${HOLDS}")
done
cardano-cli conway transaction build \
    --testnet-magic "$LD_MAGIC" --socket-path "$ZOO_SOCKET" \
    --tx-in "${UTXO%% *}" "${OUTS[@]}" \
    --change-address "$ADDR" --out-file "$ZOO_BUILT/$NAME-split.raw" >/dev/null \
    || { zoo_record "$NAME" FAIL "" "split-build"; exit 1; }
cardano-cli conway transaction sign \
    --testnet-magic "$LD_MAGIC" --tx-body-file "$ZOO_BUILT/$NAME-split.raw" \
    --signing-key-file "$ZOO_PAY_SKEY" \
    --out-file "$ZOO_BUILT/$NAME-split.signed" >/dev/null
SPLIT=$(zoo_submit "$ZOO_BUILT/$NAME-split.signed") \
    || { zoo_record "$NAME" FAIL "" "split-submit"; exit 1; }
zoo_wait_all_observers "$SPLIT" 120 \
    || { zoo_record "$NAME" FAIL "$SPLIT" "split-not-included"; exit 1; }
# The wait above passes while cardano-bp still lags.
ZOO_SOCKET="$LD_CARDANO_BP_SOCK" zoo_wait_inclusion "$SPLIT" 60 \
    || { zoo_record "$NAME" FAIL "$SPLIT" "split-not-on-cardano-bp"; exit 1; }

# Sign a tx over two of the split's outputs into $1: $2, $3 are their
# indices, $4 the fee. The rest goes back to the funder.
make_tx() {
    cardano-cli conway transaction build-raw \
        --tx-in "$SPLIT#$2" --tx-in "$SPLIT#$3" \
        --tx-out "${ADDR}+$((2 * HOLDS - $4))" --fee "$4" \
        --out-file "$1.raw" >/dev/null
    cardano-cli conway transaction sign \
        --testnet-magic "$LD_MAGIC" --tx-body-file "$1.raw" \
        --signing-key-file "$ZOO_PAY_SKEY" --out-file "$1" >/dev/null
}

tip_hash() {
    cardano-cli conway query tip --testnet-magic "$LD_MAGIC" --socket-path "$1" \
        | jq -r '.hash'
}

# Submit file $2 to socket $1; print ACCEPTED or the refusal on one line,
# without what differs between the two nodes by construction: the socket path,
# and, as offsets from the attempt's first index $3, the split's outputs.
answer() {
    local sock="$1" out
    if out=$(cardano-cli conway transaction submit \
            --testnet-magic "$LD_MAGIC" --socket-path "$sock" \
            --tx-file "$2" 2>&1); then
        echo ACCEPTED
        return 0
    fi
    printf '%s' "${out//"$sock"/SOCKET}" | tr -s '[:space:]' ' ' \
        | python3 -c '
import re, sys
split, first = sys.argv[1], int(sys.argv[2])
text = sys.stdin.read().strip().replace(split, "SPLIT")
print(re.sub(r"unTxIx = (\d+)", lambda m: "unTxIx = first+%d" % (int(m[1]) - first), text))
' "$SPLIT" "$3"
}

# ── The thing under test. One line per case, in ANSWERS. ──────────────────
ANSWERS=""
FIRST_TXID=""
ask() {
    local label="$1" sock="$2" base="$3" n first tx before after start
    for n in $(seq 0 $((ATTEMPTS - 1))); do
        first=$((base + 3 * n))
        tx="$ZOO_BUILT/$NAME-$label-$n"
        make_tx "$tx-first" "$first" $((first + 1)) "$FEE"
        make_tx "$tx-other" "$first" $((first + 1)) $((FEE + 1000000))
        make_tx "$tx-mixed" "$first" $((first + 2)) "$FEE"
        before=$(tip_hash "$sock")
        start=$(answer "$sock" "$tx-first" "$first")
        if [ "$start" != ACCEPTED ]; then
            zoo_fail "$label: the first tx was refused: $start"
            return 1
        fi
        ANSWERS="same-again: $(answer "$sock" "$tx-first" "$first")
same-inputs: $(answer "$sock" "$tx-other" "$first")
one-same-one-fresh: $(answer "$sock" "$tx-mixed" "$first")"
        after=$(tip_hash "$sock")
        if [ -n "$before" ] && [ "$before" = "$after" ]; then
            FIRST_TXID=$(cardano-cli conway transaction txid \
                --tx-file "$tx-first" --output-text)
            return 0
        fi
        zoo_info "$label: a block came in between, trying again"
    done
    zoo_fail "$label: a block came in between $ATTEMPTS times"
    return 2
}

for label in relay cardano-bp; do
    if [ "$label" = relay ]; then
        SOCK="$ZOO_SOCKET" BASE=0
    else
        SOCK="$LD_CARDANO_BP_SOCK" BASE=$((3 * ATTEMPTS))
    fi
    RC=0
    ask "$label" "$SOCK" "$BASE" || RC=$?
    case "$RC" in
        0) ;;
        2) zoo_record "$NAME" FAIL "" "$label: no-quiet-round"; exit 1 ;;
        *) zoo_record "$NAME" FAIL "" "$label: first-tx-refused"; exit 1 ;;
    esac
    if [ "$label" = relay ]; then RELAY="$ANSWERS"; else BP="$ANSWERS"; fi
done

# RED-PROOF: a dugite from before the fix accepts the same tx again and
# answers the other two with "transaction validation failed".
if [ "$RELAY" != "$BP" ]; then
    zoo_fail "the two nodes answer differently"
    zoo_fail "  relay:"$'\n'"$RELAY"
    zoo_fail "  cardano-bp:"$'\n'"$BP"
    zoo_record "$NAME" FAIL "$FIRST_TXID" \
        "answers-differ relay=[${RELAY//$'\n'/ | }] cardano-bp=[${BP//$'\n'/ | }]"
    exit 1
fi
# Equal is not enough: two lost connections are equal too.
SPENT=$(zoo_rule_of_era "All inputs are spent" AllInputsAreSpent)
if [ "$(grep -c "$SPENT" <<<"$BP")" -ne 2 ] \
    || ! grep -q '^one-same-one-fresh: .*BadInputsUTxO.*ValueNotConservedUTxO' <<<"$BP"; then
    zoo_fail "both nodes answer the same, but not for spent inputs:"$'\n'"$BP"
    zoo_record "$NAME" FAIL "$FIRST_TXID" "wrong-reason [${BP//$'\n'/ | }]"
    exit 1
fi
zoo_ok "both nodes: ${BP//$'\n'/ | }"
zoo_record "$NAME" PASS "$FIRST_TXID" "${BP//$'\n'/ | }"
