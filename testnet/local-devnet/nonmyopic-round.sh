#!/usr/bin/env bash
# GetNonMyopicMemberRewards round: dugite's reply against cardano-node's, byte for byte.
#
# No cardano-cli command sends this query, so tools/nonmyopic.py asks both nodes over their
# sockets, at one acquired point, for amounts and for credentials. It also compares
# GetRewardInfoPools and GetStakeDistribution2, which read the same live stake.
#
# The devnet's own pools would show little: one forges everything, the other has no stake.
# This round registers four more, on genesis delegators' stake (20 of equal size, all on pool1):
#
#   missed    delegators 16-20 (a quarter of the stake), and nobody runs it: missed blocks
#   below     delegator 11, with a pledge above what its owner holds
#   retiring  delegator 12, retires two epochs later while the delegation stands
#   fresh     delegator 13, registered so late that it has no history when it is asked for
#
# With nOpt 2 (overlay) the ranking decides which of them count as top pools.
#
# Timeline, E = the epoch of the registration (at least 2, so that there is a reward pot):
#   E+1  "before":  the retiring pool is there, its delegator has stake
#   E+2  "retired": it is gone; its delegator is still asked for
#   E+4  register "fresh"
#   E+5  "final":   stake delegated in E is in `go` from E+3, that epoch's blocks are rewarded
#        during E+4, and the likelihoods are stored at the boundary to E+5
# About 55 minutes with the 400-slot epochs.
#
# Usage: ./nonmyopic-round.sh          (stops a running devnet and sets up a new one)
#        LD_GENESIS_ORACLE_DIR=...     another copy of cardano-node 11.2.4
#
# Exit 0: all replies the same. 1: a reply differs. 2: not measured, which is not a pass.
set +e
cd "$(dirname "${BASH_SOURCE[0]}")" || exit 2

export LD_SHELLEY_SPEC_EXTRA="$PWD/config/spec/overlays/nopt-2.json"
. ./lib/oracle-11.2.4.sh
. ./lib/common.sh
set +e
(require_pinned_11_2_4) || exit 2
require_oracle

step() { echo; echo "########## $* ##########"; date -u +%H:%M:%SZ; }
note() { printf '[NOTE] %s\n' "$*"; }
give_up() { printf '[NOT MEASURED] %s\n' "$*"; exit 2; }

step "setup + run (nOpt 2)"
./stop.sh >/dev/null 2>&1
WORK="$LD_STATE/nonmyopic-round"
SETUP_OUTPUT=$(./setup.sh 2>&1) || give_up "setup failed: $(tail -5 <<<"$SETUP_OUTPUT")"
# Only now: setup.sh empties logs/ and state/, and archives evidence/.
OUT="$LD_EVIDENCE/nonmyopic-$(date -u +%Y%m%dT%H%M%SZ)"
mkdir -p "$OUT" || give_up "cannot write to $OUT"
# What is measured: run.sh starts both dugite nodes from this one file.
binaries() { "$DUGITE_BIN" --version && "$CARDANO_NODE_BIN" --version && shasum -a 256 "$DUGITE_BIN" "$CARDANO_NODE_BIN"; }
binaries > "$OUT/binaries.txt" || give_up "the versions of the binaries are not known"
cat "$OUT/binaries.txt"
./run.sh > "$OUT/run.log" 2>&1 || give_up "run failed, see $OUT/run.log"
mkdir -p "$WORK"
[ "$(jq '.protocolParams.nOpt' "$LD_GENESIS/shelley-genesis.json")" = 2 ] || give_up "the genesis does not have nOpt 2"
SOCK="$LD_RELAY_SOCK"

epoch() { cardano-cli query tip --testnet-magic "$LD_MAGIC" --socket-path "$LD_CARDANO_BP_SOCK" 2>/dev/null | jq -r '.epoch // empty'; }

# wait_epoch <epoch>: until cardano-node's tip is 20 slots into it.
wait_epoch() {
    local deadline=$(( $(date +%s) + 3600 )) e
    while :; do
        e=$(epoch)
        [ "${e:-0}" -ge "$1" ] && break
        [ "$(date +%s)" -ge "$deadline" ] && give_up "epoch $1 did not come (at ${e:-?})"
        sleep "${NM_POLL:-10}"
    done
    [ "$(epoch)" = "$1" ] || give_up "epoch $1 is already over"
    sleep "${NM_SETTLE:-20}"
    note "epoch $(epoch)"
}

deleg() { printf '%s/stake-delegators/delegator%s' "$LD_GENESIS" "$1"; }
key_hash() { cardano-cli conway stake-address key-hash --stake-verification-key-file "$(deleg "$1")/staking.vkey"; }

