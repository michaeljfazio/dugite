#!/usr/bin/env bash
# Launch dugite-relay, dugite-bp and cardano-bp (all Genesis mode; cardano-bp is
# the pinned cardano-node 11.2.4), then fail unless
# every relay reaches GSM CaughtUp within the window (see the GSM check below).
# Logs to logs/<node>.log; PIDs to state/<node>.pid.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# ---- Pinned oracle: cardano-node 11.2.4 ----
#
# This round compares dugite's Genesis-mode relay with cardano-node 11.2.4's,
# so it runs the durable 11.2.4 release copy in LD_GENESIS_ORACLE_DIR
# (default $HOME/.cache/dugite-oracle/cardano-node-11.2.4): cardano-node and
# cardano-cli from its bin/, which also holds the dylibs they load.
# lib/common.sh selects oracle binaries from CARDANO_NODE_BIN /
# CARDANO_CLI_BIN when it is sourced, so they are set here, before it. Setting
# either one to a binary outside that directory is refused: the checksum
# manifest below would not cover it. The devnet must have been set up with the
# same pair (require_oracle_matches_setup checks this), i.e.
#   CARDANO_NODE_BIN=<dir>/bin/cardano-node CARDANO_CLI_BIN=<dir>/bin/cardano-cli ./setup.sh
LD_GENESIS_ORACLE_DIR="${LD_GENESIS_ORACLE_DIR:-$HOME/.cache/dugite-oracle/cardano-node-11.2.4}"
LD_GENESIS_ORACLE_VERSION="11.2.4"
# SHA-256 of the release copy's SHA256-ALL.txt. The manifest alone would accept
# a replaced binary with a regenerated manifest.
LD_GENESIS_ORACLE_MANIFEST_SHA256="24780e25abeb1aa7a357afaadb2c7b6afaca5784dae7c9924be5c6ee5b6dd8f2"
_pinned_node="$LD_GENESIS_ORACLE_DIR/bin/cardano-node"
_pinned_cli="$LD_GENESIS_ORACLE_DIR/bin/cardano-cli"
if [ -n "${CARDANO_NODE_BIN:-}" ] && [ "$CARDANO_NODE_BIN" != "$_pinned_node" ]; then
    printf 'run-genesis.sh: CARDANO_NODE_BIN=%s is not the pinned %s; this round runs only the binaries in LD_GENESIS_ORACLE_DIR\n' "$CARDANO_NODE_BIN" "$_pinned_node" >&2
    exit 1
fi
if [ -n "${CARDANO_CLI_BIN:-}" ] && [ "$CARDANO_CLI_BIN" != "$_pinned_cli" ]; then
    printf 'run-genesis.sh: CARDANO_CLI_BIN=%s is not the pinned %s; this round runs only the binaries in LD_GENESIS_ORACLE_DIR\n' "$CARDANO_CLI_BIN" "$_pinned_cli" >&2
    exit 1
fi
CARDANO_NODE_BIN="$_pinned_node"
CARDANO_CLI_BIN="$_pinned_cli"
export CARDANO_NODE_BIN CARDANO_CLI_BIN LD_GENESIS_ORACLE_DIR

. "$SCRIPT_DIR/lib/common.sh"
. "$SCRIPT_DIR/lib/gsm-check.sh"
. "$SCRIPT_DIR/lib/oracle-pin.sh"

log_info "=== Local devnet run (Genesis round) ==="

# Refuse to start on any checksum mismatch, missing file or wrong version,
# before require_oracle runs either binary. Hashing the whole release takes a
# few seconds; it runs once per round.
log_info "Verifying the pinned cardano-node $LD_GENESIS_ORACLE_VERSION in $LD_GENESIS_ORACLE_DIR (shasum -a 256 -c SHA256-ALL.txt)"
verify_pinned_oracle "$LD_GENESIS_ORACLE_DIR" "$LD_GENESIS_ORACLE_VERSION" \
    "$LD_GENESIS_ORACLE_MANIFEST_SHA256" \
    || die "the pinned cardano-node $LD_GENESIS_ORACLE_VERSION in $LD_GENESIS_ORACLE_DIR failed verification; refusing to start"
