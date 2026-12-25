#!/usr/bin/env bash
# Self-test for lib/tx-load.sh: the verdict on canned files, the handling of its
# processes, and the whole script against a fake cardano-cli (no devnet).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# The sourced file returns early; shellcheck takes what follows for dead code.
# shellcheck disable=SC2317,SC2329
{ :; }
# shellcheck source=tx-load.sh
. "$SCRIPT_DIR/tx-load.sh"

D="$(mktemp -d)"
trap 'rm -rf "${D:?}"' EXIT
FAIL=0

# samples <count...> ; "NA" is a failed query
samples() {
    local t=0 c
    : > "$D/m.tsv"
    for c in "$@"; do
        if [ "$c" = NA ]; then printf '%s\tNA\tNA\n' "$t"; else printf '%s\t%s\t%s\n' "$t" "$c" "$((c * 200))"; fi >> "$D/m.tsv"
        t=$((t + 1))
    done
}
accepted() { # accepted <count>
    local i=0
    : > "$D/s.tsv"
    while [ "$i" -lt "$1" ]; do printf '%s\tok\t\n' "$i"; i=$((i + 1)); done >> "$D/s.tsv"
}

# expect <label> <want exit> <min> <text the report must hold>
expect() {
    local rc=0 out
    out="$(load_verdict "$D/m.tsv" "$D/s.tsv" "$3" "$SECS" "$RATE")" || rc=$?
    if [ "$rc" = "$2" ] && grep -qF -- "$4" <<<"$out"; then
        echo "ok:   $1"
    else
        echo "FAIL: $1: exit $rc (want $2), report: $out"
        FAIL=1
    fi
}

# windows of SECS seconds at RATE tx/s: 1.6 * SECS samples are needed
SECS=3 RATE=2
accepted 6
samples 8 12 30 2 40
expect "a loaded pool passes" 0 10 "pool txs: median 12, largest 40"
expect "bytes are reported" 0 10 "pool bytes: median 2400, largest 8000"
expect "median below the minimum fails" 1 13 "below the minimum 13"
expect "the reached rate is said" 0 10 "reached 2.0 accepted tx/s of 2 asked"
accepted 3
expect "half the rate is enough" 0 10 "PASS"
accepted 2
expect "less than half the rate is unmeasured" 3 10 "less than half the asked rate"
accepted 6
samples 0 0 1 0 300
expect "one full sample does not make a load" 1 10 "median pool size 0 is below"
samples 9 10 9 10 9 10
expect "an even count halves" 1 10 "median pool size 9.5 is below"
samples 20 20 20 20 20 NA NA
expect "a few failed queries are not zeros" 0 10 "5 read, 2 unreadable"
samples 20 20 20 20 NA NA NA
expect "too many failed queries are unmeasured" 3 10 "4 pool samples in 3s, at least 5"
samples 20
expect "one readable sample is unmeasured" 3 10 "UNMEASURED"
samples
expect "no samples are unmeasured" 3 10 "UNMEASURED"

samples 20 20 20 20 20
: > "$D/s.tsv"
expect "nothing submitted fails" 1 10 "no transaction was accepted"
for n in 7 3 6 2 5 4 1; do printf '%s\trefused\treason-%s\n' "$n" "$n"; done > "$D/s.tsv"
expect "only refusals fail" 1 10 "0 accepted, 7 refused"
expect "the first refusals by number" 1 10 "refusal 5: reason-5"
out="$(load_verdict "$D/m.tsv" "$D/s.tsv" 10 "$SECS" "$RATE" || true)"
if grep -qE 'reason-[67]' <<<"$out"; then echo "FAIL: more than five refusals shown"; FAIL=1; else echo "ok:   five refusals at most"; fi

# check <label> <command...>
check() {
    local label="$1"
    shift
    if "$@"; then echo "ok:   $label"; else echo "FAIL: $label"; FAIL=1; fi
}
gone() { # gone <pid>: ends within 5 s
    local i=0
    while kill -0 "$1" 2>/dev/null; do
        [ "$i" -lt 50 ] || return 1
        sleep 0.1
        i=$((i + 1))
    done
}

# started <pid>: until the job is the sleep it was started as. A signal that comes
# before, while the job is still a copy of this shell, can get lost.
started() {
    local i=0
    while case "$(ps -o comm= -p "$1")" in sleep | */sleep) false ;; esac; do
        [ "$i" -lt 600 ] || return 1
        sleep 0.1
        i=$((i + 1))
    done
}