# new_pool <name> <owner delegator> <pledge> <relay port>: keys and registration certificate.
new_pool() {
    local d="$WORK/$1" owner
    owner="$(deleg "$2")/staking.vkey"
    mkdir -p "$d"
    cardano-cli conway node key-gen --cold-verification-key-file "$d/cold.vkey" \
        --cold-signing-key-file "$d/cold.skey" \
        --operational-certificate-issue-counter-file "$d/counter" >/dev/null \
    && cardano-cli conway node key-gen-VRF --verification-key-file "$d/vrf.vkey" \
        --signing-key-file "$d/vrf.skey" >/dev/null \
    && cardano-cli conway stake-pool registration-certificate \
        --cold-verification-key-file "$d/cold.vkey" --vrf-verification-key-file "$d/vrf.vkey" \
        --pool-pledge "$3" --pool-cost 340000000 --pool-margin 0.05 \
        --pool-reward-account-verification-key-file "$owner" \
        --pool-owner-stake-verification-key-file "$owner" \
        --single-host-pool-relay 127.0.0.1 --pool-relay-port "$4" \
        --testnet-magic "$LD_MAGIC" --out-file "$d/reg.cert" \
    && cardano-cli conway stake-pool id --cold-verification-key-file "$d/cold.vkey" --output-hex > "$d/id.hex" \
        || give_up "no certificate for the pool '$1'"
}

# delegate <name> <delegator>...
delegate() {
    local d="$WORK/$1" n; shift
    for n in "$@"; do
        cardano-cli conway stake-address stake-delegation-certificate \
            --stake-verification-key-file "$(deleg "$n")/staking.vkey" \
            --cold-verification-key-file "$d/cold.vkey" --out-file "$d/deleg-$n.cert" \
            || give_up "no delegation certificate for delegator $n"
    done
}

# submit <name> <certificate>... -- <signing key>...: paid by delegator 1, and waited for on
# every node. The change goes back to the same address, so no pool's stake moves with it.
submit() {
    local name="$1" certs=() keys=() to_keys=0 a; shift
    for a in "$@"; do
        if [ "$a" = -- ]; then to_keys=1
        elif [ "$to_keys" = 1 ]; then keys+=(--signing-key-file "$a")
        else certs+=(--certificate-file "$a"); fi
    done
    local addr txin txid s i
    addr=$(cardano-cli conway address build --payment-verification-key-file "$(deleg 1)/payment.vkey" \
        --stake-verification-key-file "$(deleg 1)/staking.vkey" --testnet-magic "$LD_MAGIC")
    txin=$(cardano-cli conway query utxo --testnet-magic "$LD_MAGIC" --socket-path "$SOCK" \
        --address "$addr" --output-json | jq -r 'to_entries | max_by(.value.value.lovelace) | .key // empty')
    [ -n "$txin" ] || give_up "delegator 1 has no output to pay with"
    cardano-cli conway transaction build --testnet-magic "$LD_MAGIC" --socket-path "$SOCK" \
        --tx-in "$txin" --change-address "$addr" "${certs[@]}" \
        --witness-override $(( 1 + ${#keys[@]} / 2 )) --out-file "$WORK/$name.raw" > "$OUT/$name.log" 2>&1 \
    && cardano-cli conway transaction sign --testnet-magic "$LD_MAGIC" --tx-body-file "$WORK/$name.raw" \
        --signing-key-file "$(deleg 1)/payment.skey" "${keys[@]}" --out-file "$WORK/$name.signed" >> "$OUT/$name.log" 2>&1 \
    && cardano-cli conway transaction submit --testnet-magic "$LD_MAGIC" --socket-path "$SOCK" \
        --tx-file "$WORK/$name.signed" >> "$OUT/$name.log" 2>&1 \
        || give_up "transaction $name: $(tail -3 "$OUT/$name.log" | tr '\n' ' ')"
    txid=$(cardano-cli conway transaction txid --tx-file "$WORK/$name.signed" --output-text)
    for s in "$LD_CARDANO_BP_SOCK" "$LD_RELAY_SOCK" "$LD_DUGITE_BP_SOCK"; do
        for i in $(seq 1 90); do
            cardano-cli conway query utxo --testnet-magic "$LD_MAGIC" --socket-path "$s" \
                --address "$addr" --output-json 2>/dev/null | jq -e --arg t "$txid" 'keys | any(startswith($t))' >/dev/null && break
            [ "$i" = 90 ] && give_up "transaction $name is not on $s after 90 tries"
            sleep "${NM_TX_POLL:-2}"
        done
    done
    note "$name: $txid"
}

VERDICT=0
# compare <stage>
compare() {
    step "compare: $1"
    python3 -I tools/nonmyopic.py "$1" "$WORK/setup.json" "$OUT" "$LD_CARDANO_BP_SOCK" \
        "relay=$LD_RELAY_SOCK" "dugite-bp=$LD_DUGITE_BP_SOCK" 2>&1 | tee "$OUT/$1.txt"
    local rc=${PIPESTATUS[0]}
    case "$rc" in
        0) ;;
        2) [ "$VERDICT" = 0 ] && VERDICT=2 ;;
        *) VERDICT=1 ;;
    esac
}

