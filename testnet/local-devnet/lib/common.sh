#!/usr/bin/env bash
# Shared helpers for local-devnet scripts.
# Source: . "$(dirname "$0")/lib/common.sh"
# No `set -e` here: it would turn errexit back on in a round that switched it
# off before sourcing this file, and a failing step would then end the round
# without a word. A script that wants errexit sets it itself.
set -uo pipefail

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
DUGITE_BIN="${DUGITE_BIN:-$LD_REPO_ROOT/target/release/dugite-node}"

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
# LD_ORACLE selects which Haskell oracle line the devnet checks against. Each
# line accepts a node and a cli inside its own [floor, cap) range, so a binary
# from the other line is refused whichever way round it is mixed in:
#
#   LD_ORACLE=12.0.1 (default)  cardano-node 12.0.x >= 12.0.1,
#                               cardano-cli 12.0.x (the cli shipped in the
#                               12.0.1 release; both report git rev
#                               3d11801b2dbec354dfcd66943981f553a6b0093b),
#                               rendered MinNodeVersion 12.0.1. The only line
#                               that can enter Dijkstra (protocol version 12).
#   LD_ORACLE=11.2.2 (opt-in)   cardano-node 11.2.x >= 11.2.2,
#                               cardano-cli 11.7.x >= 11.7.0.0 (the cli shipped
#                               in the 11.2.2 release; both report git rev
#                               875ce5c93fb46ae6ce81d7f30cf68bf430efd5e4),
#                               rendered MinNodeVersion 11.2.2.
#   LD_ORACLE=11.0.1 (opt-in)   cardano-node >= 11.0.1 and < 11.2.0,
#                               cardano-cli >= 11.0.0 and < 11.7.0.0,
#                               rendered MinNodeVersion 11.0.1.
#
# A cli of one major version cannot drive the node of the other: cardano-node
# 12.0.1 refuses node-to-client versions up to 22, and cardano-cli 11.x cannot
# read several replies of the versions above. So the lines never mix.
#
# Binaries: CARDANO_NODE_BIN / CARDANO_CLI_BIN, absolute paths. Unset, the
# 12.0.1 line uses $HOME/.cache/dugite-oracle/cardano-node-12.0.1/bin/, the
# 11.2.2 line $HOME/.local/opt/cardano-node-11.2.2/bin/ (the re-signed
# release build, see README.md) and the 11.0.1 line uses the cardano-node /
# cardano-cli on PATH.
#
# Every devnet script, and every tool those scripts start (python, jq
# pipelines, the tx-zoo), calls plain `cardano-node` / `cardano-cli`. Rather
# than rewrite hundreds of call sites, the two chosen binaries are symlinked
# into a shim directory that goes first on PATH. Only those two names are
# shadowed: the release tarball's bin/ also holds bech32, cardano-submit-api
# and others, which a whole-directory PATH entry would shadow too.
#
# The shim directory is per oracle line AND per binary pair
# (.oracle-bin/<line>-<checksum of the two paths>/), and a link is never
# repointed, so a concurrent run with another line or other binaries cannot
# change what this run's `cardano-node` resolves to. require_oracle checks that
# `command -v` still resolves to the binaries it verified every time it is
# called, cached or not.
LD_ORACLE="${LD_ORACLE:-12.0.1}"
case "$LD_ORACLE" in
    12.0.1)
        LD_MIN_CARDANO_NODE_VERSION="12.0.1"; LD_CAP_CARDANO_NODE_VERSION="12.1.0"
        LD_MIN_CARDANO_CLI_VERSION="12.0.0.0"; LD_CAP_CARDANO_CLI_VERSION="12.1.0.0"
        LD_ORACLE_DEFAULT_BIN_DIR="$HOME/.cache/dugite-oracle/cardano-node-12.0.1/bin"
        ;;
    11.2.2)
        LD_MIN_CARDANO_NODE_VERSION="11.2.2"; LD_CAP_CARDANO_NODE_VERSION="11.3.0"
        LD_MIN_CARDANO_CLI_VERSION="11.7.0.0"; LD_CAP_CARDANO_CLI_VERSION="11.8.0.0"
        LD_ORACLE_DEFAULT_BIN_DIR="$HOME/.local/opt/cardano-node-11.2.2/bin"
        ;;
    11.0.1)
        LD_MIN_CARDANO_NODE_VERSION="11.0.1"; LD_CAP_CARDANO_NODE_VERSION="11.2.0"
        LD_MIN_CARDANO_CLI_VERSION="11.0.0"; LD_CAP_CARDANO_CLI_VERSION="11.7.0.0"
        LD_ORACLE_DEFAULT_BIN_DIR=""
        ;;
    *) die "LD_ORACLE='$LD_ORACLE' is not a supported oracle line (use 12.0.1, the default, 11.2.2 or 11.0.1)" ;;
