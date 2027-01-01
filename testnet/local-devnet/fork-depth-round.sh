#!/usr/bin/env bash
# fork-depth-round.sh [--depth N] [--key-deposit] — roll a follower back exactly N blocks.
#
# Run it once with --depth 40 (= k: the followers must switch) and once with
# --depth 41 (k+1: they must refuse). No sudo and no firewall.
#
#   cardano-bp (pool2) starts as a plain follower, so the only producer is
#   dugite-bp (pool1). Both followers, dugite-relay and cardano-arbiter, are
#   peered with dugite-bp only.
#   1. build a common chain, then SIGSTOP dugite-bp: nothing forges, and all
#      nodes settle on one block, the common block.
#   2. restart cardano-bp as a producer with no peers. No node lists it, so the
#      partition is complete by construction; it is still checked. Its first
#      forged block must build on the common block: had it come back lower, the
#      fork would be deeper than N+1 and prove nothing about that depth.
#   3. SIGCONT dugite-bp and SIGSTOP it at common + N.
#   4. join: SIGHUP the followers with the topology that also names cardano-bp,
#      whose chain is longer by then.
#
# With --key-deposit (depth 38 unless given) the fork goes across the epoch boundary that enacts a
# new keyDeposit, and the deposits of the nodes are compared afterwards: lib/key-deposit-fork.sh.
#
# setup.sh wipes evidence/, so the logs go to evidence-archive/.
# Signals only nodes this run started: SIGSTOP, SIGCONT, SIGHUP, SIGTERM.
# Exit: 0 pass, 1 fail, 3 nothing measured.
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR" || exit 2
. "$SCRIPT_DIR/lib/common.sh"
. "$SCRIPT_DIR/lib/metrics.sh"
. "$SCRIPT_DIR/lib/fork-depth.sh"
require_oracle

DEPTH="" KEY_DEPOSIT=0
while [ $# -gt 0 ]; do
    case "$1" in
        --depth) DEPTH="${2:-}"; [ $# -ge 2 ] || DEPTH=missing; shift ;;
        --key-deposit) KEY_DEPOSIT=1 ;;
        *) DEPTH=missing ;;
    esac
    shift
done
[ -n "$DEPTH" ] || { DEPTH=40; [ "$KEY_DEPOSIT" = 0 ] || DEPTH=38; }
[[ "$DEPTH" =~ ^[1-9][0-9]*$ ]] || die "usage: $0 [--depth N] [--key-deposit]"
K=$(jq -r .securityParam config/spec/shelley-spec.json)
[ "$KEY_DEPOSIT" = 0 ] || [ "$DEPTH" -le "$K" ] || die "--key-deposit needs a depth of at most $K"
COMMON_MIN=5
REFUSED=fork_too_deep
EVID="$LD_ROOT/evidence-archive/fork-depth/$DEPTH-$(date -u +%Y%m%dT%H%M%SZ)"
mkdir -p "$EVID"

say() { echo "[$(date -u +%H:%M:%SZ)] $*" | tee -a "$EVID/round.log"; }
nothing_measured() { say "INCONCLUSIVE: $*"; exit 3; }

# "<block> <hash>" of a node's tip, empty when it does not answer within 10 s.
# Never ask a SIGSTOPped node: its socket still listens.
tip() {
    perl -e 'alarm 10; exec @ARGV' cardano-cli query tip \
        --testnet-magic "$LD_MAGIC" --socket-path "$1" 2>/dev/null \
        | jq -r '"\(.block) \(.hash)"' 2>/dev/null
}
slot_of() { perl -e 'alarm 10; exec @ARGV' cardano-cli query tip --testnet-magic "$LD_MAGIC" --socket-path "$1" 2>/dev/null | jq -r '.slot // empty'; }
slot_span() { local s; s=$(slot_of "$LD_RELAY_SOCK"); [ -n "$s" ] && [ -n "$COMMON_SLOT" ] && echo $((s - COMMON_SLOT)); }
block_of() { local t; t=$(tip "$1"); echo "${t%% *}"; }

# wait_block <socket> <block> <seconds> — until the tip is at least at <block>.
wait_block() {
    local end=$((SECONDS + $3)) b
    while [ "$SECONDS" -lt "$end" ]; do
        b=$(block_of "$1")
        [[ "$b" =~ ^[0-9]+$ ]] && [ "$b" -ge "$2" ] && return 0
        sleep 0.2
    done
    return 1
}

