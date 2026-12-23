#!/usr/bin/env bash
# Mempool load for a devnet round: independent transactions, signed in advance,
# submitted at a set rate without waiting for inclusion.
#
#   lib/tx-load.sh --socket PATH [--seconds 120] [--rate 20] [--outputs 300]
#                  [--min-median 10] [--value 3000000] [--out DIR]
#
# Behaviour scripts wait for each inclusion, so they leave the pool almost empty
# and a round "under load" passes without load. Here one split transaction makes
# --outputs outputs at a load address; each is then spent by its own
# transaction. The next split is prepared while the current batch is submitted.
#
# The load has its own funding key, funded once from the zoo's funding key
# (ZOO_PAY_*) before $DIR/started appears: start other users of that key only
# after it. The load never touches the zoo's funds again.
#
# Runs for --seconds after the first batch is ready. --seconds is also the window
# that is judged: a load stopped earlier by SIGTERM/SIGINT/SIGHUP still prints
# its verdict, which is then "unmeasured".
#
# Files in $DIR: mempool.tsv (second, txs, bytes; twice a second, "NA" when the
# query failed), submits.tsv (seq, ok|refused, text), verdict.txt.
#
# Exit: 0 median pool size >= --min-median; 1 below it, or nothing was accepted;
# 2 usage or setup failure; 3 not measured (stopped before the load began, fewer
# than 80 % of the pool samples, or fewer than half the asked submits accepted).
#
# Sourcing this file defines functions only (lib/test-tx-load.sh).

# load_median <file of integers> -> the median (halves possible).
load_median() {
    sort -n "$1" | awk '{ v[NR] = $1 }
        END { if (NR == 0) exit 1
              if (NR % 2) print v[(NR + 1) / 2]
              else print (v[NR / 2] + v[NR / 2 + 1]) / 2 }'
}

# load_verdict <mempool.tsv> <submits.tsv> <min-median> <seconds> <rate>
load_verdict() {
    local samples="$1" submits="$2" min="$3" seconds="$4" rate="$5"
    local tmp n unreadable median_txs median_bytes max_txs max_bytes ok refused
    tmp="$(mktemp -d)" || return 3
    awk -F'\t' -v t="$tmp/txs" -v b="$tmp/bytes" -v u="$tmp/unreadable" '
        $2 ~ /^[0-9]+$/ && $3 ~ /^[0-9]+$/ { print $2 > t; print $3 > b; next }
        { print > u }' "$samples"
    touch "$tmp/txs" "$tmp/bytes" "$tmp/unreadable"
    n=$(awk 'END { print NR }' "$tmp/txs")
    unreadable=$(awk 'END { print NR }' "$tmp/unreadable")
    ok=$(awk -F'\t' '$2 == "ok" { c++ } END { print c + 0 }' "$submits")
    refused=$(awk -F'\t' '$2 == "refused" { c++ } END { print c + 0 }' "$submits")
    echo "submitted: $ok accepted, $refused refused"
    sort -n "$submits" | awk -F'\t' '$2 == "refused" && c < 5 { c++; print "refusal " c ": " $3 }'
    echo "samples: $n read, $unreadable unreadable"
    echo "rate: reached $(awk -v a="$ok" -v s="$seconds" 'BEGIN { printf "%.1f", a / s }') accepted tx/s of $rate asked"
    # two samples a second are expected; 80 % of them make a measurement
    if [ $((n * 5)) -lt $((seconds * 8)) ]; then
        echo "UNMEASURED: $n pool samples in ${seconds}s, at least $(((seconds * 8 + 4) / 5)) are needed"
        rm -rf "${tmp:?}"
        return 3
    fi
    median_txs=$(load_median "$tmp/txs")
    median_bytes=$(load_median "$tmp/bytes")
    max_txs=$(sort -n "$tmp/txs" | tail -n 1)
    max_bytes=$(sort -n "$tmp/bytes" | tail -n 1)
    rm -rf "${tmp:?}"
    echo "pool txs: median $median_txs, largest $max_txs"
    echo "pool bytes: median $median_bytes, largest $max_bytes"
    if [ "$ok" -eq 0 ]; then
        echo "FAIL: no transaction was accepted"
        return 1
    fi
    if [ $((ok * 2)) -lt $((rate * seconds)) ]; then
        echo "UNMEASURED: less than half the asked rate was reached"
        return 3
    fi
    if awk -v m="$median_txs" -v min="$min" 'BEGIN { exit !(m < min) }'; then
        echo "FAIL: median pool size $median_txs is below the minimum $min"
        return 1
    fi
    echo "PASS: median pool size $median_txs (minimum $min)"
}

