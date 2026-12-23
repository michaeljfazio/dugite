#!/usr/bin/env bash
# Self test of lib/fork-depth.sh.
set -uo pipefail
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/fork-depth.sh"

failures=0
check() { # <want-exit> <depth> <k> <tip> <rolled> <refusals>
    local want="$1" got out
    shift
    out=$(fork_depth_verdict "$@")
    got=$?
    if [ "$got" = "$want" ]; then
        echo "ok   $* -> $got"
    else
        echo "FAIL $* -> $got, want $want: $out"
        failures=$((failures + 1))
    fi
}

check 0 40 40 switched 40 0
check 0 40 40 switched - 0
check 1 40 40 switched 39 0
check 3 40 40 switched "" 0
check 1 40 40 switched 41 0
check 1 40 40 held - 1
check 1 40 40 other - 0
check 0 41 40 held - 1
check 1 41 40 switched 41 0
check 1 41 40 other - 1
check 3 41 40 held - 0

[ "$failures" = 0 ] || exit 1
echo "ALL PASS"