node_pid() { cat "${LD_STATE:?}/${1:?}.pid"; }
sig() { # <signal> <node>
    local pid
    pid=$(node_pid "$2") && kill "-$1" "$pid" || nothing_measured "could not send $1 to $2"
}

stop_round() {
    local name pid
    if [ -f "$LD_STATE/dugite-bp.pid" ]; then
        kill -CONT "$(node_pid dugite-bp)" 2>/dev/null
    fi
    for name in dugite-bp dugite-relay cardano-bp cardano-arbiter; do
        [ -f "$LD_STATE/$name.pid" ] || continue
        pid=$(node_pid "$name")
        kill -TERM "$pid" 2>/dev/null
        for _ in $(seq 60); do
            kill -0 "$pid" 2>/dev/null || break
            sleep 1
        done
        if kill -0 "$pid" 2>/dev/null; then
            say "WARNING: $name (pid $pid) is still running after 60 s"
        else
            rm -f "${LD_STATE:?}/${name:?}.pid"
        fi
    done
}

start_cardano() { # <name> <port> <socket> <log> [forging args...]
    local name="$1" port="$2" sock="$3" log="$4"
    shift 4
    cardano-node run \
        --config        "$LD_CONFIG/$name.config.json" \
        --topology      "$LD_CONFIG/$name.topology.json" \
        --database-path "$LD_STATE/$name.db" \
        --socket-path   "$sock" \
        --host-addr     127.0.0.1 \
        --port          "$port" \
        "$@" >>"$log" 2>&1 &
    echo $! >"$LD_STATE/$name.pid"
}

set_peers() { # <node> <port>
    local f="$LD_CONFIG/$1.topology.json"
    jq --argjson port "$2" \
        '.localRoots = [{accessPoints: [{address: "127.0.0.1", port: $port}],
                         advertise: false, trustable: true, valency: 1}]' \
        "$f" >"$f.new" && mv "$f.new" "$f" || die "could not write $f"
}

# ── setup ────────────────────────────────────────────────────────────────
say "depth $DEPTH, k=$K, evidence in $EVID"
LD_TWO_FORGERS=1 LD_POOL2_STAKE_PCT=60 ./setup.sh >"$EVID/setup.log" 2>&1 \
    || die "setup.sh failed, see $EVID/setup.log"
# Without the marker run.sh starts cardano-bp as a follower.
mv "$LD_GENESIS/.two-forgers" "$LD_GENESIS/.two-forgers.held" || die "no two-forger genesis"
cp "$LD_CONFIG/dugite-relay.topology.json" "$EVID/relay.topology.joined.json"
cp "$LD_CONFIG/cardano-arbiter.topology.json" "$EVID/arbiter.topology.joined.json"
set_peers dugite-relay "$LD_DUGITE_BP_PORT"
set_peers cardano-arbiter "$LD_DUGITE_BP_PORT"

trap stop_round EXIT
./run.sh >"$EVID/run.log" 2>&1 || die "run.sh failed, see $EVID/run.log"
start_cardano cardano-arbiter "$LD_CARDANO_ARBITER_PORT" "$LD_CARDANO_ARBITER_SOCK" \
    "$LD_LOGS/cardano-arbiter.log"
wait_for_socket "$LD_CARDANO_ARBITER_SOCK" 300

# ── 1. the common block ──────────────────────────────────────────────────
wait_block "$LD_CARDANO_ARBITER_SOCK" "$COMMON_MIN" 300 \
    || nothing_measured "no common chain of $COMMON_MIN blocks"
if [ "$KEY_DEPOSIT" = 1 ]; then
    . ./lib/key-deposit-fork.sh
    trap 'zoo_anchor_stop; stop_round' EXIT
    kd_prepare
fi
sig STOP dugite-bp
sleep 20
COMMON=$(tip "$LD_RELAY_SOCK")
[ -n "$COMMON" ] \
    && [ "$COMMON" = "$(tip "$LD_CARDANO_BP_SOCK")" ] \
    && [ "$COMMON" = "$(tip "$LD_CARDANO_ARBITER_SOCK")" ] \
    || nothing_measured "the nodes did not settle on one block"
H0=${COMMON%% *}
COMMON_SLOT=$(slot_of "$LD_RELAY_SOCK")
say "common block: $COMMON"

