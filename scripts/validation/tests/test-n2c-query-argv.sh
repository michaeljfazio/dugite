#!/usr/bin/env bash
# Self-test for ../n2c-compat-test.sh: cardano-cli must know every command that
# build_query_cmd makes. No node: a command that cardano-cli parses fails at the
# missing socket, or at a file it cannot read, and never with an option error.
#
# Usage: test-n2c-query-argv.sh [script]   (CARDANO_CLI_BIN, else cardano-cli on PATH)
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPT="${1:-$HERE/../n2c-compat-test.sh}"
CLI="${CARDANO_CLI_BIN:-$(command -v cardano-cli || true)}"
[ -x "$CLI" ] || { echo "no cardano-cli: set CARDANO_CLI_BIN" >&2; exit 2; }

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
awk '/^QUERY_NAMES=\(/,/^\)/; /^build_query_cmd\(\)/,/^}/' "$SCRIPT" > "$TMP/functions"
. "$TMP/functions"

# A value for every parameter, so that no query is skipped.
ZEROS56=$(printf '00%.0s' {1..28})
: > "$TMP/empty"
TESTNET_ARG=(--testnet-magic 42)
POOL_ID="$ZEROS56"
TX_IN="$ZEROS56$(printf '00%.0s' {1..4})#0"
ADDRESS=addr_test1vzpwq95z3xyum8vqndgdd9mdnmafh3djcxnc6jemlgdmswcve6tkw
"$CLI" conway stake-address key-gen --verification-key-file "$TMP/vkey" --signing-key-file "$TMP/skey"
"$CLI" conway stake-address build --testnet-magic 42 \
    --stake-verification-key-file "$TMP/vkey" --out-file "$TMP/stake.addr"
STAKE_ADDR=$(cat "$TMP/stake.addr")
OPCERT="$TMP/empty" VRF_SKEY="$TMP/empty" POOL_VRF_VKEY="$TMP/empty" GENESIS_FILE="$TMP/empty"

FAIL=0
for name in "${QUERY_NAMES[@]}"; do
    argv=()
    while IFS= read -r line; do argv+=("$line"); done < <(build_query_cmd "$name")
    rc=0
    out=$(CARDANO_NODE_SOCKET_PATH="$TMP/no-node" "$CLI" "${argv[@]}" 2>&1) || rc=$?
    if [ "$rc" -ne 0 ] && ! grep -q '^Usage:' <<< "$out" \
       && grep -qE 'Network.Socket.connect|^Command failed: query ' <<< "$out"; then
        echo "ok:   $name"
    else
        echo "FAIL: $name: ${argv[*]}: $(head -1 <<< "$out")"
        FAIL=1
    fi
done
exit "$FAIL"
