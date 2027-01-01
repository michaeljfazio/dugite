# shellcheck shell=bash
# Samples `query ledger-state` of a dugite node and a cardano-node at the same
# block, during a round, and compares the replies byte for byte
# (scripts/validation/compare-ledger-state.py). Source it after lib/common.sh.
#
#   lsp_start <dugite socket> <cardano-node socket> <dir>   starts the sampler
#   lsp_finish <last epoch> <field,...>                     ends it, writes the verdict
#   lsp_stop                                                ends it, no verdict
#
# Two samples an epoch: "early", as soon as the epoch is seen, and "late", in its
# last 60 slots, when the reward update is there too. The sampler runs beside the
# round and only sends queries, so it changes nothing that the round checks, and
# it asks again after a restart of a node.
#
# Rules
#   - Both nodes have the same tip before and after the two queries, else the
#     replies are thrown away and asked for again. No such moment in the phase is
#     NOTMEASURED, never a pass.
#   - A query that only dugite fails, at a common tip, at every try, is a FAIL.
#   - The red control runs on every pair of replies, whatever its verdict: one
#     changed bit in cardano-node's own reply has to be reported.
#   - All replies stay in <dir>/e<epoch>-<phase>/.
#
# It starts no node. Whoever starts a cardano-node for it that has to sync from a
# public network must not give that node `--host-addr 127.0.0.1`: it also dials
# from that address, so every connection to a public peer fails.

LSP_COMPARE="$LD_REPO_ROOT/scripts/validation/compare-ledger-state.py"
LSP_PID=""
LSP_LATE_SLOTS="${LSP_LATE_SLOTS:-60}"   # a late sample: this many slots before the end
LSP_TRIES="${LSP_TRIES:-40}"             # for one sample
LSP_PAUSE="${LSP_PAUSE:-2}"              # seconds between two tries

# lsp_tip <socket> — "<epoch> <slots to the end of the epoch> <block> <hash>"
lsp_tip() {
    cardano-cli query tip --testnet-magic "$LD_MAGIC" --socket-path "$1" 2>/dev/null \
        | jq -r 'select(.hash and .epoch != null) | "\(.epoch) \(.slotsToEpochEnd) \(.block) \(.hash)"' 2>/dev/null
}

lsp_reply() { # <socket> <file>
    cardano-cli conway query ledger-state --output-text --testnet-magic "$LD_MAGIC" \
        --socket-path "$1" --out-file "$2"
}

lsp_record() { # <epoch> <phase> <verdict> <block> <hash> <note>
    printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "$4" "$5" "$(printf '%s' "$6" | tr '\t\n' '  ')" \
        >> "$LSP_DIR/samples.tsv"
}

# The deposits of the pools in the genesis file: the one difference that the comparison knows, in
# epoch 0 only. Without a genesis file nothing is known.
lsp_genesis_pool_deposits() {
    jq '(.staking.pools // {} | length) * .protocolParams.poolDeposit' "${LD_GENESIS:-}/shelley-genesis.json" 2>/dev/null || echo 0
}

# lsp_sample <epoch> <phase> — one line in samples.tsv, whatever happens.
lsp_sample() {
    local epoch="$1" phase="$2" dir="$LSP_DIR/e$1-$2" i a b e block hash dpid drc crc rc red
    local why="no common tip" donly=0 both=0
    mkdir -p "$dir"
    for ((i = 0; i < LSP_TRIES; i++)); do
        [ "$i" = 0 ] || sleep "$LSP_PAUSE"
        a=$(lsp_tip "$LSP_DUGITE"); b=$(lsp_tip "$LSP_CARDANO")
        read -r e _ block hash <<< "$b"
        [ -z "$e" ] || [ "$e" -le "$epoch" ] || { why="$why, then epoch $e began"; break; }
        # The hash alone says which block it is; the slots left may move without one.
        a=${a##* }
        [ -n "$a" ] && [ "$a" = "$hash" ] && [ "$e" = "$epoch" ] || continue
        rm -f "$dir/dugite" "$dir/cardano-node"
        lsp_reply "$LSP_DUGITE" "$dir/dugite" 2>> "$dir/query.log" & dpid=$!
        lsp_reply "$LSP_CARDANO" "$dir/cardano-node" 2>> "$dir/query.log"; crc=$?
        wait "$dpid"; drc=$?
        b=$(lsp_tip "$LSP_CARDANO")
        [ "$(lsp_tip "$LSP_DUGITE" | awk '{print $4}')" = "$a" ] && [ "${b##* }" = "$a" ] \
            || { why="the tip moved during the queries"; continue; }
        both=$((both + 1))
        [ "$crc" = 0 ] && [ -s "$dir/cardano-node" ] \
            || { why="cardano-node's query failed, code $crc"; continue; }
        [ "$drc" = 0 ] && [ -s "$dir/dugite" ] \
            || { why="dugite's query failed, code $drc"; donly=$((donly + 1)); continue; }
        python3 "$LSP_COMPARE" sample "$dir/dugite" "$dir/cardano-node" "$(lsp_genesis_pool_deposits)" > "$dir/fields.tsv" 2>&1; rc=$?
        python3 "$LSP_COMPARE" red "$dir/cardano-node" > "$dir/red.tsv" 2>&1; red=$?
        case $rc in
            0) lsp_record "$epoch" "$phase" PASS "$block" "$hash" "" ;;
            1) lsp_record "$epoch" "$phase" FAIL "$block" "$hash" "a difference" ;;
            *) lsp_record "$epoch" "$phase" NOTMEASURED "$block" "$hash" "the comparison ended with code $rc: $(tail -n 1 "$dir/fields.tsv")" ;;
        esac
        printf '%s\t%s\t%s\n' "$epoch" "$phase" "$red" >> "$LSP_DIR/red.tsv"
        return 0
    done
    if [ "$donly" -gt 0 ] && [ "$donly" = "$both" ]; then
        printf 'FAIL\twhole-reply\t-\t%s in %s of %s tries at a common tip, cardano-node answered; %s\n' \
            "$why" "$donly" "$both" "$(tail -n 1 "$dir/query.log" | tr '\t' ' ')" > "$dir/fields.tsv"
        lsp_record "$epoch" "$phase" FAIL "${block:--}" "${hash:--}" "$why"
    else
        lsp_record "$epoch" "$phase" NOTMEASURED "${block:--}" "${hash:--}" "$why ($i tries)"
    fi
}