# ── 2. the partition ─────────────────────────────────────────────────────
sig TERM cardano-bp
for _ in $(seq 60); do kill -0 "$(node_pid cardano-bp)" 2>/dev/null || break; sleep 1; done
kill -0 "$(node_pid cardano-bp)" 2>/dev/null && nothing_measured "cardano-bp did not stop"
jq '.localRoots = []' "$LD_CONFIG/cardano-bp.topology.json" >"$EVID/cbp.topology.alone.json" \
    && cp "$EVID/cbp.topology.alone.json" "$LD_CONFIG/cardano-bp.topology.json" \
    || die "could not isolate cardano-bp"
CBP_FROM=$(($(wc -l <"$LD_LOGS/cardano-bp.log") + 1))
start_cardano cardano-bp "$LD_CARDANO_BP_PORT" "$LD_CARDANO_BP_SOCK" "$LD_LOGS/cardano-bp.log" \
    --shelley-kes-key "$LD_KEYS/pool2/kes.skey" \
    --shelley-vrf-key "$LD_KEYS/pool2/vrf.skey" \
    --shelley-operational-certificate "$LD_KEYS/pool2/opcert.cert"
wait_for_socket "$LD_CARDANO_BP_SOCK" 120
wait_block "$LD_CARDANO_BP_SOCK" $((H0 + 3)) 90 \
    || nothing_measured "cardano-bp did not forge on its own"
# "<blockNo - 1> <parent hash>" of its first block since the restart.
PARENT=$(tail -n +"$CBP_FROM" "$LD_LOGS/cardano-bp.log" \
    | jq -rR 'fromjson? | select(.ns == "Forge.Loop.ForgedBlock") | "\(.data.blockNo - 1) \(.data.blockPrev)"' \
    | head -n 1)
[ "$PARENT" = "$COMMON" ] \
    || nothing_measured "cardano-bp's first block after the restart builds on '$PARENT', not on the common block '$COMMON'"
[ "$(tip "$LD_RELAY_SOCK")" = "$COMMON" ] && [ "$(tip "$LD_CARDANO_ARBITER_SOCK")" = "$COMMON" ] \
    || nothing_measured "a follower moved while dugite-bp was stopped: the partition leaks"
say "partition holds: cardano-bp forges alone, both followers stay on the common block"

# ── 3. the followers at common + N ───────────────────────────────────────
sig CONT dugite-bp
[ "$KEY_DEPOSIT" = 0 ] || kd_start_forks
wait_block "$LD_RELAY_SOCK" $((H0 + DEPTH)) $((DEPTH * 10 + 120)) \
    || nothing_measured "the followers did not reach common + $DEPTH"
sig STOP dugite-bp
sleep 10
HELD=$(tip "$LD_RELAY_SOCK")
[ "${HELD%% *}" = $((H0 + DEPTH)) ] \
    || nothing_measured "dugite-relay holds '${HELD}', not block $((H0 + DEPTH)): run again"
[ "$(tip "$LD_CARDANO_ARBITER_SOCK")" = "$HELD" ] \
    || nothing_measured "the two followers do not hold the same tip"
say "both followers hold $HELD, exactly $DEPTH blocks above the common block"
# The slots between the two, which vary from run to run: the limit is k blocks, whatever the slots
# (dugite once refused above 2 * k / f of them). A shorter span leaves that untested, and says so.
SPAN=$(slot_span) || nothing_measured "no slots of the common block and the held tip"
OLD_LIMIT=$(jq -r '(2 * .securityParam / .activeSlotsCoeff) | floor' config/spec/shelley-spec.json)
if [ "$SPAN" -gt "$OLD_LIMIT" ]; then say "the rollback spans $SPAN slots, more than 2k/f = $OLD_LIMIT"
else say "NOT TESTED: a rollback of more than 2k/f = $OLD_LIMIT slots; this one spans $SPAN"; fi

# ── 4. join ──────────────────────────────────────────────────────────────
wait_block "$LD_CARDANO_BP_SOCK" $((H0 + DEPTH + 3)) $((DEPTH * 10 + 120)) \
    || nothing_measured "cardano-bp's chain did not grow longer than the followers'"
[ "$KEY_DEPOSIT" = 0 ] || kd_check_held
refusals() {
    metric_counter "$LD_DUGITE_RELAY_METRICS_PORT" \
        "dugite_chainsync_sessions_ended_total{reason=\"$REFUSED\"}"
}
R0=$(refusals) || nothing_measured "no refusal counter on dugite-relay"
RELAY_FROM=$(($(wc -l <"$LD_LOGS/dugite-relay.log") + 1))
DBP_FROM=$(($(wc -l <"$LD_LOGS/dugite-bp.log") + 1))
ARB_FROM=$(($(wc -l <"$LD_LOGS/cardano-arbiter.log") + 1))
cp "$EVID/relay.topology.joined.json" "$LD_CONFIG/dugite-relay.topology.json"
cp "$EVID/arbiter.topology.joined.json" "$LD_CONFIG/cardano-arbiter.topology.json"
say "join: cardano-bp at $(tip "$LD_CARDANO_BP_SOCK")"
sig HUP dugite-relay
sig HUP cardano-arbiter

