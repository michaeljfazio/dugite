#!/usr/bin/env bash
# Self test of lib/gsm-alone.sh.
set -uo pipefail
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/gsm-alone.sh"

failures=0
check() { # <want-exit> <situation> <dugite> <cardano>
    local want="$1" got out
    shift
    out=$(gsm_alone_verdict "$@")
    got=$?
    if [ "$got" = "$want" ]; then
        echo "ok   -> $got: $out"
    else
        echo "FAIL -> $got, want $want: $out"
        failures=$((failures + 1))
    fi
}
same() {
    if [ "$1" = "$2" ]; then echo "ok   read '$1'"; else
        echo "FAIL read '$1', want '$2'"
        failures=$((failures + 1))
    fi
}

S="states=PreSyncing,Syncing now=Syncing"
check 0 fresh "$S tip=39" "$S tip=39"
check 0 fresh "$S tip=growing" "$S tip=growing"
check 1 fresh "$S tip=40" "$S tip=39"
check 1 fresh "$S tip=growing" "$S tip=39"
check 1 fresh "states=Syncing now=Syncing tip=39" "$S tip=39"
check 1 fresh "states=PreSyncing,Syncing,CaughtUp now=CaughtUp tip=growing" "$S tip=39"
check 1 fresh "$S tip=unsettled" "$S tip=39"
check 3 fresh "$S tip=39" "$S tip=?"
check 3 fresh "$S tip=39" "states=? now=? tip=39"
check 3 fresh "states=PreSyncing now=not-genesis tip=39" "$S tip=39"
OLD="marker=removed forged=no ledger-view=no tip=kept"
check 0 old-tip "$S $OLD" "$S $OLD"
# The defect of the issue: the marker counts however old the tip is.
check 1 old-tip "states=CaughtUp now=CaughtUp marker=kept forged=no ledger-view=no tip=kept" "$S $OLD"
check 1 old-tip "$S marker=removed forged=yes ledger-view=yes tip=moved" "$S $OLD"
check 1 old-tip "$S marker=kept forged=no ledger-view=no tip=kept" "$S $OLD"
# Equal, but cardano-node did not meet the situation.
check 3 old-tip "$S marker=kept forged=no ledger-view=no tip=kept" "$S marker=kept forged=no ledger-view=no tip=kept"

# The GSM lines of a Genesis round.
same "$(gsm_dugite_states <<'L'
2026-12-23T13:57:44.081358Z  INFO dugite_ledger::state: Genesis: seeded initial stake/pool snapshot for cold-start leader election pools=1 delegations=20 total_pool_stake_ada=27000000000
2026-12-23T13:57:44.102313Z  INFO dugite_node::node: Genesis mode enabled — note: Genesis-specific peer selection is not yet implemented. The GSM provides basic state tracking (PreSyncing/Syncing/CaughtUp) and density-based peer disconnection. state=PreSyncing
2026-12-23T13:57:45.105019Z  INFO dugite_node::gsm: Genesis: HAA satisfied, transitioning to Syncing active_blp=5 min=5
2026-12-23T13:57:47.104255Z  INFO dugite_node::gsm: Genesis: all peers idle and no better candidate — CaughtUp selection_block_no=1
L
)" PreSyncing,Syncing,CaughtUp
same "$(gsm_cardano_states <<'L'
{"at":"2026-12-23T13:57:43.003112Z","ns":"Consensus.GSM.InitializedInPreSyncing","data":{"kind":"GsmEventInitializedInPreSyncing"},"sev":"Notice","thread":"32","host":"h"}
{"at":"2026-12-23T13:57:43.005401Z","ns":"Consensus.GSM.PreSyncingToSyncing","data":{"kind":"GsmEventPreSyncingToSyncing"},"sev":"Notice","thread":"32","host":"h"}
{"at":"2026-12-23T13:57:43.013077Z","ns":"Consensus.GSM.EnterCaughtUp","data":{"currentSelection":{"kind":"TipGenesis"},"kind":"GsmEventEnterCaughtUp","peerNumber":1},"sev":"Notice","thread":"32","host":"h"}
L
)" PreSyncing,Syncing,CaughtUp
same "$(gsm_cardano_states </dev/null)" ""

TMP=$(mktemp -d) || exit 1
trap 'rm -f "$TMP/dugite" "$TMP/cardano"; rmdir "$TMP"' EXIT
cat >"$TMP/dugite" <<'L'
2026-12-10T12:49:08.908074Z  INFO forge: TraceForgedBlock slot=4 block_no=2 block_hash=ce9f txs=0
2026-12-10T12:49:08.912489Z  INFO forge: TraceAdoptedBlock block_no=2 slot=4 block_hash=ce9f txs=0
2026-12-10T12:49:09.910023Z  INFO forge: TraceForgedBlock slot=5 block_no=3 block_hash=4c84 txs=0
2026-12-10T12:49:09.915251Z ERROR forge: TraceDidntAdoptBlock: forged block stored as fork, not selected slot=5 block_no=3 block_hash=4c84
2026-12-10T12:59:09.915251Z ERROR forge: TraceNoLedgerView: our chain is too far behind the clock to forecast a ledger view, so no block is forged until it catches up current_slot=900
L
cat >"$TMP/cardano" <<'L'
{"at":"2026-12-23T13:37:08.002779Z","ns":"Forge.Loop.ForgedBlock","data":{"block":"e33d","blockNo":0,"blockPrev":"GenesisHash","kind":"TraceForgedBlock","slot":1},"sev":"Info","thread":"43","host":"h"}
{"at":"2026-12-23T13:37:08.003773Z","ns":"Forge.Loop.DidntAdoptBlock","data":{"kind":"TraceDidntAdoptBlock","slot":1},"sev":"Error","thread":"43","host":"h"}
L
same "$(forge_count dugite "$TMP/dugite" ForgedBlock)" 2
same "$(forge_count dugite "$TMP/dugite" DidntAdoptBlock)" 1
same "$(forge_count dugite "$TMP/dugite" NoLedgerView)" 1
same "$(forge_count cardano "$TMP/cardano" ForgedBlock)" 1
same "$(forge_count cardano "$TMP/cardano" DidntAdoptBlock)" 1
same "$(forge_count cardano "$TMP/cardano" NoLedgerView)" 0

[ "$failures" = 0 ] || exit 1
echo "ALL PASS"
