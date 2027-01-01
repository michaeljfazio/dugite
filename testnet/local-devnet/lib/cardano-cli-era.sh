#!/usr/bin/env bash
# `cardano-cli` of a devnet that reaches Dijkstra. lib/common.sh links this file as
# `cardano-cli` first on PATH when LD_CLI_ERA is not "conway"; CARDANO_CLI_BIN is the real one.
#
# The devnet scripts write `cardano-cli conway <command>`. cardano-cli 12 has the same commands
# under `dijkstra`, and its era commands refuse a node in another era (TxCmdTxNodeEraMismatchError,
# QueryCmdEraMismatch). So the era word is replaced, and nothing else:
#   LD_CLI_ERA=dijkstra   always
#   LD_CLI_ERA=auto       for a command with --socket-path: the era that node's tip is in, asked each
#                     time. For a command without a node: conway.
# `conway genesis` stays as it is: the same genesis files for every era.
set -u
real="${CARDANO_CLI_BIN:?}"
if [ "${1:-}" != conway ] || [ "${2:-}" = genesis ]; then exec "$real" "$@"; fi
case "${LD_CLI_ERA:-conway}" in
    conway) exec "$real" "$@" ;;
    dijkstra) shift; exec "$real" dijkstra "$@" ;;
    auto) ;;
    *) echo "cardano-cli-era.sh: LD_CLI_ERA='$LD_CLI_ERA' is not conway, dijkstra or auto" >&2; exit 2 ;;
esac
sock=""; prev=""
for a in "$@"; do
    [ "$prev" = --socket-path ] && sock="$a"
    prev="$a"
done
[ -n "$sock" ] || exec "$real" "$@"
era="$("$real" query tip --testnet-magic "${LD_MAGIC:-42}" --socket-path "$sock" 2>/dev/null | jq -r '.era // empty')"
case "$era" in
    Dijkstra) shift; exec "$real" dijkstra "$@" ;;
    *) exec "$real" "$@" ;;
esac
