#!/usr/bin/env bash
# Relaunch ONLY dugite-bp with the same flags as ../run.sh,
# leaving dugite-relay and cardano-bp running. Used by Round 3 (restart
# resilience).
#
# Assumes:
# - testnet/local-devnet/setup.sh has been run
# - testnet/local-devnet/run.sh started the network earlier in the session
# - dugite-bp has already been killed (its PID file is stale)
set -euo pipefail

LD="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

. "$LD/lib/common.sh"

# Pre-flight
if ! [ -S "$LD_RELAY_SOCK" ]; then
    die "dugite-relay socket missing — devnet not running. Run ./run.sh first."
fi
if ! [ -S "$LD_CARDANO_BP_SOCK" ]; then
    die "cardano-bp socket missing — devnet not running. Run ./run.sh first."
fi
# Refuse to start a second dugite-bp, but decide that on the PROCESS, not on
# the socket file. dugite-node does not unlink its N2C socket on SIGTERM, so
# after a clean stop the socket path still exists — this guard used to read
# that as "process is alive" and abort every Round 3 restart. It was also
# self-contradictory: the very next line rm -f's the socket it just refused to
# proceed past.
#
# Match the process by its command line, as stop.sh does.
EXISTING_BP="$(devnet_node_pids dugite-bp || true)"
if [ -n "$EXISTING_BP" ]; then
    die "dugite-bp still running (pid $EXISTING_BP) — SIGTERM it first (never -9: it corrupts the append-only ImmutableDB)."
fi

# Stale socket + pidfile from the stopped instance.
rm -f "$LD_DUGITE_BP_SOCK" "$LD_STATE/dugite-bp.pid"

log_info "Relaunching dugite-bp (port $LD_DUGITE_BP_PORT, metrics $LD_DUGITE_BP_METRICS_PORT)"
DBP_VOTE_ARGS=()
[ ! -f "$LD_KEYS/pool1/bls.skey" ] || DBP_VOTE_ARGS=(--shelley-bls-key "$LD_KEYS/pool1/bls.skey")
caffeinate_if_macos "$DUGITE_BIN" run \
    --config        "$LD_CONFIG/dugite-bp.config.json" \
    --topology      "$LD_CONFIG/dugite-bp.topology.json" \
    --database-path "$LD_STATE/dugite-bp.db" \
    --socket-path   "$LD_DUGITE_BP_SOCK" \
    --host-addr     127.0.0.1 \
    --port          "$LD_DUGITE_BP_PORT" \
    --metrics-port  "$LD_DUGITE_BP_METRICS_PORT" \
    --rpc-host      127.0.0.1 \
    --rpc-port      "$LD_DUGITE_BP_RPC_PORT" \
    --shelley-kes-key                 "$LD_KEYS/pool1/kes.skey" \
    --shelley-vrf-key                 "$LD_KEYS/pool1/vrf.skey" \
    --shelley-operational-certificate "$LD_KEYS/pool1/opcert.cert" \
    "${DBP_VOTE_ARGS[@]+"${DBP_VOTE_ARGS[@]}"}" \
    >> "$LD_LOGS/dugite-bp.log" 2>&1 &

write_node_pidfile "$LD_STATE/dugite-bp.db" "$LD_STATE/dugite-bp.pid" \
    || { echo $! > "$LD_STATE/dugite-bp.pid"; log_info "WARN: could not resolve dugite-bp node pid; pidfile may be stale"; }
log_info "dugite-bp PID $(cat "$LD_STATE/dugite-bp.pid")"

wait_for_socket "$LD_DUGITE_BP_SOCK" 60
log_info "dugite-bp socket up."

# Print tips of all three so the caller can assert catch-up
log_info "Current tips:"
for sock in "$LD_RELAY_SOCK" "$LD_DUGITE_BP_SOCK" "$LD_CARDANO_BP_SOCK"; do
    name="$(basename "$sock" .sock)"
    printf '  %-16s %s\n' "$name" "$(query_tip_oneline "$sock")"
done
