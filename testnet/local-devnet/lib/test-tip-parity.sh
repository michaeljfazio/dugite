#!/usr/bin/env bash
# Self-test for lib/tip-parity.sh.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
. "$SCRIPT_DIR/tip-parity.sh"

FAIL=0
# expect <label> <want: agree|differ> <tips_agree arguments>
expect() {
    local label="$1" want="$2" got
    shift 2
    if tips_agree "$@"; then got=agree; else got=differ; fi
    if [ "$got" = "$want" ]; then echo "ok:   $label"; else echo "FAIL: $label -> $got"; FAIL=1; fi
}

expect "one block" agree 0 0 7:aa 7:aa 7:aa
expect "other heights" differ 0 0 7:aa 6:bb 7:aa
expect "a tip not read" differ 0 0 7:aa "" 7:aa
expect "one height, two blocks, heights only" agree 0 0 7:aa 7:bb 7:aa
expect "one height, two blocks" differ 0 1 7:aa 7:bb 7:aa
expect "below the minimum" differ 5 1 0:aa 0:aa 0:aa
expect "at the minimum" agree 5 1 5:aa 5:aa 5:aa

[ "$FAIL" = 0 ] || { echo "SELF-TEST FAILED"; exit 1; }
echo "ALL PASS"
