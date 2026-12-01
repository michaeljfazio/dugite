#!/usr/bin/env bash
# Shared helpers for local-devnet scripts.
# Source: . "$(dirname "$0")/lib/common.sh"
set -euo pipefail

# ---- Paths ----
# BASH_SOURCE may be unset under zsh or when interactively sourced; fall back
# to $0 (caller's script path) in that case. Both targets resolve to .../lib/common.sh.
_LD_SELF="${BASH_SOURCE[0]:-$0}"
LD_ROOT="$(cd "$(dirname "$_LD_SELF")/.." && pwd)"
LD_STATE="$LD_ROOT/state"
LD_LOGS="$LD_ROOT/logs"
LD_KEYS="$LD_ROOT/keys"
LD_GENESIS="$LD_ROOT/genesis"
LD_CONFIG="$LD_ROOT/config"
LD_EVIDENCE="$LD_ROOT/evidence"

# ---- Constants ----
LD_MAGIC=42
# N2N ports — single-digit-incremented from the standard Cardano BP port so
# they are easy to remember. dugite-bp keeps 3001 (Cardano default) so that
# `dugite-monitor` and `cardano-cli` connect without overrides.
LD_DUGITE_BP_PORT=3001
LD_RELAY_PORT=3002
LD_CARDANO_BP_PORT=3003
# Two-forger arbiter (#957) — a THIRD cardano-node, non-forging, peered
# directly with BOTH producers.
#
# Why an independent Haskell node is required rather than reading the winner
# off dugite-relay: in two-forger mode the relay is itself a dugite process, so
# "both dugite nodes agree on the fork winner" would only prove dugite is
# self-consistent. Praos chain selection at equal block height is decided by a
# tiebreaker, and the question this round exists to answer is whether dugite
# applies the SAME tiebreaker as cardano-node — which needs a Haskell node that
# saw both candidate blocks to arbitrate.
LD_CARDANO_ARBITER_PORT=3004
# Prometheus metrics ports — single-digit-incremented from 12798 (the
# dugite-monitor default). dugite-bp keeps 12798. The relay gets 12799 to
# avoid the two dugite processes fighting for the same listener.
LD_DUGITE_BP_METRICS_PORT=12798
LD_DUGITE_RELAY_METRICS_PORT=12799
# UTxO RPC (gRPC) ports — #960.
#
# Until now `run.sh` never passed `--rpc-port` at all, so dugite-rpc's four
# services (Query/Submit/Sync/Watch at v1alpha + v1beta) had ZERO end-to-end
# coverage while SKILL.md listed gRPC `submit_tx` as a covered submit path and
# "RPC oversized/replay/flood" as a covered actor. Both nodes now expose it,
# bound to loopback only.
LD_DUGITE_BP_RPC_PORT=9090
LD_DUGITE_RELAY_RPC_PORT=9091
# Unix-domain socket paths.
#
# macOS imposes a 104-byte SUN_LEN limit on sun_path; both the worktree path
# and the default $TMPDIR (a long `/var/folders/...` path on macOS) blow past
# that. Place sockets under /tmp/ld-<uid>/ which is short and per-user.
LD_SOCK_DIR="/tmp/ld-$(id -u)"
mkdir -p "$LD_SOCK_DIR" 2>/dev/null || true
LD_RELAY_SOCK="$LD_SOCK_DIR/relay.sock"
LD_DUGITE_BP_SOCK="$LD_SOCK_DIR/dbp.sock"
LD_CARDANO_BP_SOCK="$LD_SOCK_DIR/cbp.sock"
LD_CARDANO_ARBITER_SOCK="$LD_SOCK_DIR/carb.sock"

# Dugite binary discovered relative to repo root (LD_ROOT/../..)
LD_REPO_ROOT="$(cd "$LD_ROOT/../.." && pwd)"
DUGITE_BIN="$LD_REPO_ROOT/target/release/dugite-node"

# ---- Logging ----
log_info() { printf '\033[0;32m[INFO]\033[0m  %s\n' "$*" >&2; }
log_warn() { printf '\033[0;33m[WARN]\033[0m  %s\n' "$*" >&2; }
log_error() { printf '\033[0;31m[ERROR]\033[0m %s\n' "$*" >&2; }
die() { log_error "$*"; exit 1; }

