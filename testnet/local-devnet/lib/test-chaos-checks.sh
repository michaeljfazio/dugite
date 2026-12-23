#!/usr/bin/env bash
# Self-test of lib/chaos-checks.sh, and of devnet_node_pids with a caffeinate beside the node.
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
. "$SCRIPT_DIR/chaos-checks.sh"
. "$SCRIPT_DIR/procs.sh"

FAIL=0
# expect <label> <want: yes|no> <command...>
expect() {
    local label="$1" want="$2" got
    shift 2
    if "$@"; then got=yes; else got=no; fi
    if [ "$got" = "$want" ]; then echo "ok:   $label"; else echo "FAIL: $label -> $got"; FAIL=1; fi
}

NODE="  100     1 /x/dugite-node run --config /x/config/dugite-bp.config.json"
expect "started by caffeinate" yes held_by_caffeinate 100 "$NODE
  101   100 caffeinate -dimsu /x/dugite-node run --config /x/config/dugite-bp.config.json"
expect "caffeinate by its path" yes held_by_caffeinate 100 "$NODE
  101   100 /usr/bin/caffeinate -dimsu /x/dugite-node run"
expect "caffeinate -w" yes held_by_caffeinate 100 "$NODE
  205     7 caffeinate -dimsu -w 100"
expect "no caffeinate" no held_by_caffeinate 100 "$NODE"
expect "another node's caffeinate" no held_by_caffeinate 100 "$NODE
  200     1 /y/dugite-node run
  201   200 caffeinate -dimsu /y/dugite-node run
  205     7 caffeinate -dimsu -w 1000"
expect "the caffeinate of a killed node" no held_by_caffeinate 100 "$NODE
   91     1 caffeinate -dimsu /x/dugite-node run --config /x/config/dugite-bp.config.json"
expect "a child that only mentions it" no held_by_caffeinate 100 "$NODE
  101   100 grep caffeinate"

expect "a new block" yes tip_advanced 636 636 637
expect "the same tip" no tip_advanced 1901 1901 1901
expect "a block of before the kill, read back from disk" no tip_advanced 636 637 637
expect "past the one read back" yes tip_advanced 636 637 638
expect "back below the old tip" no tip_advanced 636 630 635
expect "tip before the kill not read" no tip_advanced "" 3 4
expect "tip after the restart not read" no tip_advanced 3 "" 4
expect "tip not read" no tip_advanced 3 3 "?"

# devnet_node_pids names the node, never the caffeinate whose command line repeats the node's.
LD_ROOT="/nonexistent/chaos-checks-$$"
( exec -a "caffeinate -dimsu /x/dugite-node run --config $LD_ROOT/config/dugite-bp.config.json" sleep 30 ) &
WRAPPER=$!
( exec -a "/x/dugite-node run --config $LD_ROOT/config/dugite-bp.config.json" sleep 30 ) &
STAND_IN=$!
trap 'kill $WRAPPER $STAND_IN 2>/dev/null' EXIT
sleep 1
expect "the node beside its caffeinate" yes test "$(devnet_node_pids dugite-bp)" = "$STAND_IN"
kill "$STAND_IN"; wait "$STAND_IN" 2>/dev/null
expect "a caffeinate alone is no node" no devnet_node_pids dugite-bp

[ "$FAIL" = 0 ] || { echo "SELF-TEST FAILED"; exit 1; }
echo "ALL PASS"