# No associative array: macOS /bin/bash is 3.2.
follower_state() { # <socket> <state so far> — unread is not a state
    local longer now
    [ "$2" = switched ] && { echo switched; return; }
    longer=$(tip "$LD_CARDANO_BP_SOCK")
    now=$(tip "$1")
    if [ -z "$now" ]; then echo "$2"
    elif [ "$now" = "$longer" ]; then echo switched
    elif [ "$now" = "$HELD" ]; then echo held
    else echo other; fi
}
RELAY_STATE=other
ARB_STATE=other
end=$((SECONDS + 120))
while [ "$SECONDS" -lt "$end" ]; do
    RELAY_STATE=$(follower_state "$LD_RELAY_SOCK" "$RELAY_STATE")
    ARB_STATE=$(follower_state "$LD_CARDANO_ARBITER_SOCK" "$ARB_STATE")
    [ "$RELAY_STATE" = switched ] && [ "$ARB_STATE" = switched ] && break
    sleep 1
done
say "after the join: dugite-relay $RELAY_STATE, cardano-arbiter $ARB_STATE, cardano-bp $(tip "$LD_CARDANO_BP_SOCK")"

KD_RC=0
if [ "$KEY_DEPOSIT" = 1 ] && [ "$RELAY_STATE" = switched ] && [ "$ARB_STATE" = switched ]; then
    kd_verdict || KD_RC=1
fi

# ── verdict ──────────────────────────────────────────────────────────────
R1=$(refusals) || nothing_measured "dugite-relay no longer serves its metrics"
ROLLED=$(tail -n +"$RELAY_FROM" "$LD_LOGS/dugite-relay.log" \
    | sed $'s/\x1b\\[[0-9;]*m//g' | grep 'VolatileDB: chain switch' \
    | grep -o 'rollback_count[=":]*[0-9]*' | grep -o '[0-9]*$' | sort -n | tail -n 1)
if [ "$DEPTH" -gt "$K" ]; then ROLLED=-; fi
# The arbiter's evidence is its SwitchedToAFork line. The first one since the
# join leaves the held chain, so its old tip is DEPTH above the common block.
ARB_ROLLED=$(tail -n +"$ARB_FROM" "$LD_LOGS/cardano-arbiter.log" \
    | jq -rR 'fromjson? | select(.ns == "ChainDB.AddBlockEvent.SwitchedToAFork")
        | .data.oldSuffixSelectView.blockNo' | head -n 1)
if [ -n "$ARB_ROLLED" ]; then ARB_ROLLED=$((ARB_ROLLED - H0)); fi
if [ "$DEPTH" -gt "$K" ]; then ARB_ROLLED=-; fi
ARB_REFUSALS=$(tail -n +"$ARB_FROM" "$LD_LOGS/cardano-arbiter.log" | grep -c ForkTooDeep)
cp "$LD_LOGS"/dugite-relay.log "$LD_LOGS"/dugite-bp.log "$LD_LOGS"/cardano-bp.log \
    "$LD_LOGS"/cardano-arbiter.log "$EVID/"

rc=$KD_RC
for name in dugite-relay cardano-arbiter; do
    if [ "$name" = dugite-relay ]; then
        line=$(fork_depth_verdict "$DEPTH" "$K" "$RELAY_STATE" "$ROLLED" $((R1 - R0)))
    else
        line=$(fork_depth_verdict "$DEPTH" "$K" "$ARB_STATE" "$ARB_ROLLED" "$ARB_REFUSALS")
    fi
    one=$?
    say "$name: $line"
    if [ "$one" = 1 ]; then rc=1; elif [ "$one" != 0 ] && [ "$rc" = 0 ]; then rc=3; fi
done
if grep -q 'panicked at' "$LD_LOGS/dugite-relay.log" "$LD_LOGS/dugite-bp.log"; then
    say "FAIL: a dugite node panicked"
    rc=1
fi
say "dugite-relay rollback_count=${ROLLED:-none} too-deep refusals=$((R1 - R0)); cardano-arbiter ForkTooDeep lines=$ARB_REFUSALS; exit $rc"
exit "$rc"
