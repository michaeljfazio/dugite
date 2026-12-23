#!/usr/bin/env bash
# Funding input and CP1 stake check of the rewards round (rewards-round.sh).
# Sourced; defines functions only. Self-test: lib/test-rewards-checks.sh.

# pick_funding_utxo <min-lovelace> <claimed-file> — `query utxo --output-json` on
# stdin; prints the key of the largest entry that holds at least <min-lovelace>
# and is not listed in <claimed-file>, or nothing.
pick_funding_utxo() {
    jq -r --argjson min "$1" --rawfile claimed "$2" '
        ($claimed | split("\n")) as $claimed
        | to_entries
        | map(select(.value.value.lovelace >= $min and (.key | IN($claimed[]) | not)))
        | max_by(.value.value.lovelace) | .key // empty' 2>/dev/null
}

# utxo_funding [min-lovelace] — "<tx-in>|<address>" of a UTxO at the genesis
# non-delegated funding wallet. Used for every phase-2 tx that isn't
# specifically testing a delegator's own balance, so delegator-D's funded amount
# stays EXACTLY known (see segment a).
#
# A UTxO stays in the ledger's set until a block spends it, so a query right
# after a submit still shows the input of that transaction, and the next one
# would be refused ("input already claimed by mempool tx"). Every UTxO given out
# is therefore noted in $FUNDING_CLAIMED and not given out again; the call waits
# for the change of the transaction before. The minimum (default 1000 ADA)
# keeps it from taking a small leftover instead.
#
# A transaction that was refused leaves its input unspent for good. After
# $FUNDING_WAIT seconds that input is given out again, so one failure does not
# take every later transaction with it.
utxo_funding() {
    local min="${1:-1000000000}" addr utxos key deadline
    addr=$(cat "$LD_KEYS/utxo/payment.addr" 2>/dev/null)
    [ -n "$addr" ] || return 1
    deadline=$(( $(date +%s) + ${FUNDING_WAIT:-90} ))
    while :; do
        utxos=$(cardano-cli conway query utxo --testnet-magic "$LD_MAGIC" --socket-path "$SOCK" \
                    --address "$addr" --output-json 2>/dev/null)
        key=$(pick_funding_utxo "$min" "$FUNDING_CLAIMED" <<< "$utxos")
        [ -n "$key" ] && break
        if [ "$(date +%s)" -ge "$deadline" ]; then
            key=$(pick_funding_utxo "$min" /dev/null <<< "$utxos")
            [ -n "$key" ] || return 1
            echo "utxo_funding: $key is still unspent, giving it out again" >&2
            break
        fi
        sleep "${FUNDING_POLL:-2}"
    done
    printf '%s\n' "$key" >> "$FUNDING_CLAIMED"
    printf '%s|%s' "$key" "$addr"
}

# cp1_stake_verdict <funded> <dugite-stake> <haskell-stake> — delegator-D's own
# entry in the mark snapshot. It holds D's UTxO and D's rewards, and D has no
# rewards yet, so it is exactly the funded amount on both sockets. Prints the
# reason; returns 1 for a failure, and an entry that could not be read is one.
cp1_stake_verdict() {
    if [ "$2" = "$1" ] && [ "$3" = "$1" ]; then
        echo "delegator-D's stake in mark is EXACTLY the funded amount on both sockets: $1"
    else
        echo "delegator-D's stake in mark: dugite=$2 haskell=$3, expected $1"
        return 1
    fi
}

# cp1_delta_verdict <funded> <base> <now> — pool1's mark from before
# delegator-D to CP1. Between the two snapshots every other delegator of pool1
# also gets the rewards of an epoch, about 22,000 ADA on this devnet, so the
# increase is the funded amount and something on top. A second amount of that
# size is no reward but D counted twice.
cp1_delta_verdict() {
    local delta
    case "$2$3" in
        *[!0-9]*) echo "cannot read pool1's mark (base='$2' now='$3')"; return 1 ;;
    esac
    [ -n "$2" ] && [ -n "$3" ] || { echo "cannot read pool1's mark (base='$2' now='$3')"; return 1; }
    delta=$(( $3 - $2 ))
    if [ "$delta" -ge "$1" ] && [ "$delta" -lt $(( 2 * $1 )) ]; then
        echo "pool1 mark increased by delegator-D's $1 and $(( delta - $1 )) of rewards"
    else
        echo "pool1 mark delta $delta is not delegator-D's $1 plus rewards"
        return 1
    fi
}