lsp_sampler() {
    set +e
    trap - EXIT
    local early=-1 late=-1 e left stop
    while :; do
        stop=0; [ -e "$LSP_DIR/stop" ] && stop=1
        read -r e left _ <<< "$(lsp_tip "$LSP_CARDANO")"
        if [ -n "$e" ] && [ "$e" -gt "$early" ]; then
            early=$e
            # An epoch seen in its last slots gets its late sample only.
            if [ "$left" -gt "$LSP_LATE_SLOTS" ]; then lsp_sample "$e" early; continue; fi
        fi
        if [ -n "$e" ] && [ "$e" -gt "$late" ] && [ "$left" -le "$LSP_LATE_SLOTS" ]; then
            late=$e; lsp_sample "$e" late; continue
        fi
        [ "$stop" = 0 ] || break
        sleep "$LSP_PAUSE"
    done
}

lsp_start() { # <dugite socket> <cardano-node socket> <dir>
    LSP_DUGITE="$1" LSP_CARDANO="$2" LSP_DIR="$3"
    mkdir -p "$LSP_DIR"
    rm -f "$LSP_DIR/stop" "$LSP_DIR/samples.tsv" "$LSP_DIR/red.tsv"
    lsp_sampler > "$LSP_DIR/sampler.log" 2>&1 &
    LSP_PID=$!
}

lsp_stop() {
    [ -n "$LSP_PID" ] || return 0
    kill "$LSP_PID" 2>/dev/null
    wait "$LSP_PID" 2>/dev/null
    LSP_PID=""
}

# lsp_finish <last epoch> <field,...> — lets the sampler end the sample it is at,
# and writes <dir>/verdict.tsv (verdict, name, detail). Returns 0 all PASS, 1 a
# FAIL, 3 no FAIL but something was not measured.
lsp_finish() {
    local i alive=1 rc out="$LSP_DIR/verdict.tsv" epoch phase red n=0
    touch "$LSP_DIR/stop"
    for ((i = 0; i < 180; i++)); do
        kill -0 "$LSP_PID" 2>/dev/null || { alive=0; break; }
        sleep 1
    done
    lsp_stop
    python3 "$LSP_COMPARE" round "$LSP_DIR" "$1" --need "$2" > "$out" 2> "$LSP_DIR/verdict.err"; rc=$?
    if [ "$rc" != 0 ] && [ "$rc" != 1 ] && [ "$rc" != 3 ] || [ ! -s "$out" ] || [ -s "$LSP_DIR/verdict.err" ]; then
        printf 'FAIL\tverdict\tthe script that writes the verdict ended with code %s: %s\n' \
            "$rc" "$(tail -n 1 "$LSP_DIR/verdict.err")" >> "$out"
        rc=1
    fi
    if [ "$alive" = 1 ]; then
        printf 'NOTMEASURED\tsampler\tthe last sample did not end in 180 s\n' >> "$out"
        [ "$rc" = 1 ] || rc=3
    fi
    if [ -s "$LSP_DIR/red.tsv" ]; then
        while IFS=$'\t' read -r epoch phase red; do
            n=$((n + 1))
            [ "$red" = 0 ] && continue
            if [ "$red" = 3 ]; then
                printf 'NOTMEASURED\tred-control-e%s-%s\tthe reply could not be read\n' "$epoch" "$phase" >> "$out"
                [ "$rc" = 1 ] || rc=3
            else
                printf 'FAIL\tred-control-e%s-%s\ta changed bit was not reported, code %s: %s\n' "$epoch" "$phase" "$red" \
                    "$(grep '^FAIL' "$LSP_DIR/e$epoch-$phase/red.tsv" | tr '\t\n' '  ')" >> "$out"
                rc=1
            fi
        done < "$LSP_DIR/red.tsv"
        grep -q 'red-control' "$out" \
            || printf 'PASS\tred-control\tevery changed bit was reported, in %s samples\n' "$n" >> "$out"
    else
        printf 'NOTMEASURED\tred-control\tit had no reply to run on\n' >> "$out"
        [ "$rc" = 1 ] || rc=3
    fi
    return "$rc"
}