# ---- Processes ----
# Every cardano-cli call that asks the node is a recorded child with a time limit:
# a node that has stalled keeps its socket and never answers.
LOAD_CLI_TIMEOUT="${LOAD_CLI_TIMEOUT:-10}"
LOAD_JOBS="${LOAD_JOBS:-4}"

parent_alive() { kill -0 "$MAIN_PID" 2>/dev/null; }

# bounded <seconds> <command...> — exit 124 when the time is up. The pid is in
# $PIDS while the command runs.
bounded() {
    local limit=$(($1 * 1000)) pid waited=0 step=20 rc=0
    shift
    "$@" &
    pid=$!
    : > "$PIDS/$pid"
    while kill -0 "$pid" 2>/dev/null; do
        if [ "$waited" -ge "$limit" ]; then
            kill "$pid" 2>/dev/null
            sleep 0.3
            kill -9 "$pid" 2>/dev/null
            wait "$pid" 2>/dev/null
            rm -f "${PIDS:?}/${pid:?}"
            echo "no answer within $((limit / 1000))s: ${*:1:4}" >&2
            return 124
        fi
        sleep "$(printf '0.%03d' "$step")"
        waited=$((waited + step))
        [ "$step" -ge 100 ] || step=$((step + 20))
    done
    wait "$pid" || rc=$?
    rm -f "${PIDS:?}/${pid:?}"
    return "$rc"
}

# Ends the own background jobs first (no new calls), then the calls they left.
load_cleanup() {
    local p f
    for p in $(jobs -pr); do kill "$p" 2>/dev/null || true; done
    for f in "${PIDS:?}"/*; do
        [ -e "$f" ] || continue
        kill "${f##*/}" 2>/dev/null || true
        rm -f "${f:?}"
    done
}

# Before the load has begun a signal ends the script; after, it ends the window
# and the verdict is still printed.
load_signal() {
    STOP=1
    [ "$STARTED" = 1 ] || exit 3
}

# ---- Transactions ----
min_fee() { # <tx body file>
    cardano-cli conway transaction calculate-min-fee --tx-body-file "$1" \
        --protocol-params-file "$OUT/pparams.json" --witness-count 1 \
        --output-json | jq -er '.fee'
}

build() { # <out file> <fee> <build-raw args...>
    local out="$1" fee="$2"
    shift 2
    cardano-cli conway transaction build-raw "$@" --fee "$fee" --out-file "$out" >/dev/null
}

sign() { # <body> <key> <signed>
    cardano-cli conway transaction sign --testnet-magic "$LD_MAGIC" \
        --tx-body-file "$1" --signing-key-file "$2" --out-file "$3" >/dev/null
}

load_key() { # <dir>: a payment key and its address, made once
    mkdir -p "$1"
    [ -s "$1/payment.addr" ] && return 0
    cardano-cli conway address key-gen --verification-key-file "$1/payment.vkey" \
        --signing-key-file "$1/payment.skey" || return 1
    cardano-cli conway address build --payment-verification-key-file "$1/payment.vkey" \
        --testnet-magic "$LD_MAGIC" --out-file "$1/payment.addr"
}