PIDS="$D/pids"
mkdir -p "$PIDS"
MAIN_PID=$$
rc=0
start=$SECONDS
bounded 1 sleep 30 2>/dev/null || rc=$?
check "a call that does not answer ends with 124" test "$rc" = 124
check "after its time limit, not after the call" test $((SECONDS - start)) -lt 10
rc=0
bounded 5 false || rc=$?
check "a call's own exit status is kept" test "$rc" = 1
check "no pid stays recorded" test -z "$(ls "$PIDS")"

sleep 30 &
job=$!
sleep 30 >/dev/null 2>&1 &
call=$!
disown "$call" # as a call left by a job that was ended: recorded, not a job here
: > "$PIDS/$call"
check "the job to end runs" started "$job"
check "the call to end runs" started "$call"
load_cleanup
check "cleanup ends the own jobs" gone "$job"
check "cleanup ends the recorded calls" gone "$call"

# sampler_ends [deaf]: 0 if the sample loop ends with its parent, 1 if it goes on,
# 2 if that was not measured. It counts the loop's rounds, not seconds: a round that
# had begun may end, no further one may begin. "deaf" is a loop that never sees the end.
sampler_ends() {
    local parent loop n rc=2 i=0
    : > "$D/rounds"
    sleep 600 &
    parent=$!
    (
        MAIN_PID=$parent
        if [ "${1:-}" = deaf ]; then parent_alive() { :; }; fi
        sample_one() { :; }
        sleep() { echo >> "$D/rounds"; command sleep "$@"; }
        sample_loop
    ) &
    loop=$!
    while [ ! -s "$D/rounds" ] && [ "$i" -lt 600 ]; do sleep 0.1; i=$((i + 1)); done
    # KILL does not get lost, however early it comes; the wait reaps the parent
    kill -KILL "$parent"
    wait "$parent" 2>/dev/null || true
    n=$(wc -l < "$D/rounds")
    while [ "$n" -gt 0 ] && [ "$i" -lt 1200 ]; do
        kill -0 "$loop" 2>/dev/null || rc=0
        # counted after that, so also the rounds of a loop that has ended by now
        [ "$(wc -l < "$D/rounds")" -le $((n + 1)) ] || rc=1
        [ "$rc" = 2 ] || break
        sleep 0.1
        i=$((i + 1))
    done
    kill -KILL "$loop" 2>/dev/null || true
    wait "$loop" 2>/dev/null || true
    return "$rc"
}
check "the sample loop ends with its parent" sampler_ends
rc=0
sampler_ends deaf || rc=$?
check "a loop that outlives its parent is found" test "$rc" = 1

# The whole script against a fake cardano-cli: funding, splits, submits, verdict.
cat > "$D/cli" <<'EOF'
#!/bin/bash
# build-raw writes its arguments as the body; the fee log keeps the bodies priced
args="$*" out="" body="" prev=""
for a in "$@"; do
    case $prev in --out-file | --signing-key-file | --verification-key-file) [ "$prev" = --out-file ] && out=$a ;; --tx-body-file) body=$a ;; esac
    case $prev in --signing-key-file | --verification-key-file) case $args in *key-gen*) echo key > "$a" ;; esac ;; esac
    prev=$a
done
case $args in
    *" address build "*) echo "addr_$(basename "$(dirname "$out")")" > "$out" ;;
    *build-raw*) echo "$args" > "$out" ;;
    *calculate-min-fee*) cat "$body" >> "$FAKE/priced"; echo '{"fee": 170000}' ;;
    *" sign "*) if [ -e "$FAKE/slow" ]; then sleep 0.2; fi; cp "$body" "$out"; echo x >> "$FAKE/signs" ;;
    *" txid "*) echo abc ;;
    *" submit "*) if [ -e "$FAKE/stall" ]; then exec sleep 30; fi ;;
    *"query tx-mempool"*) echo '{"numberOfTxs": 25, "sizeInBytes": 5000}' ;;
    *"query utxo"*) echo '{"abc#0": {}}' ;;
esac
EOF
cat > "$D/run.sh" <<'EOF'
#!/bin/bash
set -euo pipefail
. "$1/tx-load.sh"
D=$2
shift 2
export FAKE=$D
ZOO_STATE=$D/state ZOO_KEYS=$D/state/keys LD_MAGIC=42
ZOO_PAY_ADDR_FILE=$D/pay.addr ZOO_PAY_SKEY=$D/pay.skey
zoo_largest_ada_only_utxo() { echo "ff#0 900000000000"; }
zoo_pparams_file() { echo '{}' > "$D/pp.json"; echo "$D/pp.json"; }
LOAD_CLI=$D/cli
load_main "$@"
EOF
chmod +x "$D/cli" "$D/run.sh"
echo addr_zoo > "$D/pay.addr"
python3 -c 'import socket,sys,os; os.chdir(sys.argv[1]); socket.socket(socket.AF_UNIX).bind("sock")' "$D"
run() { /bin/bash "$D/run.sh" "$SCRIPT_DIR" "$D" --socket "$D/sock" --out "$D/out" "$@"; }