esac
export LD_ORACLE
LD_ORACLE_SHIM_ROOT="$LD_ROOT/.oracle-bin"

# ---- Era of the `cardano-cli conway ...` calls ----
# conway: the real cardano-cli. dijkstra, auto: lib/cardano-cli-era.sh, which
# explains both. LD_ERA sets it; unset, it follows the protocol version that
# setup.sh gave the genesis (LD_START_PV). LD_CLI_ERA is worked out anew by
# every script, so a shell that sourced this file before ./setup.sh passes
# nothing stale on; the shell itself has to source it again.
LD_START_PV_FILE="$LD_GENESIS/.start-pv"
LD_CLI_ERA="${LD_ERA:-}"
if [ -z "$LD_CLI_ERA" ]; then
    LD_CLI_ERA=conway
    if [ "$(cat "$LD_START_PV_FILE" 2>/dev/null || true)" = 12 ]; then LD_CLI_ERA=dijkstra; fi
fi
case "$LD_CLI_ERA" in
    conway|dijkstra|auto) ;;
    *) die "LD_ERA='$LD_CLI_ERA' is not conway, dijkstra or auto" ;;
esac
export LD_CLI_ERA LD_MAGIC
# For a round that crosses the hard fork: this shell and everything it starts.
ld_set_era() { export LD_ERA="$1" LD_CLI_ERA="$1"; _ld_install_oracle_shims; require_oracle; }
# The file that `cardano-cli` on PATH has to be.
_ld_cli_target() {
    if [ "$LD_CLI_ERA" = conway ]; then printf '%s' "$CARDANO_CLI_BIN"; else printf '%s' "$LD_ROOT/lib/cardano-cli-era.sh"; fi
}
LD_ORACLE_STATE_FILE="$LD_STATE/oracle.env"
LD_ORACLE_SHIM_ERROR=""

# _ld_path_without_shims — $PATH minus every oracle shim directory. awk never
# fails on an empty selection, unlike `grep -v` under `set -o pipefail`.
_ld_path_without_shims() {
    printf '%s' "$PATH" | awk -v RS=: -v root="$LD_ORACLE_SHIM_ROOT" \
        'index($0, root "/") != 1 && $0 != root { printf "%s%s", sep, $0; sep = ":" }'
}

# Resolve one oracle binary to an absolute path. Honours an explicit
# CARDANO_*_BIN; then the line's default directory; otherwise searches PATH
# WITHOUT any shim dir, so a nested script can never mistake a shim for the
# real binary.
_ld_resolve_oracle_bin() {
    local name="$1" given="$2" p dir
    if [ -n "$given" ]; then
        p="$given"
    elif [ -n "$LD_ORACLE_DEFAULT_BIN_DIR" ]; then
        p="$LD_ORACLE_DEFAULT_BIN_DIR/$name"
    else
        p="$(PATH="$(_ld_path_without_shims)" command -v "$name" 2>/dev/null || true)"
    fi
    [ -n "$p" ] || return 0
    dir="$(cd "$(dirname "$p")" 2>/dev/null && pwd)" || { printf '%s' "$p"; return 0; }
    printf '%s/%s' "$dir" "$(basename "$p")"
}

_ld_install_oracle_shims() {
    CARDANO_NODE_BIN="$(_ld_resolve_oracle_bin cardano-node "${CARDANO_NODE_BIN:-}")"
    CARDANO_CLI_BIN="$(_ld_resolve_oracle_bin cardano-cli "${CARDANO_CLI_BIN:-}")"
    export CARDANO_NODE_BIN CARDANO_CLI_BIN
    # Nothing to link yet: require_oracle reports the missing binary.
    [ -n "$CARDANO_NODE_BIN" ] && [ -n "$CARDANO_CLI_BIN" ] || return 0
    local sum dir name target cur
    sum="$(printf '%s|%s' "$CARDANO_NODE_BIN" "$CARDANO_CLI_BIN" | cksum | awk '{print $1}')"
    dir="$LD_ORACLE_SHIM_ROOT/$LD_ORACLE-$sum"
    [ "$LD_CLI_ERA" = conway ] || dir="$dir-era"
    if ! mkdir -p "$dir" 2>/dev/null; then
        LD_ORACLE_SHIM_ERROR="could not create the oracle shim directory $dir"
        return 0
    fi
    for name in cardano-node cardano-cli; do
        if [ "$name" = cardano-node ]; then target="$CARDANO_NODE_BIN"; else target="$(_ld_cli_target)"; fi
        cur="$(readlink "$dir/$name" 2>/dev/null || true)"
        if [ -z "$cur" ]; then
            # Several scripts may source this at once: losing the race to
            # another `ln` of the SAME target is fine, anything else is not.
            ln -s "$target" "$dir/$name" 2>/dev/null || true
            cur="$(readlink "$dir/$name" 2>/dev/null || true)"
        fi
        if [ "$cur" != "$target" ]; then
            LD_ORACLE_SHIM_ERROR="oracle shim $dir/$name points at '${cur:-nothing}', expected $target"
            return 0
        fi
    done
    LD_ORACLE_SHIM_DIR="$dir"
    export LD_ORACLE_SHIM_DIR
    # Drop any other shim dir (a parent script's other line) and put ours first.
    PATH="$dir:$(_ld_path_without_shims)"
    export PATH
}
_ld_install_oracle_shims