# ---- Version comparison: returns 0 if $1 >= $2 ----
version_ge() {
    [ "$(printf '%s\n%s' "$2" "$1" | sort -V | head -n1)" = "$2" ]
}

# ---- Haskell oracle binaries (cardano-node + cardano-cli) ----
#
# LD_ORACLE selects which Haskell oracle line the devnet checks against:
#
#   LD_ORACLE=11.0.1 (default)  cardano-node >= 11.0.1, cardano-cli >= 11.0.0,
#                               rendered MinNodeVersion 11.0.1 — unchanged.
#   LD_ORACLE=11.2.2 (opt-in)   cardano-node >= 11.2.2, cardano-cli >= 11.7.0.0
#                               (the cli shipped in the 11.2.2 release; both
#                               report git rev 875ce5c93fb46ae6ce81d7f30cf68bf430efd5e4),
#                               rendered MinNodeVersion 11.2.2.
#
# The 11.2.2 oracle is selected only explicitly: it needs LD_ORACLE=11.2.2, and
# the default line refuses an 11.2.x cardano-node so a run's oracle is never
# chosen by whatever happens to be on PATH. Either floor is a hard failure.
#
# Point the devnet at specific binaries with absolute paths, e.g.
#   export LD_ORACLE=11.2.2
#   export CARDANO_NODE_BIN=$HOME/.local/opt/cardano-node-11.2.2/bin/cardano-node
#   export CARDANO_CLI_BIN=$HOME/.local/opt/cardano-node-11.2.2/bin/cardano-cli
# Unset, each defaults to the `cardano-node` / `cardano-cli` found on PATH.
#
# Every devnet script, and every tool those scripts start (python, jq
# pipelines, the tx-zoo), calls plain `cardano-node` / `cardano-cli`. Rather
# than rewrite hundreds of call sites, the two chosen binaries are symlinked
# into $LD_ORACLE_SHIM_DIR, which goes first on PATH. Only those two names are
# shadowed: the release tarball's bin/ also holds bech32, cardano-submit-api
# and others, which a whole-directory PATH entry would shadow too.
LD_ORACLE="${LD_ORACLE:-11.0.1}"
case "$LD_ORACLE" in
    11.0.1) LD_MIN_CARDANO_NODE_VERSION="11.0.1"; LD_MIN_CARDANO_CLI_VERSION="11.0.0" ;;
    11.2.2) LD_MIN_CARDANO_NODE_VERSION="11.2.2"; LD_MIN_CARDANO_CLI_VERSION="11.7.0.0" ;;
    *) die "LD_ORACLE='$LD_ORACLE' is not a supported oracle line (use 11.0.1, the default, or 11.2.2)" ;;
esac
export LD_ORACLE
LD_ORACLE_SHIM_DIR="$LD_ROOT/.oracle-bin"

# Resolve one oracle binary to an absolute path. Honours an explicit
# CARDANO_*_BIN; otherwise searches PATH WITHOUT the shim dir, so a nested
# script can never mistake the shim for the real binary.
_ld_resolve_oracle_bin() {
    local name="$1" given="$2" p dir
    if [ -n "$given" ]; then
        p="$given"
    else
        p="$(PATH="$(printf '%s' "$PATH" | tr ':' '\n' | grep -vxF "$LD_ORACLE_SHIM_DIR" | paste -sd: -)" \
             command -v "$name" 2>/dev/null || true)"
    fi
    [ -n "$p" ] || return 0
    dir="$(cd "$(dirname "$p")" 2>/dev/null && pwd)" || return 0
    printf '%s/%s' "$dir" "$(basename "$p")"
}