rc=0
report="$(run --seconds 6 --rate 8 --outputs 30 2>"$D/err")" || rc=$?
check "the whole script passes against a fake node: $(printf '%s' "$report" | tail -n 1)" test "$rc" = 0
[ "$rc" = 0 ] || cat "$D/err"
check "spends are priced with the largest index" grep -qF 'abc#29 ' "$D/priced"
check "no spend is priced with index 0" test -z "$(grep -F -- '--tx-in abc#0 ' "$D/priced" || true)"
check "the split spends the load's own funds" grep -qF 'addr_load-funder+' "$D/out/batch-1/split.raw"
check "and not the zoo's" test -z "$(grep -F addr_zoo "$D/out/batch-1/split.raw" || true)"
check "the zoo key pays once, for the load's funder" grep -qF 'addr_load-funder+' "$D/out/fund.raw"
check "a finished run leaves no recorded call" test -z "$(ls "$D/out/pids")"
check "the parallel jobs signed every spend of the batch" test "$(ls "$D/out/batch-1" | grep -c '^[0-9]*\.signed$')" = 30

# Signals while the parallel jobs sign: no job of theirs may go on.
: > "$D/slow"
for sig in HUP KILL; do
    rm -rf "${D:?}/out" "${D:?}/signs"
    /bin/bash "$D/run.sh" "$SCRIPT_DIR" "$D" --socket "$D/sock" --out "$D/out" \
        --seconds 60 --rate 8 --outputs 200 >"$D/report" 2>&1 &
    main=$!
    i=0
    while [ ! -s "$D/signs" ] && [ "$i" -lt 300 ]; do sleep 0.1; i=$((i + 1)); done
    sleep 1
    kill "-$sig" "$main"
    wait "$main" 2>/dev/null || true
    sleep 2
    signed=$(wc -l < "$D/signs")
    sleep 2
    check "SIG$sig during signing stops the parallel jobs ($signed signed)" test "$(wc -l < "$D/signs")" = "$signed"
done
rm -f "${D:?}/slow"

: > "$D/stall" # the node stops answering submits
rm -rf "${D:?}/out"
rc=0
start=$SECONDS
LOAD_CLI_TIMEOUT=2 run --seconds 6 --rate 8 --outputs 30 >"$D/report" 2>&1 || rc=$?
check "a stalled node at setup is a setup failure" test "$rc" = 2
check "and it ends" test $((SECONDS - start)) -lt 60
rm -f "${D:?}/stall"

rm -rf "${D:?}/out"
/bin/bash "$D/run.sh" "$SCRIPT_DIR" "$D" --socket "$D/sock" --out "$D/out" \
    --seconds 60 --rate 8 --outputs 30 >"$D/report" 2>&1 &
main=$!
i=0
while [ ! -e "$D/out/started" ] && [ "$i" -lt 300 ]; do sleep 0.1; i=$((i + 1)); done
sleep 2
kill -HUP "$main"
rc=0
wait "$main" || rc=$?
check "SIGHUP ends the window as unmeasured (exit $rc)" test "$rc" = 3
lines=$(wc -l < "$D/out/mempool.tsv")
sleep 1.5
check "and the sampler with it" test "$(wc -l < "$D/out/mempool.tsv")" = "$lines"

rm -rf "${D:?}/out"
/bin/bash "$D/run.sh" "$SCRIPT_DIR" "$D" --socket "$D/sock" --out "$D/out" \
    --seconds 60 --rate 8 --outputs 30 >"$D/report" 2>&1 &
main=$!
i=0
while [ ! -e "$D/out/started" ] && [ "$i" -lt 300 ]; do sleep 0.1; i=$((i + 1)); done
sleep 2
kill -9 "$main"
wait "$main" 2>/dev/null || true
sleep 2
lines=$(wc -l < "$D/out/mempool.tsv")
sleep 1.5
check "after SIGKILL the sampler ends by itself" test "$(wc -l < "$D/out/mempool.tsv")" = "$lines"

if [ "$FAIL" = 0 ]; then echo "ALL PASS"; else echo "FAILED"; exit 1; fi