# _ld_oracle_version <binary> <label> — first-line version, or die with a
# clear message. `|| true`: under `set -euo pipefail` a binary killed at exec
# (an invalid macOS signature) would otherwise end the script before any message.
_ld_oracle_version() {
    local out ver
    out="$("$1" --version 2>&1 || true)"
    ver="$(printf '%s\n' "$out" | awk 'NR==1 {print $2}' || true)"
    case "$ver" in
        [0-9]*.[0-9]*) printf '%s' "$ver" ;;
        *) die "$2 at $1 did not report a version (killed at exec? an unsigned macOS build must be re-signed: codesign --force -s - $1). Output: $(printf '%s' "$out" | head -n2 | tr '\n' ' ')" ;;
    esac
}

# Fail unless both oracle binaries exist, are inside the LD_ORACLE line's
# range, and are what `cardano-node` / `cardano-cli` resolve to on PATH. Called
# by every entry point that starts cardano-node or builds/queries with
# cardano-cli. The version check is cached in the environment per line and
# binary pair, so the many tx-zoo scripts that source this file do not each
# re-run `--version`; the PATH resolution is re-checked on every call.
require_oracle() {
    [ -z "$LD_ORACLE_SHIM_ERROR" ] || die "$LD_ORACLE_SHIM_ERROR"
    [ -n "$CARDANO_NODE_BIN" ] && [ -x "$CARDANO_NODE_BIN" ] \
        || die "cardano-node not found (CARDANO_NODE_BIN='${CARDANO_NODE_BIN}') — set CARDANO_NODE_BIN to a cardano-node for LD_ORACLE=$LD_ORACLE (see testnet/local-devnet/README.md)"
    [ -n "$CARDANO_CLI_BIN" ] && [ -x "$CARDANO_CLI_BIN" ] \
        || die "cardano-cli not found (CARDANO_CLI_BIN='${CARDANO_CLI_BIN}') — set CARDANO_CLI_BIN to a cardano-cli for LD_ORACLE=$LD_ORACLE (see testnet/local-devnet/README.md)"
    local name want got resolved
    for name in cardano-node cardano-cli; do
        if [ "$name" = cardano-node ]; then want="$CARDANO_NODE_BIN"; else want="$(_ld_cli_target)"; fi
        got="$(command -v "$name" 2>/dev/null || true)"
        resolved="$(readlink "$got" 2>/dev/null || printf '%s' "$got")"
        [ "$resolved" = "$want" ] \
            || die "'$name' on PATH resolves to '${got:-nothing}' (-> '${resolved:-nothing}'), not the verified oracle binary $want"
    done
    local key="$LD_ORACLE|$CARDANO_NODE_BIN|$CARDANO_CLI_BIN"
    [ "${LD_ORACLE_VERIFIED:-}" = "$key" ] && return 0
    local node_ver cli_ver
    node_ver="$(_ld_oracle_version "$CARDANO_NODE_BIN" cardano-node)"
    cli_ver="$(_ld_oracle_version "$CARDANO_CLI_BIN" cardano-cli)"
    version_ge "$node_ver" "$LD_MIN_CARDANO_NODE_VERSION" && ! version_ge "$node_ver" "$LD_CAP_CARDANO_NODE_VERSION" \
        || die "cardano-node at $CARDANO_NODE_BIN is version $node_ver; LD_ORACLE=$LD_ORACLE needs >= $LD_MIN_CARDANO_NODE_VERSION and < $LD_CAP_CARDANO_NODE_VERSION — set CARDANO_NODE_BIN or LD_ORACLE (see testnet/local-devnet/README.md)"
    version_ge "$cli_ver" "$LD_MIN_CARDANO_CLI_VERSION" && ! version_ge "$cli_ver" "$LD_CAP_CARDANO_CLI_VERSION" \
        || die "cardano-cli at $CARDANO_CLI_BIN is version $cli_ver; LD_ORACLE=$LD_ORACLE needs >= $LD_MIN_CARDANO_CLI_VERSION and < $LD_CAP_CARDANO_CLI_VERSION — set CARDANO_CLI_BIN or LD_ORACLE (see testnet/local-devnet/README.md)"
    LD_ORACLE_VERIFIED="$key"
    LD_ORACLE_NODE_VERSION="$node_ver"
    LD_ORACLE_CLI_VERSION="$cli_ver"
    export LD_ORACLE_VERIFIED LD_ORACLE_NODE_VERSION LD_ORACLE_CLI_VERSION
    log_info "Haskell oracle (LD_ORACLE=$LD_ORACLE): cardano-node $node_ver ($CARDANO_NODE_BIN), cardano-cli $cli_ver ($CARDANO_CLI_BIN)"
}