_ld_install_oracle_shims() {
    CARDANO_NODE_BIN="$(_ld_resolve_oracle_bin cardano-node "${CARDANO_NODE_BIN:-}")"
    CARDANO_CLI_BIN="$(_ld_resolve_oracle_bin cardano-cli "${CARDANO_CLI_BIN:-}")"
    export CARDANO_NODE_BIN CARDANO_CLI_BIN
    [ -n "$CARDANO_NODE_BIN" ] && [ -n "$CARDANO_CLI_BIN" ] || return 0
    mkdir -p "$LD_ORACLE_SHIM_DIR" 2>/dev/null || return 0
    local name target
    for name in cardano-node cardano-cli; do
        if [ "$name" = cardano-node ]; then target="$CARDANO_NODE_BIN"; else target="$CARDANO_CLI_BIN"; fi
        # Re-link only on change: scripts source this file concurrently, and
        # `ln -sf` briefly unlinks the name.
        if [ "$(readlink "$LD_ORACLE_SHIM_DIR/$name" 2>/dev/null)" != "$target" ]; then
            ln -sfn "$target" "$LD_ORACLE_SHIM_DIR/$name"
        fi
    done
    case ":$PATH:" in
        *":$LD_ORACLE_SHIM_DIR:"*) ;;
        *) PATH="$LD_ORACLE_SHIM_DIR:$PATH"; export PATH ;;
    esac
}
_ld_install_oracle_shims

# Fail unless both oracle binaries exist and meet the LD_ORACLE floor. Called by
# every entry point that starts cardano-node or builds/queries with
# cardano-cli. The result is cached in the environment per binary pair, so the
# many tx-zoo scripts that source this file do not each re-run `--version`.
require_oracle() {
    local pair="$CARDANO_NODE_BIN|$CARDANO_CLI_BIN"
    [ "${LD_ORACLE_VERIFIED:-}" = "$pair" ] && return 0
    [ -n "$CARDANO_NODE_BIN" ] && [ -x "$CARDANO_NODE_BIN" ] \
        || die "cardano-node not found (CARDANO_NODE_BIN='${CARDANO_NODE_BIN}') — set CARDANO_NODE_BIN to a cardano-node >= $LD_MIN_CARDANO_NODE_VERSION (see testnet/local-devnet/README.md)"
    [ -n "$CARDANO_CLI_BIN" ] && [ -x "$CARDANO_CLI_BIN" ] \
        || die "cardano-cli not found (CARDANO_CLI_BIN='${CARDANO_CLI_BIN}') — set CARDANO_CLI_BIN to a cardano-cli >= $LD_MIN_CARDANO_CLI_VERSION (see testnet/local-devnet/README.md)"
    local node_ver cli_ver
    node_ver="$("$CARDANO_NODE_BIN" --version 2>/dev/null | awk 'NR==1 {print $2}')"
    cli_ver="$("$CARDANO_CLI_BIN" --version 2>/dev/null | awk 'NR==1 {print $2}')"
    [ -n "$node_ver" ] && version_ge "$node_ver" "$LD_MIN_CARDANO_NODE_VERSION" \
        || die "cardano-node at $CARDANO_NODE_BIN is version '${node_ver:-unknown}'; the devnet oracle must be >= $LD_MIN_CARDANO_NODE_VERSION — set CARDANO_NODE_BIN (see testnet/local-devnet/README.md)"
    [ -n "$cli_ver" ] && version_ge "$cli_ver" "$LD_MIN_CARDANO_CLI_VERSION" \
        || die "cardano-cli at $CARDANO_CLI_BIN is version '${cli_ver:-unknown}'; the devnet oracle must be >= $LD_MIN_CARDANO_CLI_VERSION — set CARDANO_CLI_BIN (see testnet/local-devnet/README.md)"
    if [ "$LD_ORACLE" = "11.0.1" ] && version_ge "$node_ver" "11.2.0"; then
        die "cardano-node at $CARDANO_NODE_BIN is $node_ver, but LD_ORACLE is the default 11.0.1 line — an 11.2.x oracle must be selected explicitly with LD_ORACLE=11.2.2 (see testnet/local-devnet/README.md)"
    fi
    LD_ORACLE_VERIFIED="$pair"
    export LD_ORACLE_VERIFIED
    log_info "Haskell oracle (LD_ORACLE=$LD_ORACLE): cardano-node $node_ver ($CARDANO_NODE_BIN), cardano-cli $cli_ver ($CARDANO_CLI_BIN)"
}

