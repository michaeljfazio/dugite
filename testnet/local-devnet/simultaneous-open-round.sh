#!/usr/bin/env bash
# simultaneous-open-round.sh — one TCP connection opened by dugite and
# cardano-node 11.2.4 at the same time. macOS only, no root, no packet filter.
#
#   dugite (pool1, the only producer) and cardano-node (a follower) each name
#   the other as their only peer, and each dials from its own listen port.
#   tools/hold_syns.py holds both ports, so neither node's listener ever gets a
#   SYN: the two dials can only meet each other. A connection between the two
#   ports is then a simultaneous open by construction, not by luck, and the
#   holder proves at the end that it held the ports throughout.
#
# Pass: both nodes complete the handshake on that connection with the same
# version and in both directions, the connection lasts, and cardano-node adopts
# dugite's blocks over it.
#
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
. "$SCRIPT_DIR/lib/simultaneous-open.sh"

D_PORT=3111 C_PORT=3112 D_METRICS=13111 C_PROM=13112 C_EKG=13113
D_SOCK="$LD_SOCK_DIR/so-d.sock"
C_SOCK="$LD_SOCK_DIR/so-c.sock"
LAST_SECONDS=60 # how long the connection must last once blocks flow
EVID="$LD_ROOT/evidence-archive/simultaneous-open/$(date -u +%Y%m%dT%H%M%SZ)"
mkdir -p "$EVID" || exit 3

say() { echo "[$(date -u +%H:%M:%SZ)] $*" | tee -a "$EVID/round.log"; }
nothing_measured() { say "INCONCLUSIVE: $*"; exit 3; }

[ "$(uname)" = Darwin ] || nothing_measured "the ports can only be held on macOS"
( check_prereqs && require_pinned_11_2_4 ) || nothing_measured "a binary is missing or is not the pinned one"
busy=$(own_ports_free $D_PORT $C_PORT $D_METRICS $C_PROM $C_EKG) || nothing_measured "port $busy is in use"

say "evidence in $EVID, $("$DUGITE_BIN" --version 2>/dev/null | head -n 1)"
LD_GENESIS_DELAY=60 ./setup.sh >"$EVID/setup.log" 2>&1 \
    || nothing_measured "setup.sh failed, see $EVID/setup.log"

OWN_DIR="$LD_STATE/simultaneous-open"
mkdir -p "$OWN_DIR" || nothing_measured "no $OWN_DIR"
trap own_stop_all EXIT
caffeinate -dimsu -w $$ &

own_topology "$OWN_DIR/d.topology.json" $C_PORT
own_topology "$OWN_DIR/c.topology.json" $D_PORT
jq --argjson prom $C_PROM --argjson ekg $C_EKG \
    '.hasPrometheus = ["127.0.0.1", $prom] | .hasEKG = $ekg' \
    "$LD_CONFIG/cardano-bp.config.json" >"$OWN_DIR/c.config.json" \
    || nothing_measured "no configuration for cardano-node"

# ── hold the ports, then start the nodes ─────────────────────────────────
own_start holder "$EVID/hold.log" python3 "$LD_ROOT/tools/hold_syns.py" $D_PORT $C_PORT
for _ in $(seq 60); do grep -q ' HOLDING ' "$EVID/hold.log" && break; sleep 1; done
grep -q ' HOLDING ' "$EVID/hold.log" || nothing_measured "the ports are not held, see $EVID/hold.log"

own_start cardano "$EVID/cardano.log" cardano-node run \
    --config "$OWN_DIR/c.config.json" --topology "$OWN_DIR/c.topology.json" \
    --database-path "$OWN_DIR/c.db" --socket-path "$C_SOCK" \
    --host-addr 0.0.0.0 --port $C_PORT
own_start dugite "$EVID/dugite.log" "$DUGITE_BIN" run \
    --config "$LD_CONFIG/dugite-bp.config.json" --topology "$OWN_DIR/d.topology.json" \
    --database-path "$OWN_DIR/d.db" --socket-path "$D_SOCK" \
    --host-addr 0.0.0.0 --port $D_PORT --metrics-port $D_METRICS \
    --shelley-kes-key "$LD_KEYS/pool1/kes.skey" \
    --shelley-vrf-key "$LD_KEYS/pool1/vrf.skey" \
    --shelley-operational-certificate "$LD_KEYS/pool1/opcert.cert"

# ── the hit ──────────────────────────────────────────────────────────────
# Both nodes dial again when a dial times out, so the dials overlap sooner or later.
for _ in $(seq 300); do
    hold_pair_seen "$EVID/hold.log" $D_PORT $C_PORT && break
    for name in holder dugite cardano; do
        own_alive $name || nothing_measured "$name ended early, see $EVID"
    done
    sleep 1
done
if hold_pair_seen "$EVID/hold.log" $D_PORT $C_PORT; then say "the two dials met"; fi

# ── blocks over the connection ───────────────────────────────────────────
BLOCKS="?"
for _ in $(seq 180); do
    d=$(own_tip "$D_SOCK") c=$(own_tip "$C_SOCK")
    if [ -n "$c" ] && [ -n "$d" ]; then
        # Block numbers start at 0. Only equal hashes count.
        if [ "$c" = "$d" ]; then BLOCKS=$((${c%% *} + 1)); elif [ "$BLOCKS" = "?" ]; then BLOCKS=0; fi
        [ "$BLOCKS" -ge 5 ] && break
    fi
    sleep 1
done
say "dugite at '$d', cardano-node at '$c', blocks in common: $BLOCKS"
if [ "$BLOCKS" != "?" ] && [ "$BLOCKS" -ge 5 ]; then sleep $LAST_SECONDS; fi

# ── the end of the hold, while both nodes still run ──────────────────────
for name in dugite cardano; do
    own_alive $name || say "WARNING: $name is no longer running"
done
own_stop holder
plain_log "$EVID/dugite.log" >"$EVID/dugite.plain.log"
SEEN=no
if hold_pair_seen "$EVID/hold.log" $D_PORT $C_PORT; then SEEN=yes; fi
line=$(simultaneous_open_verdict \
    "$(hold_result "$EVID/hold.log")" "$SEEN" \
    "$(dugite_dials "$EVID/dugite.plain.log" $D_PORT $C_PORT)" \
    "$(dugite_agreed "$EVID/dugite.plain.log" $C_PORT)" \
    "$(cardano_agreed "$EVID/cardano.log" $C_PORT $D_PORT)" \
    "$(hold_pair_last "$EVID/hold.log" $D_PORT $C_PORT)" "$BLOCKS")
rc=$?
say "$line"
if grep -q 'panicked at' "$EVID/dugite.plain.log"; then
    say "FAIL: dugite panicked"
    rc=1
fi
exit "$rc"