log_info "Pinned oracle verified: checksums OK, cardano-node $LD_GENESIS_ORACLE_VERSION"

_setup_node="$(sed -n 's/^CARDANO_NODE_BIN=//p' "$LD_ORACLE_STATE_FILE" 2>/dev/null || true)"
[ "$_setup_node" = "$CARDANO_NODE_BIN" ] \
    || die "the devnet was set up with cardano-node '${_setup_node:-unknown}', not the pinned $CARDANO_NODE_BIN — run: CARDANO_NODE_BIN=$CARDANO_NODE_BIN CARDANO_CLI_BIN=$CARDANO_CLI_BIN ./setup.sh"
require_oracle_matches_setup

# Genesis-time freshness check — refuse to start if >5 min has passed since setup
GENESIS_START="$(jq -r .systemStart "$LD_GENESIS/shelley-genesis.json")"
GENESIS_EPOCH=$(date -u -j -f '%Y-%m-%dT%H:%M:%SZ' "$GENESIS_START" '+%s' 2>/dev/null \
    || date -u -d "$GENESIS_START" '+%s')
NOW_EPOCH=$(date -u '+%s')
SKEW=$((NOW_EPOCH - GENESIS_EPOCH))
if [ "$SKEW" -gt 300 ]; then
    die "Genesis is $SKEW seconds old (>300s). Re-run ./setup.sh to regenerate with a fresh start time."
fi
if [ "$SKEW" -lt -300 ]; then
    die "Genesis is $((-SKEW)) seconds in the future (>300s). Check clock skew."
fi
log_info "Genesis start ${SKEW}s from now — OK"

assert_ports_free
# A database that a relay has run on carries the caught-up marker: the relay
# then starts in CaughtUp and the honest-availability check is never evaluated.
for _db in "$LD_STATE/dugite-relay.db" "$LD_STATE/cardano-bp.db"; do
    [ ! -e "$_db" ] || die "$_db exists from an earlier run; run ./setup.sh again, then this script"
