#!/usr/bin/env bash
# gsm-alone-round.sh — a producer in Genesis mode that reaches no peer: the
# Genesis State Machine and the forging of dugite and of cardano-node 11.2.4.
#
#   dugite (pool1) and cardano-node (pool2) forge on one genesis, half of the
#   stake each. Neither knows of the other: each names one trustable local root,
#   at a port where nobody listens.
#   fresh    both start on an empty database and forge alone, until neither adopts
#            its blocks any more (the Limit on Eagerness holds the selection at k
#            blocks after the immutable tip), or grows past that point.
#   old-tip  both stop, get a caught-up marker, and start again when their tips
#            are older than the 20 minutes after which the marker does not count.
#
# Pass: in both situations dugite does what cardano-node does: the same states in
# the same order, the same block at which the tip stops, the marker removed or
# kept, and blocks forged or not. The expectation is cardano-node, not a table.
#
# About 35 minutes, 21 of them waiting for the tips to get old.
# setup.sh runs first: it wipes this worktree's devnet and wants its default
# ports free. The round itself uses its own ports.
# Signals only processes this run started, with SIGTERM.
# Exit: 0 pass, 1 fail, 3 not measured.
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR" || exit 3
. "$SCRIPT_DIR/lib/oracle-11.2.4.sh"
. "$SCRIPT_DIR/lib/common.sh"
. "$SCRIPT_DIR/lib/own-nodes.sh"
. "$SCRIPT_DIR/lib/gsm-check.sh"
. "$SCRIPT_DIR/lib/gsm-alone.sh"

D_PORT=3121 C_PORT=3122 NOBODY=3123 D_METRICS=13121 C_PROM=13122 C_EKG=13123
D_SOCK="$LD_SOCK_DIR/ga-d.sock"
C_SOCK="$LD_SOCK_DIR/ga-c.sock"
MAX_CAUGHT_UP_AGE=1200 # ouroboros-consensus 5.5.0.0 Node.hs L1142; dugite the same
NOT_ADOPTED_MIN=5      # refused blocks that show that a tip has stopped
EVID="$LD_ROOT/evidence-archive/gsm-alone/$(date -u +%Y%m%dT%H%M%SZ)"
mkdir -p "$EVID" || exit 3

say() { echo "[$(date -u +%H:%M:%SZ)] $*" | tee -a "$EVID/round.log"; }
nothing_measured() { say "INCONCLUSIVE: $*"; exit 3; }

( check_prereqs && require_pinned_11_2_4 ) || nothing_measured "a binary is missing or is not the pinned one"
busy=$(own_ports_free $D_PORT $C_PORT $NOBODY $D_METRICS $C_PROM $C_EKG) || nothing_measured "port $busy is in use"
K=$(jq -r .securityParam config/spec/shelley-spec.json)

say "k=$K, evidence in $EVID, $("$DUGITE_BIN" --version 2>/dev/null | head -n 1)"
LD_TWO_FORGERS=1 LD_POOL2_STAKE_PCT=50 ./setup.sh >"$EVID/setup.log" 2>&1 \
    || nothing_measured "setup.sh failed, see $EVID/setup.log"

OWN_DIR="$LD_STATE/gsm-alone"
mkdir -p "$OWN_DIR" || nothing_measured "no $OWN_DIR"
trap own_stop_all EXIT
if [ "$(uname)" = Darwin ]; then caffeinate -dimsu -w $$ & fi

own_topology "$OWN_DIR/alone.topology.json" $NOBODY
jq '.PeerSharing = false' "$LD_CONFIG/dugite-bp.config.json" >"$OWN_DIR/d.config.json" \
    && jq --argjson prom $C_PROM --argjson ekg $C_EKG \
        '.PeerSharing = false | .ConsensusMode = "GenesisMode"
         | .hasPrometheus = ["127.0.0.1", $prom] | .hasEKG = $ekg' \
        "$LD_CONFIG/cardano-bp.config.json" >"$OWN_DIR/c.config.json" \
    || nothing_measured "no configurations"

start_both() { # <situation>
    own_start dugite "$EVID/dugite.$1.log" "$DUGITE_BIN" run \
        --config "$OWN_DIR/d.config.json" --topology "$OWN_DIR/alone.topology.json" \
        --database-path "$OWN_DIR/d.db" --socket-path "$D_SOCK" \
        --host-addr 127.0.0.1 --port $D_PORT --metrics-port $D_METRICS \
        --consensus-mode genesis \
        --shelley-kes-key "$LD_KEYS/pool1/kes.skey" \
        --shelley-vrf-key "$LD_KEYS/pool1/vrf.skey" \
        --shelley-operational-certificate "$LD_KEYS/pool1/opcert.cert"
    own_start cardano "$EVID/cardano.$1.log" cardano-node run \
        --config "$OWN_DIR/c.config.json" --topology "$OWN_DIR/alone.topology.json" \
        --database-path "$OWN_DIR/c.db" --socket-path "$C_SOCK" \
        --host-addr 127.0.0.1 --port $C_PORT \
        --shelley-kes-key "$LD_KEYS/pool2/kes.skey" \
        --shelley-vrf-key "$LD_KEYS/pool2/vrf.skey" \
        --shelley-operational-certificate "$LD_KEYS/pool2/opcert.cert"
    ( wait_for_socket "$D_SOCK" 300 && wait_for_socket "$C_SOCK" 300 ) \
        || nothing_measured "$1: a node did not come up, see $EVID"
}