step "register the pools"
PLEDGE_ALL=$(jq '[.initialFunds[]] | max' "$LD_GENESIS/shelley-genesis.json")
new_pool missed   16 1000000000          3091
new_pool below    11 "$PLEDGE_ALL"       3092
new_pool retiring 12 1000000000          3093
new_pool fresh    13 1000000000          3094
delegate missed 16 17 18 19 20
delegate below 11
delegate retiring 12
delegate fresh 13
E=$(epoch)
[ "${E:-0}" -ge 2 ] || { wait_epoch 2; }
E=$(epoch)
[ -n "$E" ] || give_up "cardano-node's epoch is unreadable"
cardano-cli conway stake-pool deregistration-certificate \
    --cold-verification-key-file "$WORK/retiring/cold.vkey" --epoch $(( E + 2 )) \
    --out-file "$WORK/retiring/retire.cert" || give_up "no retirement certificate"
submit register "$WORK"/{missed,below,retiring}/reg.cert \
    "$WORK"/missed/deleg-{16,17,18,19,20}.cert "$WORK/below/deleg-11.cert" "$WORK/retiring/deleg-12.cert" \
    -- "$WORK"/{missed,below,retiring}/cold.skey \
    "$(deleg 11)/staking.skey" "$(deleg 12)/staking.skey" "$(deleg 16)/staking.skey" \
    "$(deleg 17)/staking.skey" "$(deleg 18)/staking.skey" "$(deleg 19)/staking.skey" "$(deleg 20)/staking.skey"
submit retire "$WORK/retiring/retire.cert" -- "$WORK/retiring/cold.skey"
[ "$(epoch)" = "$E" ] || give_up "the registration crossed an epoch boundary"

jq -n --argjson magic "$LD_MAGIC" \
    --arg forging "$(cat "$LD_KEYS/pool1/pool.id.hex")" --arg missed "$(cat "$WORK/missed/id.hex")" \
    --arg below "$(cat "$WORK/below/id.hex")" --arg retiring "$(cat "$WORK/retiring/id.hex")" \
    --arg fresh "$(cat "$WORK/fresh/id.hex")" \
    --arg k1 "$(key_hash 1)" --arg k16 "$(key_hash 16)" --arg k11 "$(key_hash 11)" --arg k12 "$(key_hash 12)" \
    '{magic: $magic, pools: {forging: $forging, missed: $missed, below: $below, retiring: $retiring, fresh: $fresh},
      keys: {forging: $k1, missed: $k16, below: $k11, retiring: $k12},
      coins: [0, 1, 1000000000, 1000000000000, 1350000000000000, 20000000000000000]}' \
    > "$WORK/setup.json" || give_up "setup.json"
cp "$WORK/setup.json" "$OUT/"

wait_epoch $(( E + 1 )); compare before
wait_epoch $(( E + 2 )); compare retired
wait_epoch $(( E + 4 ))
submit fresh "$WORK/fresh/reg.cert" "$WORK/fresh/deleg-13.cert" \
    -- "$WORK/fresh/cold.skey" "$(deleg 13)/staking.skey"
wait_epoch $(( E + 5 )); compare final

step "SUMMARY"
grep -hE '^(before|retired|final): ' "$OUT"/{before,retired,final}.txt
if ! binaries 2>/dev/null | cmp -s - "$OUT/binaries.txt"; then
    note "a binary changed during the round, so it is not known what answered"
    [ "$VERDICT" = 0 ] && VERDICT=2
fi
note "raw replies: $OUT; the devnet is still running, ./stop.sh ends it"
case "$VERDICT" in
    0) echo "PASS: dugite's replies equal cardano-node's at every stage" ;;
    1) echo "FAIL: a reply differs" ;;
    *) echo "NOT MEASURED: see above" ;;
esac
exit "$VERDICT"
