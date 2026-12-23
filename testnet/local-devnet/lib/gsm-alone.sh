# shellcheck shell=bash
# The readers and the verdict of gsm-alone-round.sh. Each node's behaviour is put
# into one line of words, and dugite's line must equal cardano-node's.

# gsm_dugite_states — a plain dugite log on stdin: the GSM states it went through,
# in order, as "PreSyncing,Syncing".
gsm_dugite_states() {
    sed -n \
        -e 's/.*Genesis mode enabled .* state=\([A-Za-z]*\).*/\1/p' \
        -e 's/.*Genesis: HAA satisfied, transitioning to Syncing.*/Syncing/p' \
        -e 's/.*Genesis: HAA lost, regressing to PreSyncing.*/PreSyncing/p' \
        -e 's/.*Genesis: all peers idle and no better candidate.*/CaughtUp/p' \
        -e 's/.*Genesis: tip stale, regressing to PreSyncing.*/PreSyncing/p' \
        | paste -s -d , -
}

# gsm_cardano_states — the same from a cardano-node log (ouroboros-consensus
# 5.5.0.0, Tracing/Consensus.hs, TraceGsmEvent).
gsm_cardano_states() {
    sed -n \
        -e 's/.*"kind":"GsmEventInitializedInCaughtUp".*/CaughtUp/p' \
        -e 's/.*"kind":"GsmEventInitializedInPreSyncing".*/PreSyncing/p' \
        -e 's/.*"kind":"GsmEventEnterCaughtUp".*/CaughtUp/p' \
        -e 's/.*"kind":"GsmEventLeaveCaughtUp".*/PreSyncing/p' \
        -e 's/.*"kind":"GsmEventPreSyncingToSyncing".*/Syncing/p' \
        -e 's/.*"kind":"GsmEventSyncingToPreSyncing".*/PreSyncing/p' \
        | paste -s -d , -
}

# forge_count <dugite|cardano> <plain log> <event> — lines of one forge event:
# ForgedBlock, AdoptedBlock, DidntAdoptBlock or NoLedgerView.
forge_count() {
    case "$1" in
        dugite) grep -cE " forge: Trace$3([: ]|$)" "$2" ;;
        cardano) grep -c "\"ns\":\"Forge\.Loop\.$3\"" "$2" ;;
    esac
}

# yes_no <count> — "yes" from 1 on.
yes_no() { if [ "$1" -ge 1 ]; then echo yes; else echo no; fi; }

# gsm_alone_verdict <fresh|old-tip> <dugite> <cardano>
#   fresh    "states=<list> now=<state> tip=<block, growing or unsettled>"
#   old-tip  "states=<list> now=<state> marker=<removed|kept> forged=<yes|no>
#             ledger-view=<yes|no> tip=<kept|moved>"
# A "?" stands for a value that could not be read. Prints one line, returns 0
# (pass), 1 (fail) or 3 (not measured).
gsm_alone_verdict() {
    local situation="$1" dugite="$2" cardano="$3"
    case "$dugite $cardano" in
        *"?"*)
            echo "INCONCLUSIVE: $situation: a value could not be read (dugite: $dugite; cardano-node: $cardano)"
            return 3 ;;
        *not-genesis*)
            echo "INCONCLUSIVE: $situation: dugite does not run in Genesis mode"
            return 3 ;;
    esac
    # cardano-node must have met the situation, or an equal dugite says nothing.
    if [ "$situation" = old-tip ]; then
        case "$cardano" in
            *" marker=kept "*)
                echo "INCONCLUSIVE: old-tip: cardano-node kept its marker: it did not find the marker, or the tip is not old (cardano-node: $cardano)"
                return 3 ;;
        esac
    fi
    if [ "$dugite" != "$cardano" ]; then
        echo "FAIL: $situation: dugite: $dugite; cardano-node: $cardano"
        return 1
    fi
    echo "PASS: $situation: both $dugite"
}
