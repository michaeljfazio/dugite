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

[ "$FAIL" = 0 ] && echo "ALL PASS" || echo "FAILURES present"
exit "$FAIL"