count() { # <dugite|cardano> <situation> <event>
    plain_log "$EVID/$1.$2.log" >"$EVID/$1.$2.plain.log"
    forge_count "$1" "$EVID/$1.$2.plain.log" "$3"
}
states() { # <dugite|cardano> <situation> — "states=<list> now=<state>"
    local list now
    plain_log "$EVID/$1.$2.log" >"$EVID/$1.$2.plain.log"
    if [ "$1" = dugite ]; then
        list=$(gsm_dugite_states <"$EVID/$1.$2.plain.log")
        now=$(curl -s --max-time 5 "http://127.0.0.1:$D_METRICS/metrics" | gsm_read_dugite_metrics)
    else
        list=$(gsm_cardano_states <"$EVID/$1.$2.plain.log")
        now=$(curl -s --max-time 5 "http://127.0.0.1:$C_PROM/metrics" | gsm_read_cardano_metrics)
        # The exported name of this metric is not confirmed, see lib/gsm-check.sh.
        [ -n "$now" ] || now=$(gsm_read_cardano_log <"$EVID/$1.$2.plain.log")
    fi
    echo "states=${list:-?} now=${now:-?}"
}
sock_of() { if [ "$1" = dugite ]; then echo "$D_SOCK"; else echo "$C_SOCK"; fi; }

rc=0
judge() { # <situation> <dugite> <cardano>
    local line one
    line=$(gsm_alone_verdict "$@")
    one=$?
    say "$line"
    if [ "$one" = 1 ]; then rc=1; elif [ "$one" != 0 ] && [ "$rc" = 0 ]; then rc=3; fi
}

# ── fresh ────────────────────────────────────────────────────────────────
start_both fresh
say "fresh: both nodes run"
# settled <node> <tip> — "<block>" once the tip stopped there, "growing" once it is
# well past the bound, nothing before that.
settled() {
    [[ "$2" =~ ^[0-9]+\  ]] || return 0
    if [ "${2%% *}" -ge $((K + 20)) ]; then
        echo growing
    elif [ "$(count "$1" fresh DidntAdoptBlock)" -ge $NOT_ADOPTED_MIN ]; then
        echo "${2%% *}"
    fi
}
end=$((SECONDS + 900)) D_TIP="" C_TIP="" D_END="" C_END=""
while [ "$SECONDS" -lt "$end" ]; do
    D_TIP=$(own_tip "$D_SOCK") C_TIP=$(own_tip "$C_SOCK")
    D_END=$(settled dugite "$D_TIP") C_END=$(settled cardano "$C_TIP")
    [ -n "$D_END" ] && [ -n "$C_END" ] && break
    sleep 5
done
# A tip that stopped is still the same 30 s later. dugite looks at its GSM every 10 s.
sleep 30
D_LATER=$(own_tip "$D_SOCK") C_LATER=$(own_tip "$C_SOCK")
[ "$D_END" = growing ] || [ "$D_LATER" = "$D_TIP" ] || D_END=""
[ "$C_END" = growing ] || [ "$C_LATER" = "$C_TIP" ] || C_END=""
# Without a settled cardano-node there is nothing to compare with. A dugite that
# answered at the start and did not settle in the same time is a difference.
[ -n "$D_END" ] || D_END=unsettled
say "fresh: dugite forged $(count dugite fresh ForgedBlock), refused $(count dugite fresh DidntAdoptBlock), tip '$D_LATER'"
say "fresh: cardano-node forged $(count cardano fresh ForgedBlock), refused $(count cardano fresh DidntAdoptBlock), tip '$C_LATER'"
judge fresh "$(states dugite fresh) tip=$D_END" "$(states cardano fresh) tip=${C_END:-?}"

# ── old-tip ──────────────────────────────────────────────────────────────
for name in dugite cardano; do own_stop $name || nothing_measured "$name did not stop"; done
[ -d "$OWN_DIR/d.db" ] && [ -d "$OWN_DIR/c.db" ] || nothing_measured "a database is missing"
D_MARK="$OWN_DIR/d.db/caught_up.marker"
C_MARK="$OWN_DIR/c.db/gsm/CaughtUpMarker" # Node/GSM.hs markerFile, below ChainDB's gsm/
mkdir -p "$OWN_DIR/c.db/gsm"
touch "$D_MARK" "$C_MARK" || nothing_measured "no markers"
D_BEFORE=$D_LATER C_BEFORE=$C_LATER
wait_s=$((MAX_CAUGHT_UP_AGE + 60))
say "old-tip: both stopped with a marker; waiting $wait_s s for the tips to get old"
sleep $wait_s

start_both old-tip
# Enough leader slots that a node that forges is seen to: with half of the stake a
# node leads in about 3 of 10 slots.
sleep 90
old_tip_line() { # <dugite|cardano> <marker> <tip before>
    local marker=removed tip=kept now
    now=$(own_tip "$(sock_of "$1")")
    [ -e "$2" ] && marker=kept
    if [ -z "$now" ] || [ -z "$3" ]; then tip="?"; elif [ "$now" != "$3" ]; then tip=moved; fi
    # cardano-node traces NoLedgerView in every slot, dugite once per episode.
    local blind=yes
    [ "$(count "$1" old-tip NoLedgerView)" -ge 1 ] && blind=no
    echo "$(states "$1" old-tip) marker=$marker forged=$(yes_no "$(count "$1" old-tip ForgedBlock)") ledger-view=$blind tip=$tip"
}
judge old-tip "$(old_tip_line dugite "$D_MARK" "$D_BEFORE")" "$(old_tip_line cardano "$C_MARK" "$C_BEFORE")"

if grep -q 'panicked at' "$EVID"/dugite.*.plain.log; then
    say "FAIL: dugite panicked"
    rc=1
fi
say "exit $rc"
exit "$rc"
