# shellcheck shell=bash
# Processes of a round that runs on its own ports: started here, recorded in
# $OWN_DIR/<name>.pid, and the only ones this file ever signals.

# own_start <name> <log> <command...>
own_start() {
    local name="$1" log="$2"
    shift 2
    "$@" >>"$log" 2>&1 &
    echo $! >"${OWN_DIR:?}/$name.pid"
}

own_alive() { # <name>
    local pid
    pid=$(cat "${OWN_DIR:?}/$1.pid" 2>/dev/null) && kill -0 "$pid" 2>/dev/null
}

# own_stop <name> — SIGTERM, never SIGKILL. 1 when it still runs after 60 s.
own_stop() {
    local pid
    pid=$(cat "${OWN_DIR:?}/$1.pid" 2>/dev/null) || return 0
    kill -TERM "$pid" 2>/dev/null
    for _ in $(seq 60); do
        kill -0 "$pid" 2>/dev/null || { rm -f "${OWN_DIR:?}/${1:?}.pid"; return 0; }
        sleep 1
    done
    echo "WARNING: $1 (pid $pid) is still running after 60 s" >&2
    return 1
}

own_stop_all() {
    local f
    for f in "${OWN_DIR:?}"/*.pid; do
        [ -e "$f" ] && own_stop "$(basename "$f" .pid)"
    done
    return 0
}

own_ports_free() { # <port>... — prints the first one in use
    local p
    for p in "$@"; do
        port_free "$p" || { echo "$p"; return 1; }
    done
}

# own_tip <socket> — "<block> <hash>", empty when there is none within 10 s.
own_tip() {
    perl -e 'alarm 10; exec @ARGV' cardano-cli query tip \
        --testnet-magic "$LD_MAGIC" --socket-path "$1" 2>/dev/null \
        | jq -r 'select(.hash != null) | "\(.block) \(.hash)"' 2>/dev/null
}

# plain_log <file> — a dugite log without colour codes.
plain_log() { sed $'s/\x1b\\[[0-9;]*m//g' "$1" 2>/dev/null; }

# own_topology <file> <port> — one trustable local root at 127.0.0.1:<port>, no
# ledger peers and no bootstrap peers.
own_topology() {
    jq -n --argjson port "$2" '{bootstrapPeers: null, publicRoots: [], useLedgerAfterSlot: -1,
        localRoots: [{accessPoints: [{address: "127.0.0.1", port: $port}],
                      advertise: false, trustable: true, valency: 1}]}' >"$1"
}
