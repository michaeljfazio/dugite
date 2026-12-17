#!/usr/bin/env bash
# Genesis State Machine (GSM) readers and the pass/fail decision for the
# Genesis round (run-genesis.sh). Sourced; defines functions only.
#
# Every reader prints exactly one word on stdout:
#   PreSyncing | Syncing | CaughtUp   the state that was read
#   not-genesis                       dugite says it is NOT in Genesis mode
#   (empty)                           nothing could be read
# and gsm_verdict turns that word into pass (0) or fail (1). Only CaughtUp
# passes. Self-test: lib/test-gsm-check.sh.

# gsm_state_name <code> — 0/1/2 as both implementations number the states
# (dugite `dugite_gsm_state`, cardano-node `GSM.state`: 0 = PreSyncing,
# 1 = Syncing, 2 = CaughtUp). Anything else prints nothing.
gsm_state_name() {
    case "$1" in
        0) echo PreSyncing ;;
        1) echo Syncing ;;
        2) echo CaughtUp ;;
        *) ;;
    esac
}

# gsm_read_dugite_metrics — Prometheus text from a dugite-node on stdin.
#
# dugite publishes `dugite_gsm_state` (crates/dugite-node/src/metrics.rs). The
# gauge starts at 0 = PreSyncing and is written only by the Genesis status
# emitter, so in Praos mode it reads 0 forever and means nothing. The reader
# therefore also requires `dugite_consensus_mode 1` (1 = Genesis): a node that
# was not configured for Genesis must not have its inert gauge read as a state.
gsm_read_dugite_metrics() {
    local text mode code
    text="$(cat)"
    mode="$(printf '%s\n' "$text" | awk '$1 == "dugite_consensus_mode" { v = $2 } END { print v }')"
    code="$(printf '%s\n' "$text" | awk '$1 == "dugite_gsm_state" { v = $2 } END { print v }')"
    [ -n "$mode" ] || return 0
    if [ "$mode" != "1" ]; then
        echo not-genesis
        return 0
    fi
    gsm_state_name "$code"
}

# gsm_read_cardano_metrics — Prometheus text from a cardano-node on stdin.
#
# cardano-node's trace dispatcher exports the GSM state as the metric
# `GSM.state` ("The state of the Genesis State Machine. 0 = PreSyncing,
# 1 = Syncing, 2 = CaughtUp."), with the config's TraceOptionMetricsPrefix
# `cardano.node.metrics.` and the integer suffix `_int`, as the devnet's other
# cardano-node metrics are named (cardano_node_metrics_blockNum_int). The
# metric and its 0/1/2 values are in ouroboros-consensus 5.5.0.0's tracing
# library (Ouroboros/Consensus/Tracing/Consensus.hs, the TraceGsmEvent
# instance), the version cardano-node 11.2.4 pins. The exported Prometheus name
# has not been observed on a live 11.2.4 node, so the bare name without `_int`
# is accepted too.
gsm_read_cardano_metrics() {
    local code
    code="$(awk '$1 == "cardano_node_metrics_GSM_state_int" || $1 == "cardano_node_metrics_GSM_state" { v = $2 } END { print v }')"
    # Gauges may be printed as floats ("2.0"); keep the integer part.
    gsm_state_name "${code%%.*}"
}

# gsm_read_cardano_log — a cardano-node log on stdin. Fallback for when the
# metric is not exported: the LAST GSM trace event decides. The event names are
# ouroboros-consensus' TraceGsmEvent constructors, which the same instance
# writes as the event's "kind" field. The mapping is that instance's own
# metric mapping; in particular LeaveCaughtUp sets GSM.state to 0 (PreSyncing).
gsm_read_cardano_log() {
    local last
    last="$(grep -oE 'GsmEvent(InitializedInCaughtUp|InitializedInPreSyncing|EnterCaughtUp|LeaveCaughtUp|PreSyncingToSyncing|SyncingToPreSyncing)' \
        | tail -n 1 || true)"
    case "$last" in
        GsmEventInitializedInCaughtUp|GsmEventEnterCaughtUp) echo CaughtUp ;;
        GsmEventPreSyncingToSyncing) echo Syncing ;;
        GsmEventInitializedInPreSyncing|GsmEventSyncingToPreSyncing|GsmEventLeaveCaughtUp) echo PreSyncing ;;
        *) ;;
    esac
}

# gsm_verdict <relay> <state-word> — the decision, applied once the window has
# elapsed. Prints one line naming the relay. Returns 0 only for CaughtUp.
#
#   CaughtUp     pass.
#   PreSyncing   fail: the Honest Availability Assumption never held.
#   Syncing      fail. A stuck dugite relay shows as Syncing, not PreSyncing:
#                on a fresh devnet the tip is recent, so dugite starts the GSM
#                in Syncing (the recent-tip startup path in gsm.rs), and while
#                the HAA does not hold, Syncing -> CaughtUp is blocked and the
#                tip is too young to regress to PreSyncing. A healthy relay
#                reaches CaughtUp as soon as every peer idles at the
#                producer's tip, which the window allows many times over.
#                Passing Syncing would pass exactly the failure this checks.
#   not-genesis  fail: the node was not running in Genesis mode, so the round
#                did not test what it claims to.
#   (empty)      fail: unmeasured is not a pass.
gsm_verdict() {
    local relay="$1" state="$2"
    case "$state" in
        CaughtUp)
            echo "PASS: $relay GSM state CaughtUp"
            return 0 ;;
        PreSyncing)
            echo "FAIL: $relay is still in PreSyncing after the window: the Honest Availability Assumption never held"
            return 1 ;;
        Syncing)
            echo "FAIL: $relay is still in Syncing after the window: it never reached CaughtUp"
            return 1 ;;
        not-genesis)
            echo "FAIL: $relay is not running in Genesis consensus mode"
            return 1 ;;
        "")
            echo "FAIL: $relay GSM state could not be read (unmeasured is not a pass)"
            return 1 ;;
        *)
            echo "FAIL: $relay GSM state '$state' is not a known state"
            return 1 ;;
    esac
}
