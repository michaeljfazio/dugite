#!/usr/bin/env bash
# endorser-round.sh — endorser blocks and certificates of both sides, inside Dijkstra.
#
#   ./endorser-round.sh [seconds of load, 900]
#   DUGITE_BIN / DUGITE_CLI have to be built with protocol version 12.
#
# The devnet of two-forger-round.sh: dugite-bp makes blocks for pool 1 (60 % of the stake),
# cardano-bp for pool 2 (40 %), and a cardano-node that makes none follows both. Both pools have a
# BLS key, so both vote. A certificate needs 75 % of the stake (leiosQuorumStakeThreshold), more
# than either pool has: every certificate on the chain has votes of dugite and of cardano-node.
# More transactions come in than fit the blocks, so the forgers announce endorser blocks.
#
# Required, all read from the third node, which is a cardano-node:
#   - each side announces endorser blocks, and each side's blocks certify endorser blocks of its
#     own and of the other side: all four pairs are on the chain
#   - the ledger state of dugite and cardano-node is the same, byte for byte, in samples during the
#     round and in one after the last certificate; so is the whole UTxO set, which that reply
#     leaves out
#   - no node calls a block invalid, and all four have the same tip at the end
#
# Not covered: an endorser block that is not valid, or transactions in it that are not; withheld
# votes; and anything but payments in an endorser block (no scripts, certificates or votes).
#
# Exit 0 all passed, 1 a failure, 2 the devnet did not start.
set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")" || exit 2
SECONDS_OF_LOAD="${1:-900}"
export LD_START_PV=12
. ./lib/common.sh
require_oracle

FAILURES=0
ok()  { printf '\033[0;32m[PASS]\033[0m %s\n' "$*" | tee -a "$EVD/verdict.log"; }
bad() { printf '\033[0;31m[FAIL]\033[0m %s\n' "$*" | tee -a "$EVD/verdict.log"; FAILURES=$((FAILURES + 1)); }

./stop.sh >/dev/null 2>&1
if ! env LD_TWO_FORGERS=1 LD_VOTING_POOLS=1 LD_POOL2_STAKE_PCT=40 \
        LD_SHELLEY_SPEC_EXTRA="$PWD/config/spec/overlays/endorser-blocks.json" \
        LD_DIJKSTRA_SPEC_EXTRA="$PWD/config/spec/overlays/leios-periods.json" \
        ./setup.sh > "$LD_ROOT/.setup-endorser.log" 2>&1 || ! ./run.sh >> "$LD_ROOT/.setup-endorser.log" 2>&1; then
    tail -5 "$LD_ROOT/.setup-endorser.log" >&2; ./stop.sh >/dev/null 2>&1; exit 2
fi
. ./lib/common.sh   # setup.sh has changed the era that cardano-cli has to speak
. ./lib/ledger-state-parity.sh
. ./lib/expect-log-errors.sh
. ./lib/metrics.sh
set +e
EVD="${EVIDENCE_DIR:-$LD_EVIDENCE/endorser-$(date -u +%Y%m%dT%H%M%SZ)}"
mkdir -p "$EVD"; mv "$LD_ROOT/.setup-endorser.log" "$EVD/setup.log"
echo "evidence: $EVD"

SOCKS=("$LD_DUGITE_BP_SOCK" "$LD_RELAY_SOCK" "$LD_CARDANO_BP_SOCK" "$LD_CARDANO_ARBITER_SOCK")
LSP_DUGITE="$LD_DUGITE_BP_SOCK" LSP_CARDANO="$LD_CARDANO_ARBITER_SOCK" LSP_DIR="$EVD/ledger-state"
mkdir -p "$LSP_DIR"
tip() { timeout 20 cardano-cli query tip --testnet-magic "$LD_MAGIC" --socket-path "$1" 2>/dev/null | jq -r "$2 // empty"; }

# The first slot is 150 s after setup.sh in this mode.
for _ in $(seq 1 60); do
    [ "$(tip "$LD_CARDANO_ARBITER_SOCK" .block)" ] && [ "$(tip "$LD_DUGITE_BP_SOCK" .block)" ] && break; sleep 5