done
mkdir -p "$LD_STATE" "$LD_LOGS"
rm -f "$LD_STATE"/*.pid "$LD_STATE"/*.sock

# ---- Genesis-round relay configs: PeerSharing off ----
#
# cardano-node 11.2.4 (cardano-diffusion `readAssociationMode`) puts a node
# with no ledger peers, no bootstrap peers and peer sharing OFF in the
# LocalRootsOnly association mode, where the Honest Availability Assumption
# holds when every established outbound peer is a trustable local root. With
# peer sharing ON (the relay default, in cardano-node and in dugite) the node
# is Unrestricted and, in Genesis mode, needs the minimum number of active
# big-ledger peers before it leaves PreSyncing. This devnet has no big-ledger
# peers, so a relay with peer sharing on would never sync here, in either
# implementation.
#
# So this round runs EVERY relay with "PeerSharing": false: the dugite relay
# and cardano-bp (a non-forging cardano-node relay here; its template already
# says false, and the patch pins it so the two can never drift). Both implementations
# read the same top-level config key with the same JSON boolean (dugite:
# NodeConfig.peer_sharing, PascalCase "PeerSharing"; unset means off for a
# producer and on for a relay, as in cardano-node).
#
# cardano-bp also runs "ConsensusMode": "GenesisMode", so it is a Genesis-mode
# relay like dugite-relay (which gets --consensus-mode genesis below). In
# cardano-node 11.2.4 that is the only key needed: POM.hs parses
# `ConsensusMode` (cardano-diffusion 1.4.1.0's ConsensusMode, generic FromJSON,
# so the JSON value is the constructor name "GenesisMode"); the Genesis knobs
# it then needs have defaults in POM.hs's defaultPartialNodeConfiguration
# (LowLevelGenesisOptions = defaultGenesisConfigFlags,
# MinBigLedgerPeersForTrustedState = defaultNumberOfBigLedgerPeers, the
# SyncTargetNumberOf* group = defaultSyncTargets). No checkpoints file and no
# peer snapshot are required. TopologyP2P.hs only WARNS that a Genesis-mode
# relay without ledger peers should use them and a peer snapshot file; expect
# that one NetworkConfigUpdateWarning in logs/cardano-bp.log.
#
# The patch is applied to copies under $LD_STATE, not to the shared templates
# or the rendered configs: the Praos rounds and protocols/06-peersharing.sh
# need peer sharing on and Praos mode, and keep using the unpatched files.
GENESIS_ROUND_CFG="$LD_STATE/genesis-round"
mkdir -p "$GENESIS_ROUND_CFG"
RELAY_CONFIG="$GENESIS_ROUND_CFG/dugite-relay.config.json"
CARDANO_BP_CONFIG="$GENESIS_ROUND_CFG/cardano-bp.config.json"
jq '.PeerSharing = false' "$LD_CONFIG/dugite-relay.config.json" > "$RELAY_CONFIG" \
    || die "could not write $RELAY_CONFIG"
jq '.PeerSharing = false | .ConsensusMode = "GenesisMode"' "$LD_CONFIG/cardano-bp.config.json" > "$CARDANO_BP_CONFIG" \
    || die "could not write $CARDANO_BP_CONFIG"
[ "$(jq -r '.PeerSharing' "$RELAY_CONFIG")" = "false" ] || die "$RELAY_CONFIG does not set PeerSharing to false"
[ "$(jq -r '.PeerSharing' "$CARDANO_BP_CONFIG")" = "false" ] || die "$CARDANO_BP_CONFIG does not set PeerSharing to false"
[ "$(jq -r '.ConsensusMode' "$CARDANO_BP_CONFIG")" = "GenesisMode" ] || die "$CARDANO_BP_CONFIG does not set ConsensusMode to GenesisMode"
log_info "Genesis round: dugite-relay runs with PeerSharing=false ($RELAY_CONFIG)"
log_info "Genesis round: cardano-bp runs with PeerSharing=false, ConsensusMode=GenesisMode ($CARDANO_BP_CONFIG)"

# ---- Staggered launch ----
#
# Bug-A workaround (2026-05-16): dugite-node has a known stale-intersection
# bug where if its ChainSync upstream peer is at "origin" when the connection
# is established, dugite never re-intersects after the peer's chain advances
# (memory: project_stale_intersection_when_peer_behind.md, 2026-05-15).
#
# In a hub-and-spoke devnet, if all three nodes start simultaneously, dugite-bp
# connects to dugite-relay before the relay has received any blocks from
# cardano-bp — so the intersection lands at origin and dugite-bp never adopts
# cardano-bp's blocks for the rest of the run.
#
# Workaround: start relay + cardano-bp first, wait until the relay's chain
# has advanced past slot 0 (i.e., it has received at least one block from
# cardano-bp), and only then start dugite-bp. By the time dugite-bp opens
# its ChainSync to the relay, the relay reports a non-origin tip and
# intersection lands at a real point.

# ---- dugite-relay ----
# Both dugite processes export Prometheus metrics. The BP uses the default port
# 12798 (so dugite-monitor's default endpoint works without overrides); the
# relay gets 12799 to avoid the listener collision.
log_info "Starting dugite-relay on port $LD_RELAY_PORT (metrics $LD_DUGITE_RELAY_METRICS_PORT)"
caffeinate_if_macos "$DUGITE_BIN" run \
    --config        "$RELAY_CONFIG" \
    --topology      "$LD_CONFIG/dugite-relay.topology.json" \
    --database-path "$LD_STATE/dugite-relay.db" \
    --socket-path   "$LD_RELAY_SOCK" \
    --host-addr     127.0.0.1 \
    --port          "$LD_RELAY_PORT" \
    --metrics-port  "$LD_DUGITE_RELAY_METRICS_PORT" --consensus-mode genesis \
    > "$LD_LOGS/dugite-relay.log" 2>&1 &
echo $! > "$LD_STATE/dugite-relay.pid"
log_info "dugite-relay PID $(cat "$LD_STATE/dugite-relay.pid")"

# ---- cardano-bp ----
# cardano-bp runs as a non-forging relay so we never get asymmetric
# forks between the two BPs racing for the same height. cardano-node
# 11.0.1 only treats a node as a forger when --shelley-kes-key /
# --shelley-vrf-key / --shelley-operational-certificate are passed
# explicitly (the config file is ignored for these); omitting them
# means ncProtocolFiles is all Nothing and the node runs as a passive
# chainsync+blockfetch validator. This gives us byte-exact Haskell
# cross-validation of every dugite-forged block without any chain
# divergence risk. Setup.sh redirects all 20 stake-delegators to
# pool1 so pool2 has no active stake (its absence here is fine).
log_info "Starting cardano-bp on port $LD_CARDANO_BP_PORT (relay / validator only)"
cardano-node run \
    --config        "$CARDANO_BP_CONFIG" \
    --topology      "$LD_CONFIG/cardano-bp.topology.json" \
    --database-path "$LD_STATE/cardano-bp.db" \
    --socket-path   "$LD_CARDANO_BP_SOCK" \
    --host-addr     127.0.0.1 \
    --port          "$LD_CARDANO_BP_PORT" \
    > "$LD_LOGS/cardano-bp.log" 2>&1 &
echo $! > "$LD_STATE/cardano-bp.pid"
log_info "cardano-bp PID $(cat "$LD_STATE/cardano-bp.pid")"

# Wait for relay + cardano-bp sockets first.
wait_for_socket "$LD_RELAY_SOCK"      120
wait_for_socket "$LD_CARDANO_BP_SOCK" 120

# The original "Bug-A workaround" stagger that waited for cardano-bp to
# push a block into the relay is no longer needed: cardano-bp now runs
# as a validator (no forging keys), so dugite-bp is the sole producer.
# Both relay and dugite-bp start at origin and the relay advances from
# dugite-bp's own forges — the stale-intersection class can't fire
# because dugite-bp's own chain is always at the producing edge.

# ---- dugite-bp ----
# Metrics on default port 12798 so `dugite-monitor` works without overrides.
log_info "Starting dugite-bp on port $LD_DUGITE_BP_PORT (pool1, metrics $LD_DUGITE_BP_METRICS_PORT)"
caffeinate_if_macos "$DUGITE_BIN" run \
    --config        "$LD_CONFIG/dugite-bp.config.json" \
    --topology      "$LD_CONFIG/dugite-bp.topology.json" \
    --database-path "$LD_STATE/dugite-bp.db" \
    --socket-path   "$LD_DUGITE_BP_SOCK" \
    --host-addr     127.0.0.1 \
    --port          "$LD_DUGITE_BP_PORT" \
    --metrics-port  "$LD_DUGITE_BP_METRICS_PORT" --consensus-mode genesis \
    --shelley-kes-key                 "$LD_KEYS/pool1/kes.skey" \
    --shelley-vrf-key                 "$LD_KEYS/pool1/vrf.skey" \
    --shelley-operational-certificate "$LD_KEYS/pool1/opcert.cert" \
    > "$LD_LOGS/dugite-bp.log" 2>&1 &
echo $! > "$LD_STATE/dugite-bp.pid"
log_info "dugite-bp PID $(cat "$LD_STATE/dugite-bp.pid")"

wait_for_socket "$LD_DUGITE_BP_SOCK"  120

log_info "All three sockets ready."
log_info "Query tips:"
for sock in "$LD_RELAY_SOCK" "$LD_DUGITE_BP_SOCK" "$LD_CARDANO_BP_SOCK"; do
    name="$(basename "$sock" .sock)"
    tip_line="$(query_tip_oneline "$sock")"
    printf '  %-16s %s\n' "$name" "$tip_line"
done

# ---- GSM check: every relay must reach CaughtUp ----
#
# A relay stuck before CaughtUp must fail this round, never pass it quietly.
#
# Observation (readers and the decision: lib/gsm-check.sh, self-test
# lib/test-gsm-check.sh):
#   dugite-relay  `dugite_gsm_state` on its metrics port, together with
#                 `dugite_consensus_mode`, which must be 1 (Genesis).
#   cardano-bp    the trace dispatcher's `GSM.state` metric on the Prometheus
#                 port its config names (hasPrometheus); if that metric is not
#                 exported, the last GSM trace event in its log. Both come from
#                 ouroboros-consensus 5.5.0.0's tracing library (the version
#                 11.2.4 pins), Ouroboros/Consensus/Tracing/Consensus.hs: the
#                 TraceGsmEvent instance emits IntM "GSM.state" 0/1/2 and a
#                 "kind" field per event, at Notice (LeaveCaughtUp: Warning),
#                 above this config's Info floor. In GenesisMode the GSM starts
#                 InitializedInPreSyncing (no marker), moves to Syncing once
#                 the HAA holds, and to CaughtUp once every peer idles. The
#                 exported Prometheus name has not been observed on a live
#                 11.2.4 node yet; if neither reader returns a state, the
#                 check FAILS as unmeasured rather than skipping, and such a
#                 FAIL is a harness defect to fix here, not a node verdict.
#
# Window: LD_GENESIS_GSM_WINDOW seconds (default 120), counted from when all
# three sockets are up or from the genesis systemStart, whichever is later
# (before slot 0 there is no chain to catch up to). 120 s is the startup budget
# this round already gives each node (wait_for_socket ... 120). dugite
# re-evaluates its GSM every 10 s, so the window is 12 evaluations; CaughtUp
# needs only that every peer idles at the producer's tip with no better
# candidate, which on this devnet holds between consecutive blocks. The poll
# returns as soon as every relay is CaughtUp, so a healthy run waits only for
# the slowest relay.
GENESIS_PARITY_MIN_BLOCK=5
GSM_WINDOW="${LD_GENESIS_GSM_WINDOW:-120}"
GSM_START=$(date -u '+%s')
if [ "$GENESIS_EPOCH" -gt "$GSM_START" ]; then GSM_START="$GENESIS_EPOCH"; fi
GSM_DEADLINE=$((GSM_START + GSM_WINDOW))
# shellcheck disable=SC2034 # read by gsm_read_relay
CARDANO_BP_PROM_PORT="$(jq -r '.hasPrometheus[1] // empty' "$CARDANO_BP_CONFIG")"

GSM_RELAYS="dugite-relay cardano-bp"
log_info "GSM check: up to $((GSM_DEADLINE - $(date -u '+%s')))s for every relay ($GSM_RELAYS) to reach CaughtUp"
# shellcheck disable=SC2086 # two words, two relays
if ! gsm_report="$(gsm_wait "$GSM_DEADLINE" 5 $GSM_RELAYS)"; then
    printf '%s\n' "$gsm_report" | while IFS= read -r line; do log_error "$line"; done
    log_error "GSM check FAILED. The nodes are left running for inspection; stop them with ./stop.sh."
    exit 1
fi
printf '%s\n' "$gsm_report" | while IFS= read -r line; do log_info "$line"; done

# ---- CaughtUp is not synced ----
#
# Both relays can reach CaughtUp at block 0, before the producer forges, and then
# hold it for at least 20 minutes. So the round also requires all three nodes to
# agree on one block, by hash, once the producer has forged several.
"$SCRIPT_DIR/wait-tip-parity.sh" --min-block "$GENESIS_PARITY_MIN_BLOCK" --same-hash \
    --timeout-seconds 300 --label genesis-parity \
    || die "a relay did not follow the producer to block $GENESIS_PARITY_MIN_BLOCK; the nodes are left running, stop them with ./stop.sh"

log_info "Devnet running. Logs: $LD_LOGS/. Stop with ./stop.sh."
