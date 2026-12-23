# shellcheck shell=bash
# The agreement rule of wait-tip-parity.sh. Self-test: lib/test-tip-parity.sh.

# tips_agree <min-block> <same-hash 0|1> <tip> <tip> <tip> — each tip is
# "<block>:<hash>", or empty when it could not be read. Returns 0 only when all
# three were read, are at one block of at least <min-block> and, with <same-hash>
# 1, are the same block.
tips_agree() {
    local min="$1" same="$2" a="$3" b="$4" c="$5" block
    [ -n "$a" ] && [ -n "$b" ] && [ -n "$c" ] || return 1
    block="${a%%:*}"
    [ "${b%%:*}" = "$block" ] && [ "${c%%:*}" = "$block" ] || return 1
    [ "$block" -ge "$min" ] || return 1
    [ "$same" = 0 ] || { [ "$a" = "$b" ] && [ "$a" = "$c" ]; }
}