done
era="$(tip "$LD_DUGITE_BP_SOCK" .era) $(tip "$LD_CARDANO_ARBITER_SOCK" .era)"
if [ "$era" = "Dijkstra Dijkstra" ]; then ok "both nodes are in Dijkstra"; else bad "the eras are: $era"; fi

# same_tip <command> — runs it between two looks at one common tip; 1 if there is no such moment.
same_tip() {
    local a b
    for _ in $(seq 1 40); do
        a=$(tip "$LD_DUGITE_BP_SOCK" .hash); b=$(tip "$LD_CARDANO_ARBITER_SOCK" .hash)
        if [ -n "$a" ] && [ "$a" = "$b" ]; then
            "$@" || return 1
            [ "$(tip "$LD_DUGITE_BP_SOCK" .hash)" = "$a" ] && [ "$(tip "$LD_CARDANO_ARBITER_SOCK" .hash)" = "$a" ] && return 0
        fi
        sleep 1
    done
    return 1
}
both() { # <name> <query...>: the replies of both nodes
    local name="$1" d c; shift
    timeout 60 cardano-cli conway query "$@" --testnet-magic "$LD_MAGIC" --socket-path "$LD_DUGITE_BP_SOCK" > "$EVD/$name.dugite" 2>> "$EVD/query.log" & d=$!
    timeout 60 cardano-cli conway query "$@" --testnet-magic "$LD_MAGIC" --socket-path "$LD_CARDANO_ARBITER_SOCK" > "$EVD/$name.cardano-node" 2>> "$EVD/query.log"; c=$?
    wait "$d" && [ "$c" = 0 ]
}
equal() { # <name>: both replies are JSON with something in it, and the same
    jq -e 'length > 0' "$EVD/$1.dugite" >/dev/null && jq -e 'length > 0' "$EVD/$1.cardano-node" >/dev/null \
        && cmp <(jq -S . "$EVD/$1.dugite") <(jq -S . "$EVD/$1.cardano-node")
}

if same_tip both committee leios-committee && equal committee; then
    seats=$(jq '.currentLeiosCommittee | length' "$EVD/committee.cardano-node")
    if [ "$seats" = 2 ]; then ok "the same voting committee on both, with both pools"; else bad "the committee has $seats members, not 2"; fi
else
    bad "the voting committees differ or could not be read"
fi

# A batch is ready only when the split before it is in a block, 5 s on average: about 10
# transactions a second arrive, more than the blocks of 16 kB take between two leaders.
lib/tx-load.sh --socket "$LD_RELAY_SOCK" --seconds "$SECONDS_OF_LOAD" --rate 15 --outputs 200 \
    --out "$EVD/load" > "$EVD/load.log" 2>&1 & load=$!

# One sample a minute. Before the first epoch boundary cardano-node writes 0 for the deposits of
# genesis pools and dugite writes their sum, so the samples begin in epoch 1.
n=0
while kill -0 "$load" 2>/dev/null; do
    sleep 60
    e=$(tip "$LD_CARDANO_ARBITER_SOCK" .epoch)
    [ "${e:-0}" -ge 1 ] && { n=$((n + 1)); lsp_sample "$e" "sample$n"; }
done
wait "$load"; rc=$?
if [ "$rc" = 0 ]; then ok "load: $(tail -1 "$EVD/load.log")"; else bad "load: exit $rc, $(tail -1 "$EVD/load.log")"; fi

if forge_checks_on_time "$LD_DUGITE_BP_METRICS_PORT" > "$EVD/forge-checks.txt"; then
    ok "$(tail -1 "$EVD/forge-checks.txt")"
else
    bad "$(tail -1 "$EVD/forge-checks.txt") (forge-checks.txt)"
fi

# The pools drain; then the state after the last certificate is compared.
for _ in $(seq 1 60); do
    left=$(timeout 20 cardano-cli conway query tx-mempool info --testnet-magic "$LD_MAGIC" --socket-path "$LD_DUGITE_BP_SOCK" 2>/dev/null | jq -r .numberOfTxs)
    [ "$left" = 0 ] && break; sleep 5
