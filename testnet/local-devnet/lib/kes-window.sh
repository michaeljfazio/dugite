#!/usr/bin/env bash
# The slot a KES key expires at, what a producer did from a slot on, and what
# became of the blocks it made.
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

# own_block_verdicts <dugite log> <mark>: one line "<slot> <hash> <verdict>" for
# each block forged after line <mark>. adopted: the node took it into its own
# chain. counter: refused as invalid for its certificate counter. invalid:
# refused for another reason. not-adopted: stored, not selected. none: no word.
own_block_verdicts() {
    [ -f "$1" ] || return 1
    sed -n "$(($2 + 1)),\$p" "$1" | awk '
        function field(name,   i) {
            for (i = 1; i <= NF; i++)
                if (index($i, name "=") == 1) return substr($i, length(name) + 2)
            return ""
        }
        /TraceForgedBlock / { h = field("block_hash"); order[++n] = h; slot[h] = field("slot"); next }
        /TraceAdoptedBlock / { said[field("block_hash")] = "adopted"; next }
        /TraceForgedInvalidBlock/ {
            h = field("block_hash")
            if (said[h] != "adopted" && said[h] != "counter") said[h] = (tolower($0) ~ /counter ?over-?increment/) ? "counter" : "invalid"
            next
        }
        /TraceDidntAdoptBlock/ { h = field("block_hash"); if (!(h in said)) said[h] = "not-adopted" }
        END { for (i = 1; i <= n; i++) { h = order[i]; print slot[h], h, (h in said ? said[h] : "none") } }'
}

# cardano_adopted <cardano-node log> <mark>: the hashes that became its tip after
# line <mark>, one per line, from its own trace and not from polling the tip.
cardano_adopted() {
    [ -f "$1" ] || return 1
    sed -n "$(($2 + 1)),\$p" "$1" \
        | sed -nE '/"ns":"ChainDB\.AddBlockEvent\.(AddedToCurrentChain|SwitchedToAFork)"/s/.*"newtip":"([0-9a-f]{64})@[0-9]+".*/\1/p'
}

# tip_verdict <own hashes, one per line> <dugite "hash block"> <network before> <network after>
#   own: dugite's tip is a block it made itself. unread: a tip is missing.
#   same: the network's tip of just before or after. near: within 2 blocks of it,
#   which a block on its way explains. away: farther.
tip_verdict() {
    local d_hash="${2%% *}" d_no="${2##* }" b_no="${3##* }" a_no="${4##* }" v
    if [ -n "$d_hash" ] && grep -qFx -- "$d_hash" <<<"$1"; then echo own; return; fi
    for v in "$d_no" "$b_no" "$a_no"; do case "$v" in ''|*[!0-9]*) echo unread; return ;; esac; done
    if [ "$2" = "$3" ] || [ "$2" = "$4" ]; then echo same
    elif [ "$d_no" -ge $((b_no - 2)) ] && [ "$d_no" -le $((a_no + 2)) ]; then echo near
    else echo away; fi
}