# record_oracle_line — setup.sh only. Persist the oracle the devnet was GENERATED
# with (genesis, configs, MinNodeVersion) into the devnet state and the evidence.
record_oracle_line() {
    require_oracle
    {
        printf 'LD_ORACLE=%s\n' "$LD_ORACLE"
        printf 'CARDANO_NODE_BIN=%s\n' "$CARDANO_NODE_BIN"
        printf 'CARDANO_NODE_VERSION=%s\n' "$LD_ORACLE_NODE_VERSION"
        printf 'CARDANO_CLI_BIN=%s\n' "$CARDANO_CLI_BIN"
        printf 'CARDANO_CLI_VERSION=%s\n' "$LD_ORACLE_CLI_VERSION"
        printf 'START_PV=%s\n' "$LD_START_PV"
    } > "$LD_ORACLE_STATE_FILE"
    mkdir -p "$LD_EVIDENCE"
    jq -n --arg line "$LD_ORACLE" \
        --arg node "$CARDANO_NODE_BIN" --arg node_ver "$LD_ORACLE_NODE_VERSION" \
        --arg cli "$CARDANO_CLI_BIN" --arg cli_ver "$LD_ORACLE_CLI_VERSION" --argjson pv "$LD_START_PV" \
        '{oracle_line: $line, cardano_node: {bin: $node, version: $node_ver}, cardano_cli: {bin: $cli, version: $cli_ver}, start_protocol_version: $pv}' \
        > "$LD_EVIDENCE/oracle.json"
    log_info "Oracle line $LD_ORACLE recorded in $LD_ORACLE_STATE_FILE and $LD_EVIDENCE/oracle.json"
}

# require_oracle_matches_setup — run.sh / run-genesis.sh. Refuse to start a
# devnet whose genesis was generated by another oracle line, or by other
# binaries, than the one this shell selects.
require_oracle_matches_setup() {
    require_oracle
    [ -f "$LD_ORACLE_STATE_FILE" ] \
        || die "no $LD_ORACLE_STATE_FILE: the devnet was not set up by this setup.sh — re-run ./setup.sh"
    local line node cli
    line="$(sed -n 's/^LD_ORACLE=//p' "$LD_ORACLE_STATE_FILE")"
    node="$(sed -n 's/^CARDANO_NODE_BIN=//p' "$LD_ORACLE_STATE_FILE")"
    cli="$(sed -n 's/^CARDANO_CLI_BIN=//p' "$LD_ORACLE_STATE_FILE")"
    [ "$line" = "$LD_ORACLE" ] \
        || die "the devnet was set up with LD_ORACLE=$line but this shell selects LD_ORACLE=$LD_ORACLE — export LD_ORACLE=$line or re-run ./setup.sh"
    [ "$node" = "$CARDANO_NODE_BIN" ] && [ "$cli" = "$CARDANO_CLI_BIN" ] \
        || die "the devnet was set up with cardano-node $node / cardano-cli $cli, but this shell selects $CARDANO_NODE_BIN / $CARDANO_CLI_BIN — re-run ./setup.sh"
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
                        (caffeinate*) ;;
                        (*) echo "$p" ;;
                    esac
                done | head -n 1)
        [ -n "$pid" ] && { echo "$pid" > "$pidfile"; return 0; }
        tries=$((tries + 1))
        sleep 0.2
    done
    return 1
}

# shellcheck source=procs.sh
. "$LD_ROOT/lib/procs.sh"

# Mark sourcing successful
LD_COMMON_LOADED=1