done
if [ "$left" = 0 ]; then ok "the pool of dugite-bp is empty after the load"; else bad "dugite-bp still has ${left:-an unreadable number of} transactions in its pool after 300 s"; fi
if same_tip both utxo utxo --whole-utxo --output-json && equal utxo; then
    ok "the whole UTxO set is the same: $(jq length "$EVD/utxo.cardano-node") outputs"
else
    bad "the UTxO sets differ or could not be read at a common tip"
fi
lsp_sample "$(tip "$LD_CARDANO_ARBITER_SOCK" .epoch)" final
passed=$(awk -F'\t' '$3 == "PASS"' "$LSP_DIR/samples.tsv" | wc -l | tr -d ' ')
others=$(awk -F'\t' '$3 != "PASS"' "$LSP_DIR/samples.tsv" | wc -l | tr -d ' ')
red=$(awk -F'\t' '$3 != 0' "$LSP_DIR/red.tsv" | wc -l | tr -d ' ')
if [ "$passed" -ge 3 ] && [ "$others" = 0 ] && [ "$red" = 0 ]; then
    ok "the ledger state is the same byte for byte in $passed samples; a changed bit was noticed in each"
else
    bad "ledger state: $passed samples equal, $others not equal or not measured, $red red controls failed (ledger-state/samples.tsv)"
fi

# The chain as the cardano-node that makes no blocks has it.
for _ in $(seq 1 24); do
    hashes=$(for s in "${SOCKS[@]}"; do tip "$s" .hash; done | sort | uniq -c | awk '{print $1}')
    [ "$hashes" = 4 ] && break; sleep 5
done
if [ "$hashes" = 4 ]; then ok "all four nodes have the same tip"; else bad "the four nodes do not have one tip"; fi
python3 lib/endorser-blocks.py "$LD_STATE/cardano-arbiter.db" "$(tip "$LD_CARDANO_ARBITER_SOCK" .hash)" "$EVD/chain.tsv" \
    dugite="$(cat "$LD_KEYS/pool1/pool.id.hex")" cardano="$(cat "$LD_KEYS/pool2/pool.id.hex")" > "$EVD/certificates.txt" 2>> "$EVD/query.log"; rc=$?
cat "$EVD/certificates.txt"
if [ "$rc" = 0 ]; then ok "every certificate is for the endorser block of the block before"; else bad "reading the chain: exit $rc ($(tail -1 "$EVD/query.log"))"; fi
for side in dugite cardano; do
    a=$(awk -v s="$side" '$1 == "announced" && $2 == s { print $3 }' "$EVD/certificates.txt")
    if [ "${a:-0}" -ge 1 ]; then ok "$side announced $a endorser blocks"; else bad "$side announced no endorser block"; fi
    for other in dugite cardano; do
        c=$(awk -v s="$side" -v o="$other" '$1 == s && $2 == o { print $3 }' "$EVD/certificates.txt")
        if [ "${c:-0}" -ge 1 ]; then ok "$side certified $c endorser blocks of $other"; else bad "$side certified no endorser block of $other"; fi
    done
done

for log in cardano-bp cardano-arbiter; do
    i=$(grep -acE 'AddBlockValidation\.InvalidBlock|ForgedInvalidBlock' "$LD_LOGS/$log.log")
    if [ "$i" = 0 ]; then ok "$log called no block invalid"; else bad "$log: $i invalid-block events"; fi
done
for log in dugite-bp dugite-relay; do
    if assert_no_other_errors "$LD_LOGS/$log.log" 0 "$LD_ROOT/endorser-round.allowed-errors"; then
        ok "$log wrote no unexpected error"
    else
        bad "$log wrote errors that the round does not expect"
    fi
done

./stop.sh >/dev/null 2>&1
mkdir -p "$EVD/logs"; cp "$LD_LOGS"/*.log "$EVD/logs/"
echo "endorser round: $FAILURES failure(s), evidence in $EVD"
[ "$FAILURES" = 0 ]
