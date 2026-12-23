#!/usr/bin/env bash
# Self-test of lib/kes-window.sh. Needs no node.
set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")" || exit 2
. ./kes-window.sh
TMP=$(mktemp -d); trap 'rm -rf "$TMP"' EXIT
FAIL=0
check() { if [ "$2" = "$3" ]; then echo "ok:   $1"; else echo "FAIL: $1: got '$2', want '$3'"; FAIL=1; fi; }

K=$(printf 'c7%.0s' $(seq 1 32)); S=$(printf 'e4%.0s' $(seq 1 64))
cert() { printf '{"type":"NodeOperationalCertificate","cborHex":"82845820%s%s5840%s5820%s"}' "$K" "$1" "$S" "$K" > "$TMP/c"; opcert_kes_period "$TMP/c"; }
check "period 0"                              "$(cert 0000)"       "0"
check "counter 1, period 8"                   "$(cert 0108)"       "8"
check "counter 24, period 300 (longer heads)" "$(cert 181819012c)" "300"
echo '{}' > "$TMP/none"
check "a file without a certificate is not read as 0" "$(opcert_kes_period "$TMP/none" || echo refused)" "refused"
check "a missing file is refused"                     "$(opcert_kes_period "$TMP/nope" || echo refused)" "refused"

check "period 0, 120 slots, 10 evolutions" "$(kes_expiry_slot 0 120 10)" "1200"
check "period 8, 120 slots, 10 evolutions" "$(kes_expiry_slot 8 120 10)" "2160"
check "an unread value is refused"         "$(kes_expiry_slot '' 120 10 || echo refused)" "refused"
check "a jq null is refused"               "$(kes_expiry_slot 0 null 10 || echo refused)" "refused"

# The producer forged up to the last slot before the expiry, then only checked.
L="$TMP/bp.log"
{
    echo "t  INFO forge: TraceForgedBlock slot=1201 block_no=1 before the mark"
    for s in 1153 1178 1182 1199; do
        echo "t  INFO forge: TraceStartLeadershipCheck current_slot=$s pool_id=1200"
        echo "t  INFO forge: TraceForgedBlock slot=$s block_no=5000 block_hash=ab txs=0"
    done
    for s in 1200 1201 1202; do echo "t  INFO forge: TraceStartLeadershipCheck current_slot=$s pool_id=19"; done
} > "$L"
check "blocks before the expiry are not counted"  "$(events_from_slot "$L" 1 TraceForgedBlock slot 1200)" "0"
check "leadership checks from the expiry on"      "$(events_from_slot "$L" 1 TraceStartLeadershipCheck current_slot 1200)" "3"
echo "t  INFO forge: TraceForgedBlock slot=1200 block_no=9 block_hash=cd txs=0" >> "$L"
check "RED: a block in the expiry slot is counted" "$(events_from_slot "$L" 1 TraceForgedBlock slot 1200)" "1"
check "a missing log is no zero"                  "$(events_from_slot "$TMP/nope" 0 TraceForgedBlock slot 1 || echo refused)" "refused"

# What became of the blocks with a wrong certificate counter.
h() { printf "$1%.0s" $(seq 1 32); }
{
    echo "t  INFO forge: TraceForgedBlock slot=9 block_no=1 block_hash=$(h 00) txs=0"
    for x in 01 02 03 04 05 06; do echo "t  INFO forge: TraceForgedBlock slot=1$x block_no=7 block_hash=$(h $x) txs=0"; done
    echo "t  INFO forge: TraceAdoptedBlock block_no=7 slot=101 block_hash=$(h 01) txs=0"
    echo "t ERROR forge: TraceForgedInvalidBlock: forged block refused — NOT announced: Operational cert counter over-incremented: got 2, last seen 0 (max increment is 1) slot=102 block_no=7 block_hash=$(h 02)"
    echo "t  WARN forge: TraceForgedInvalidBlock: evicted bad txs from mempool slot=102 block_hash=$(h 02) count=1"
    echo "t ERROR forge: TraceForgedInvalidBlock: forged block refused — NOT announced: KES signature slot=103 block_no=7 block_hash=$(h 03)"
    echo "t ERROR forge: TraceForgedInvalidBlock: forged block refused — NOT announced: CounterOverIncrementedOCERT slot=106 block_no=7 block_hash=$(h 06)"
    echo "t ERROR forge: TraceDidntAdoptBlock: forged block stored as fork, not selected slot=104 block_no=7 block_hash=$(h 04)"
} > "$TMP/own.log"
check "one verdict for each forged block after the mark" \
    "$(own_block_verdicts "$TMP/own.log" 1 | awk '{printf "%s:%s ", $1, $3}')" \
    "101:adopted 102:counter 103:invalid 104:not-adopted 105:none 106:counter "
check "a missing log gives no verdicts" "$(own_block_verdicts "$TMP/nope" 0 || echo refused)" "refused"

{
    echo '{"ns":"ChainDB.AddBlockEvent.AddedToCurrentChain","data":{"newtip":"'"$(h 0a)"'@5"}}'
    echo '{"ns":"ChainDB.AddBlockEvent.AddedToCurrentChain","data":{"newtip":"'"$(h 0b)"'@6"},"sev":"Notice"}'
    echo '{"ns":"ChainSync.Client.Exception","data":{"newtip":"'"$(h 0c)"'@7"}}'
    echo '{"ns":"ChainDB.AddBlockEvent.SwitchedToAFork","data":{"newtip":"'"$(h 0d)"'@8","x":1}}'
} > "$TMP/cardano.log"
check "cardano-node's adopted tips after the mark" "$(cardano_adopted "$TMP/cardano.log" 1 | tr '\n' ' ')" "$(h 0b) $(h 0d) "

OWN="$(printf 'aa\nbb')"
check "a tip of its own making"     "$(tip_verdict "$OWN" "bb 9" "cc 8" "cc 8")" "own"
check "the network's tip"           "$(tip_verdict "$OWN" "cc 8" "cc 8" "dd 9")" "same"
check "one block behind"            "$(tip_verdict "$OWN" "ee 7" "cc 8" "cc 8")" "near"
check "three blocks behind"         "$(tip_verdict "$OWN" "ee 5" "cc 8" "cc 8")" "away"
check "three blocks ahead"          "$(tip_verdict "$OWN" "ee 11" "cc 8" "cc 8")" "away"
check "no answer is not agreement"  "$(tip_verdict "$OWN" " " " " " ")" "unread"
check "no own block yet"            "$(tip_verdict "" "cc 8" "cc 8" "cc 8")" "same"

[ "$FAIL" = 0 ] && echo "ALL PASS" || echo "FAILURES present"
exit "$FAIL"