wait_included() { # <txid> <address the tx pays>
    local i=0
    while [ "$i" -lt 90 ] && parent_alive; do
        if cardano-cli conway query utxo --testnet-magic "$LD_MAGIC" --socket-path "$SOCKET" \
                --address "$2" --output-json 2>/dev/null \
            | jq -e --arg t "$1" 'any(keys[]; startswith($t))' >/dev/null 2>&1; then
            return 0
        fi
        sleep 1
        i=$((i + 1))
    done
    return 1
}

# pay <dir> <name> <from address> <signing key> <total of the other outputs> <tx-out args...>
# One input (the largest ada-only at <from>), the given outputs and the change
# back to <from>; submitted and waited for. Sets PAID to the txid.
pay() {
    local dir="$1" name="$2" from="$3" key="$4" total="$5" utxo txin amount fee change try=0
    shift 5
    while parent_alive; do
        # another user of the key may take the input first: ask again
        if utxo=$(zoo_largest_ada_only_utxo "$from"); then
            txin=${utxo%% *}
            amount=${utxo##* }
            build "$dir/$name.raw" 0 --tx-in "$txin" "$@" --tx-out "$from+$amount" || return 1
            fee=$(min_fee "$dir/$name.raw") || return 1
            change=$((amount - total - fee))
            [ "$change" -ge 1000000 ] || { echo "$name: too little at $from: $amount" >&2; return 1; }
            build "$dir/$name.raw" "$fee" --tx-in "$txin" "$@" --tx-out "$from+$change" || return 1
            sign "$dir/$name.raw" "$key" "$dir/$name.signed" || return 1
            PAID=$(cardano-cli conway transaction txid --tx-file "$dir/$name.signed" --output-text) || return 1
            if cardano-cli conway transaction submit --testnet-magic "$LD_MAGIC" \
                    --socket-path "$SOCKET" --tx-file "$dir/$name.signed" >"$dir/$name.log" 2>&1 \
                && wait_included "$PAID" "$from"; then
                return 0
            fi
        fi
        try=$((try + 1))
        [ "$try" -lt 5 ] || { echo "no $name after $try tries, see $dir/$name.log" >&2; return 1; }
        sleep 2
    done
    return 1
}

# One split, its inclusion, and the signed spends of its outputs in <dir>.
prepare_batch() {
    local dir="$1" outs fee txid i
    mkdir -p "$dir" || return 1
    outs=()
    i=0
    while [ "$i" -lt "$OUTPUTS" ]; do
        outs+=(--tx-out "$LOAD_ADDR+$VALUE")
        i=$((i + 1))
    done
    pay "$dir" split "$FUNDER_ADDR" "$FUNDER_SKEY" $((OUTPUTS * VALUE)) "${outs[@]}" || return 1
    txid=$PAID
    # One fee serves all spends, so it is that of the longest: the index is a
    # CBOR uint, one byte longer from #24 and two from #256.
    build "$dir/spend.raw" 0 --tx-in "$txid#$((OUTPUTS - 1))" --tx-out "$LOAD_ADDR+$VALUE" || return 1
    fee=$(min_fee "$dir/spend.raw") || return 1
    # signed in parallel, so that a batch is ready before the last one is used up
    local k pids="" p rc=0
    k=0
    while [ "$k" -lt "$LOAD_JOBS" ]; do
        sign_spends "$dir" "$txid" "$fee" "$k" &
        : > "$PIDS/$!" # recorded: load_cleanup ends it with the rest
        pids="$pids $!"
        k=$((k + 1))
    done
    for p in $pids; do
        wait "$p" || rc=1
        rm -f "${PIDS:?}/${p:?}"
    done
    return "$rc"
}

# sign_spends <dir> <split txid> <fee> <k>: the spends k, k + LOAD_JOBS, ...
sign_spends() {
    local dir="$1" txid="$2" fee="$3" k="$4" i
    i=$k
    while [ "$i" -lt "$OUTPUTS" ]; do
        parent_alive || return 1
        build "$dir/spend-$k.raw" "$fee" --tx-in "$txid#$i" --tx-out "$LOAD_ADDR+$((VALUE - fee))" || return 1
        sign "$dir/spend-$k.raw" "$LOAD_SKEY" "$dir/$i.signed" || return 1
        i=$((i + LOAD_JOBS))
    done
}

submit_one() { # <seq> <signed tx>
    local err
    if err=$(cardano-cli conway transaction submit --testnet-magic "$LD_MAGIC" \
            --socket-path "$SOCKET" --tx-file "$2" 2>&1); then
        printf '%s\tok\t\n' "$1" >> "$OUT/submits.tsv"
    else
        err=$(printf '%s' "$err" | tr '\n\t' '  ' | cut -c1-600)
        printf '%s\trefused\t%s\n' "$1" "$err" >> "$OUT/submits.tsv"
    fi
}

sample_one() { # <second>
    local v
    v=$(cardano-cli conway query tx-mempool info --testnet-magic "$LD_MAGIC" \
            --socket-path "$SOCKET" 2>/dev/null \
        | jq -er '"\(.numberOfTxs)\t\(.sizeInBytes)"' 2>/dev/null) || v=$(printf 'NA\tNA')
    printf '%s\t%s\n' "$1" "$v" >> "$OUT/mempool.tsv"
}

# Ends with its parent: nothing else ends it after a SIGKILL.
sample_loop() {
    local q=""
    while parent_alive; do
        # one query at a time: a stalled node must not collect processes
        if [ -z "$q" ] || ! kill -0 "$q" 2>/dev/null; then
            sample_one "$SECONDS" &
            q=$!
        fi
        sleep 0.5
    done
}

load_usage() {
    echo "usage: tx-load.sh --socket PATH [--seconds S] [--rate R] [--outputs N] [--min-median M] [--value LOVELACE] [--out DIR]" >&2
    exit 2
}

load_main() {
    SOCKET="" DURATION=120 RATE=20 OUTPUTS=300 MIN_MEDIAN=10 VALUE=3000000 OUT=""
    while [ $# -gt 0 ]; do
        [ $# -ge 2 ] || load_usage
        case $1 in
            --socket) SOCKET=$2 ;;
            --seconds) DURATION=$2 ;;
            --rate) RATE=$2 ;;
            --outputs) OUTPUTS=$2 ;;
            --min-median) MIN_MEDIAN=$2 ;;
            --value) VALUE=$2 ;;
            --out) OUT=$2 ;;
            *) load_usage ;;
        esac
        shift 2
    done
    [ -n "$SOCKET" ] || load_usage
    local v
    for v in "$DURATION" "$RATE" "$OUTPUTS" "$MIN_MEDIAN" "$VALUE"; do
        case $v in '' | *[!0-9]* | 0*) load_usage ;; esac
    done
    # 350 outputs is about the most that fits the 16384-byte transaction limit.
    [ "$OUTPUTS" -le 350 ] || { echo "--outputs is at most 350" >&2; exit 2; }
    [ "$VALUE" -ge 1500000 ] || { echo "--value is at least 1500000" >&2; exit 2; }
    [ -S "$SOCKET" ] || { echo "no socket at $SOCKET" >&2; exit 2; }

    OUT="${OUT:-$ZOO_STATE/load/$(date +%Y%m%dT%H%M%S)-$$}"
    PIDS="$OUT/pids"
    mkdir -p "$PIDS"
    : > "$OUT/mempool.tsv"
    : > "$OUT/submits.tsv"
    rm -f "${OUT:?}/started"

    MAIN_PID=$$ STOP=0 STARTED=0
    trap load_cleanup EXIT
    trap load_signal HUP INT TERM
    LOAD_CLI="${LOAD_CLI:-$(command -v cardano-cli)}"
    # Every call that asks the node, the zoo helpers' too, is bounded. Those that
    # do not (a batch is hundreds of them) end by themselves and run directly:
    # the polling would add 20 to 50 ms to each.
    cardano-cli() {
        case " $* " in
            *" --socket-path "*) bounded "$LOAD_CLI_TIMEOUT" "$LOAD_CLI" "$@" ;;
            *) "$LOAD_CLI" "$@" ;;
        esac
    }

    load_key "$ZOO_KEYS/load" && load_key "$ZOO_KEYS/load-funder" || exit 2
    LOAD_ADDR=$(cat "$ZOO_KEYS/load/payment.addr")
    LOAD_SKEY="$ZOO_KEYS/load/payment.skey"
    FUNDER_ADDR=$(cat "$ZOO_KEYS/load-funder/payment.addr")
    FUNDER_SKEY="$ZOO_KEYS/load-funder/payment.skey"
    local pp
    pp=$(zoo_pparams_file) && cp "$pp" "$OUT/pparams.json" || exit 2

    # the batches of the whole window and three to spare
    local need=$(((RATE * DURATION / OUTPUTS + 3) * (OUTPUTS * VALUE + 2000000) + 5000000))
    pay "$OUT" fund "$(cat "$ZOO_PAY_ADDR_FILE")" "$ZOO_PAY_SKEY" "$need" \
        --tx-out "$FUNDER_ADDR+$need" || { echo "setup failed: funding" >&2; exit 2; }

    batch=1
    echo "preparing the first batch of $OUTPUTS" >&2
    prepare_batch "$OUT/batch-1" || { echo "setup failed" >&2; exit 2; }

    next_pid=""
    prepare_next() {
        rm -rf "${OUT:?}/batch-$((batch + 1))"
        prepare_batch "$OUT/batch-$((batch + 1))" &
        next_pid=$!
    }

    sample_loop &
    sampler_pid=$!
    prepare_next
    touch "$OUT/started"
    STARTED=1
    echo "load started: $RATE tx/s for ${DURATION}s, files in $OUT" >&2

    interval=$(awk -v r="$RATE" 'BEGIN { printf "%.3f", 1 / r }')
    end=$((SECONDS + DURATION))
    seq=0 i=0 starved=0
    while [ "$STOP" = 0 ] && [ "$SECONDS" -lt "$end" ]; do
        if [ "$i" -ge "$OUTPUTS" ]; then
            if kill -0 "$next_pid" 2>/dev/null; then
                starved=$((starved + 1))
                sleep 0.5
                continue
            fi
            if wait "$next_pid"; then
                batch=$((batch + 1))
                i=0
            else
                echo "a split failed, preparing it again" >&2
            fi
            prepare_next
            continue
        fi
        submit_one "$seq" "$OUT/batch-$batch/$i.signed" &
        seq=$((seq + 1))
        i=$((i + 1))
        while [ "$(jobs -pr | wc -l)" -ge 64 ] && [ "$STOP" = 0 ]; do sleep 0.1; done
        sleep "$interval"
    done

    kill "$sampler_pid" "$next_pid" 2>/dev/null || true
    # submits still in flight end within their time limit
    waited=0
    while [ -n "$(jobs -pr)" ] && [ "$waited" -lt $((LOAD_CLI_TIMEOUT * 2 + 4)) ]; do
        sleep 0.5
        waited=$((waited + 1))
    done
    load_cleanup

    rc=0
    {
        echo "batches: $batch of $OUTPUTS; half seconds without a signed transaction: $starved"
        load_verdict "$OUT/mempool.tsv" "$OUT/submits.tsv" "$MIN_MEDIAN" "$DURATION" "$RATE"
    } > "$OUT/verdict.txt" || rc=$?
    cat "$OUT/verdict.txt"
    exit "$rc"
}

if [ "${BASH_SOURCE[0]}" != "$0" ]; then return 0; fi
set -euo pipefail
LIB_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../tx-zoo/lib/tx-zoo-common.sh
. "$LIB_DIR/../tx-zoo/lib/tx-zoo-common.sh"
load_main "$@"