# ---- Prereq checks ----
check_prereqs() {
    command -v jq >/dev/null || die "jq not installed"
    require_oracle
    [ -x "$DUGITE_BIN" ] || die "dugite-node binary not found at $DUGITE_BIN — run 'cargo build --release'"
    log_info "Prereqs OK (dugite-node at $DUGITE_BIN)"
}

# ---- Port availability ----
port_free() {
    local port="$1"
    ! lsof -iTCP:"$port" -sTCP:LISTEN -t >/dev/null 2>&1
}

assert_ports_free() {
    for p in "$LD_RELAY_PORT" "$LD_DUGITE_BP_PORT" "$LD_CARDANO_BP_PORT" \
             "$LD_CARDANO_ARBITER_PORT" \
             "$LD_DUGITE_BP_RPC_PORT" "$LD_DUGITE_RELAY_RPC_PORT"; do
        port_free "$p" || die "Port $p is in use — stop the conflicting process first"
    done
}

# ---- Wait for a TCP listener (gRPC has no unix socket to poll) ----
wait_for_tcp_port() {
    local port="$1" timeout="${2:-60}" i=0
    while [ "$i" -lt "$timeout" ]; do
        if lsof -iTCP:"$port" -sTCP:LISTEN -t >/dev/null 2>&1; then
            return 0
        fi
        sleep 1
        i=$((i + 1))
    done
    return 1
}

# ---- Wait for a unix socket to appear and be queryable ----
wait_for_socket() {
    local sock="$1" timeout="${2:-90}"
    local i=0
    while [ $i -lt "$timeout" ]; do
        if [ -S "$sock" ]; then
            # Try a tip query — confirms the N2C handler is alive
            if cardano-cli query tip --testnet-magic "$LD_MAGIC" --socket-path "$sock" >/dev/null 2>&1; then
                log_info "Socket $sock ready after ${i}s"
                return 0
            fi
        fi
        sleep 1
        i=$((i + 1))
    done
    die "Socket $sock did not become ready within ${timeout}s"
}

# ---- Query tip helpers ----
# Returns: "slot block_no hash era" on one line
query_tip_oneline() {
    local sock="$1"
    cardano-cli query tip --testnet-magic "$LD_MAGIC" --socket-path "$sock" \
        | jq -r '[.slot, .block, .hash, .era] | @tsv'
}

# Returns just the slot
query_slot() {
    local sock="$1"
    cardano-cli query tip --testnet-magic "$LD_MAGIC" --socket-path "$sock" \
        | jq -r '.slot'
}

# ---- Caffeinate wrapper (no-op on non-macOS) ----
caffeinate_if_macos() {
    if [ "$(uname)" = "Darwin" ]; then
        exec caffeinate -dimsu "$@"
    else
        exec "$@"
    fi
}

# Resolve the REAL dugite-node pid for a given --database-path and write it to
# a pidfile.
#
# Why this exists: `caffeinate_if_macos ... &` backgrounds a shell FUNCTION, so
# `$!` is the pid of the subshell running that function — not caffeinate and not
# the node. On macOS the recorded pid was therefore stale within moments, and
# `kill "$(cat state/dugite-bp.pid)"` — the documented Round 3 restart step —
# silently killed nothing. Round 3 then "passed" while the node had never gone
# down, i.e. it never tested restart resilience at all.
#
# `exec` above makes the subshell BECOME caffeinate (or the node on Linux), and
# this helper additionally resolves the actual `dugite-node run` process so the
# pidfile always names something a SIGTERM will stop. Never SIGKILL a dugite
# node: it corrupts the append-only ImmutableDB.
write_node_pidfile() {
    local db_path="$1" pidfile="$2" tries=0 pid=""
    while [ "$tries" -lt 50 ]; do
        # Prefer the bare node process over the caffeinate wrapper.
        pid=$(pgrep -f "dugite-node run .*--database-path $db_path" 2>/dev/null \
              | while read -r p; do
                    case "$(ps -o command= -p "$p" 2>/dev/null)" in
                        caffeinate*) ;;
                        *) echo "$p" ;;
                    esac
                done | head -n 1)
        [ -n "$pid" ] && { echo "$pid" > "$pidfile"; return 0; }
        tries=$((tries + 1))
        sleep 0.2
    done
    return 1
}

# Mark sourcing successful
LD_COMMON_LOADED=1
