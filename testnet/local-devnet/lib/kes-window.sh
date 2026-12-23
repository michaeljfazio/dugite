#!/usr/bin/env bash
# The slot a KES key expires at, and what a producer did from a slot on.
# Read by kes-round.sh; tested by test-kes-window.sh. Needs jq and python3.

# opcert_kes_period <opcert file>: the start period inside the certificate,
# CBOR [[kes vkey, counter, period, signature], cold vkey].
opcert_kes_period() {
    local hex
    hex=$(jq -er .cborHex "$1" 2>/dev/null) || return 1
    python3 -I - "$hex" <<'PY' 2>/dev/null
import sys
b = bytes.fromhex(sys.argv[1])
def uint(p):
    v = b[p]
    if v < 24:
        return v, p + 1
    n = {24: 1, 25: 2, 26: 4, 27: 8}[v]  # any other head is not an unsigned integer
    return int.from_bytes(b[p + 1:p + 1 + n], 'big'), p + 1 + n
assert b[:4] == bytes([0x82, 0x84, 0x58, 0x20])
_, p = uint(36)
print(uint(p)[0])
PY
}

# kes_expiry_slot <start period> <slotsPerKESPeriod> <maxKESEvolutions>: the
# first slot the key cannot sign, for a certificate that starts in that period.
kes_expiry_slot() {
    local v
    for v in "$1" "$2" "$3"; do case "$v" in ''|*[!0-9]*) return 1 ;; esac; done
    [ "$2" -gt 0 ] && [ "$3" -gt 0 ] || return 1
    echo $(( ($1 + $3) * $2 ))
}

# events_from_slot <log> <mark> <event> <field> <slot>: how many <event> lines
# after line <mark> carry <field>=N with N >= <slot>. The slot in the line
# decides, not when the line was counted.
events_from_slot() {
    [ -f "$1" ] || return 1
    awk -v m="$2" -v ev="$3" -v key="$4=" -v from="$5" '
        NR > m && index($0, ev) {
            for (i = 1; i <= NF; i++)
                if (index($i, key) == 1 && substr($i, length(key) + 1) + 0 >= from + 0) { c++; break }
        }
        END { print c + 0 }' "$1"
}
