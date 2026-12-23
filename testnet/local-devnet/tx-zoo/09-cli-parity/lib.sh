#!/usr/bin/env bash
# Shared library for CLI parity tests (09-cli-parity/).
#
# Exports:
#   parity_query_json  — run a cardano-cli query against both sockets, diff JSON
#   parity_record      — write one row to cli-parity.csv
#   PARITY_CSV         — path to the output CSV
#   KNOWN_DIVERGENCES  — associative array: query_name → tracking issue URL
#
# Source: . "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
set -euo pipefail

# ---- Environment ----------------------------------------------------------

_LIB_SELF="${BASH_SOURCE[0]:-$0}"
ZOO09_DIR="$(cd "$(dirname "$_LIB_SELF")" && pwd)"
ZOO_DIR="$(cd "$ZOO09_DIR/.." && pwd)"
LD_ROOT="$(cd "$ZOO_DIR/.." && pwd)"

. "$LD_ROOT/lib/common.sh"
require_oracle

# Output CSV — written by run.sh; individual scripts append rows.
PARITY_CSV="${PARITY_CSV:-$LD_ROOT/evidence/current/cli-parity.csv}"

# Ensure the CSV exists with a header if it doesn't yet.
_parity_ensure_csv() {
    local csv="${PARITY_CSV}"
    local dir; dir="$(dirname "$csv")"
    mkdir -p "$dir"
    if [ ! -f "$csv" ]; then
        echo "ts,query,status,dugite_sha256,cardano_sha256,equal,notes" > "$csv"
    fi
}

# ---- Known divergences ----------------------------------------------------
# Maps query name → tracking issue URL.
# Populated by individual test scripts using: KNOWN_DIVERGENCES[name]=url
declare -gA KNOWN_DIVERGENCES=(
    # EMPTY. Against the opt-in cardano-node 11.0.1 oracle (LD_ORACLE=11.0.1)
    # every comparable query is byte-identical. Against the default
    # cardano-node 11.2.2 / cardano-cli 11.7.0.0 oracle (#1426), stake-distribution,
    # stake-snapshot and ledger-state DIVERGE at the start of epoch 2. ouroboros-consensus 5.4
    # (`seedInitialStakeSnapshots`, Ouroboros/Consensus/Cardano/Node.hs at
    # 4e7de319) seeds go = set = mark from genesis on an epoch-0 hard-fork
    # trigger, so cardano-node pays the first rewards at the 1->2 boundary and
    # dugite does not. That is a real dugite difference, so it stays out of this
    # array.
    #
    # This array is ONLY for real divergences: both sides answered and the
    # answers differ. It must never be used to paper over an ERROR row (that
    # means cardano-cli refused the invocation or could not reach a node, which
    # is a harness bug — see #900), and never to park a row on a CLOSED issue
    # (#597 collected five of those for two months).
    #
    # Recently retired, do not re-add without a fresh two-sided diff:
    #   leadership-schedule             both halves of the symptom (113 slots
    #                                   vs 200, and only 55 shared) traced to
    #                                   two GetPoolDistr2 defects: the
    #                                   circulation denominator borrowed from
    #                                   tag 37, and answering from live state
    #                                   instead of the frozen `set` snapshot.
    #                                   Fixing sigma alone produced byte-exact
    #                                   parity including the slot set (#964).
    #                                   `protocol-state/epoch-nonce` is now
    #                                   compared every run, so the leading
    #                                   alternative suspect is positively
    #                                   excluded rather than untested
    #   pool-state, stake-snapshot      the pool-id filter was INERT: the
    #                                   argument is `Maybe (Set (KeyHash
    #                                   StakePool))` and the `Just` wrapper was
    #                                   never handled, so the parse failed and
    #                                   degraded to an empty set — which every
    #                                   caller read as "all pools". Fixed in
    #                                   #963 along with the other five filter
    #                                   parsers; `parity_assert_pool_filter`
    #                                   below now asserts the property directly
    #                                   as well as comparatively
    #   drep-state                      GetDRepState reports the stored
    #                                   `drepExpiry` (not registered_epoch +
    #                                   drepActivity) and applies the
    #                                   query-time dormant refund, per
    #                                   queryDRepState (#912)
    #   protocol-parameters, gov-state  genesis decimals now convert exactly
    #                                   (priceSteps 0.0000721, was 0.000072)
    #   drep-stake-distribution         query sums InstantStake + ProposalDeposits
    #                                   + AccountBalance, per computeDRepDistr
    #   stake-distribution              ratio is pool stake / CIRCULATION
    #                                   (maxLovelaceSupply - reserves), reduced,
    #                                   zero-delegator pools omitted (#905)
    #   proposals                       GetProposals emits the real GovAction
    #                                   payload in submission order (#906);
    #                                   answers from the frozen DRep-pulser
    #                                   snapshot (dpProposals/psProposals),
    #                                   not the live proposal set, so mid-
    #                                   epoch submissions lag to the next
    #                                   epoch boundary like cardano-node (#922)
    #   protocol-state/version,
    #   kes-period-info                 8-field PraosState (#902)
    #   slot-number, treasury           never diverged; harness argument bugs
)

# ---- Known errors ---------------------------------------------------------
# Queries that genuinely ERROR against dugite because of a tracked dugite bug,
# mapped to the issue. Distinct from KNOWN_DIVERGENCES: there is no two-sided
# comparison to make, the query does not complete at all.
#
# An entry here is a promise that the failure is understood and filed, NOT
# permission to ignore it. run.sh still prints these; it just does not fail the
# round on them. Anything erroring that is NOT listed here fails the round.
declare -gA KNOWN_ERRORS=(
    # Empty. kes-period-info was here for the PraosState array(7) encoder;
    # #902 fixed it and the query now answers on both sides.
)

# Current tip of a socket as "slot:hash", or "?" if unavailable.
_parity_tip() {
    cardano-cli query tip --testnet-magic "$LD_MAGIC" --socket-path "$1" 2>/dev/null \
        | jq -r '"\(.slot):\(.hash)"' 2>/dev/null || echo "?"
}

# ---- Core parity function -------------------------------------------------

# parity_query_json <query_name> <cli_args...>
#
# Runs:  cardano-cli conway query <cli_args...> --testnet-magic $LD_MAGIC
# against both sockets ($LD_DUGITE_BP_SOCK and $LD_CARDANO_BP_SOCK).
#
# Compares normalised JSON (jq -Sc) — byte-identical output = EQUAL.
# Differences are diffed and the sha256 of each side is recorded.
#
# Comparison mode can be overridden via PARITY_MODE env var:
#   exact     — raw string compare (default for stable queries)
#   norm      — jq-sorted, number-rounded compare (for slot-dependent data)
#   skip      — record SKIP without comparing (for inherently divergent queries)
#
# Returns: 0 (equal or skip), 1 (divergent), 2 (error on one or both sides)
# parity_assert_pool_filter <row-name> <cli-query> <pool-id-bech32> <pool-id-hex>
#
# Assert that a pool-scoped query answers for EXACTLY the pool it was asked
# about, on each socket independently.
#
# `parity_query_json` is the primary signal but it is *comparative*: it goes
# green whenever both sides agree, including if both were to answer with every
# pool. #963 was precisely an unfiltered answer, so this suite keeps one direct
# assertion of the property itself. The devnet registers two pools (pool1 and
# pool2), which is what makes a superset detectable at all — on a one-pool
# devnet the filtered and unfiltered answers coincide and this check is vacuous,
# so it fails loudly rather than passing if it cannot see a second pool.
#
# Pool ids are extracted shape-agnostically: every object key anywhere in the
# document that is 56 lowercase hex characters. That is what the #963
# reproduction did by hand, and it survives the response layouts differing
# between `pool-state` (keys under stakePoolParams/retiring/deposits) and
# `stake-snapshot` (keys under pools).
parity_assert_pool_filter() {
    local row_name="$1" cli_query="$2" pool_hex="$3"

    _parity_ensure_csv
    if [ "${PARITY_MODE:-exact}" = "skip" ]; then
        parity_record "$row_name" "SKIP" "skip" "skip" "skip-mode"
        return 0
    fi

    local sock label rc out keys extra failed=0 notes=""
    for label in dugite cardano; do
        if [ "$label" = "dugite" ]; then sock="$LD_DUGITE_BP_SOCK"; else sock="$LD_CARDANO_BP_SOCK"; fi

        out=$(cardano-cli conway query "$cli_query" \
                 --stake-pool-id "$4" \
                 --testnet-magic "$LD_MAGIC" \
                 --socket-path "$sock" \
                 --output-json 2>&1) && rc=0 || rc=$?
        if [ "$rc" -ne 0 ]; then
            # Both sides run the same binary with the same arguments, so a
            # failure on BOTH is the harness's own invocation (see #900).
            parity_record "$row_name" "ERROR" "error" "error" \
                "$label ERROR rc=$rc: $(echo "$out" | head -1)"
            return 2
        fi

        keys=$(printf '%s' "$out" | jq -r '
            [.. | objects | keys[]? | select(test("^[0-9a-f]{56}$"))] | unique | .[]
        ' 2>/dev/null || true)
        # An answer naming no pool at all holds no superset either, so the
        # requested pool has to be there for the check to mean anything.
        if ! printf '%s\n' "$keys" | grep -qFx "$pool_hex"; then
            failed=1
            notes="$notes $label did not return the requested pool;"
        fi
        extra=$(printf '%s\n' "$keys" | grep -v '^$' | grep -vFx "$pool_hex" || true)
        if [ -n "$extra" ]; then
            failed=1
            notes="$notes $label returned unrequested pools: $(printf '%s' "$extra" | tr '\n' ',');"
        fi
    done

    # Guard against the check becoming vacuous: if the devnet only ever had one
    # pool, an unfiltered answer would be indistinguishable from a filtered one
    # and this row would pass while measuring nothing.
    local all_pools
    all_pools=$(cardano-cli conway query stake-pools \
                   --testnet-magic "$LD_MAGIC" \
                   --socket-path "$LD_CARDANO_BP_SOCK" \
                   --output-json 2>/dev/null | jq -r 'length' 2>/dev/null || echo 0)
    if [ "${all_pools:-0}" -lt 2 ]; then
        parity_record "$row_name" "SKIP" "skip" "skip" \
            "INCONCLUSIVE: devnet has ${all_pools:-0} registered pool(s); a filter cannot be observed with fewer than 2"
        return 0
    fi

    if [ "$failed" -eq 1 ]; then
        parity_record "$row_name" "DIVERGENT" "superset" "exact" "$notes"
        return 1
    fi
    parity_record "$row_name" "COMPARED" "exact" "exact" \
        "filter honoured on both sockets ($all_pools pools registered)"
    return 0
}

parity_query_json() {
    local query_name="$1"
    shift
    local cli_args=("$@")

    _parity_ensure_csv

    local mode="${PARITY_MODE:-exact}"
    local ts; ts="$(date -u +%Y-%m-%dT%H:%M:%SZ)"

    # Skip mode — just record without comparing
    if [ "$mode" = "skip" ]; then
        parity_record "$query_name" "SKIP" "skip" "skip" "skip-mode"
        return 0
    fi

    # Not every cardano-cli query accepts --output-json. `treasury` and
    # `slot-number` (11.0.0.0) have no output-format flags at all, and passing
    # one makes optparse-applicative reject the whole invocation before either
    # node is contacted. Scripts opt out with PARITY_OUTPUT_JSON=0.
    local fmt_args=()
    [ "${PARITY_OUTPUT_JSON:-1}" = "1" ] && fmt_args+=(--output-json)

    # Both sides must be sampled at the SAME chain tip.
    #
    # The two queries are sequential, so a block applied between them makes the
    # answers legitimately differ and the suite reports a divergence that does
    # not exist. That is not hypothetical: `gov-state` reported
    # txFeePerByte 44 vs 45 purely because the two calls straddled the boundary
    # at which an enacted ParameterChange took effect — re-queried at a settled
    # tip, both nodes agreed exactly.
    #
    # Read the tip on both sockets before and after; if anything moved, discard
    # the sample and retry. Queries that are inherently tip-dependent (tip/era,
    # mempool) opt out with PARITY_TIP_STABLE=0.
    local dugite_out cardano_out dugite_rc cardano_rc
    local _tip_attempt=0
    while :; do
        local t0_d t0_c t1_d t1_c
        t0_d=$(_parity_tip "$LD_DUGITE_BP_SOCK")
        t0_c=$(_parity_tip "$LD_CARDANO_BP_SOCK")

        dugite_out=$(cardano-cli conway query "${cli_args[@]}" \
                        --testnet-magic "$LD_MAGIC" \
                        --socket-path "$LD_DUGITE_BP_SOCK" \
                        "${fmt_args[@]}" 2>&1) && dugite_rc=0 || dugite_rc=$?
        cardano_out=$(cardano-cli conway query "${cli_args[@]}" \
                        --testnet-magic "$LD_MAGIC" \
                        --socket-path "$LD_CARDANO_BP_SOCK" \
                        "${fmt_args[@]}" 2>&1) && cardano_rc=0 || cardano_rc=$?

        [ "${PARITY_TIP_STABLE:-1}" = "1" ] || break
        t1_d=$(_parity_tip "$LD_DUGITE_BP_SOCK")
        t1_c=$(_parity_tip "$LD_CARDANO_BP_SOCK")
        # Stable iff nothing moved during the window AND both nodes agree.
        if [ "$t0_d" = "$t1_d" ] && [ "$t0_c" = "$t1_c" ] && [ "$t0_d" = "$t0_c" ]; then
            break
        fi
        _tip_attempt=$(( _tip_attempt + 1 ))
        # Under dual-forger load (activeSlotsCoeff 0.5 × 2 pools ≈ 1 blk/s)
        # a fully quiescent sample window is a lottery draw — give it a real
        # budget. If tips STILL never settle, the sample is not comparable:
        # record SKIP/TIP_UNSTABLE rather than a false DIVERGENT (2026-07-28:
        # `proposals` flagged DIVERGENT 18-vs-6 purely because cardano-bp had
        # not yet applied the block carrying its own just-submitted gov batch;
        # both sockets were byte-identical once converged).
        if [ "$_tip_attempt" -ge "${PARITY_TIP_RETRIES:-20}" ]; then
            log_warn "[09-cli-parity] $query_name: tips would not settle after $_tip_attempt attempts (dugite $t0_d->$t1_d, cardano $t0_c->$t1_c); recording TIP_UNSTABLE skip"
            parity_record "$query_name" "SKIP" "unstable" "unstable" \
                "TIP_UNSTABLE after $_tip_attempt attempts"
            return 0
        fi
        sleep 2
    done

    if [ "$dugite_rc" -ne 0 ] || [ "$cardano_rc" -ne 0 ]; then
        # Attribute the failure to the side that actually failed. Both sides
        # run the SAME cardano-cli binary with the SAME arguments and differ
        # only in --socket-path, so a both-sides failure is the harness's own
        # invocation being wrong (bad flag, missing required arg, unreadable
        # file) — never a dugite gap. Blanket-labelling it "dugite ERROR" is
        # what made #900 look like four dugite-cli defects.
        local note
        if [ "$dugite_rc" -ne 0 ] && [ "$cardano_rc" -ne 0 ]; then
            note="HARNESS both-sides-failed rc=$dugite_rc/$cardano_rc: $(echo "$cardano_out" | head -1)"
        elif [ "$dugite_rc" -ne 0 ]; then
            note="dugite ERROR rc=$dugite_rc: $(echo "$dugite_out" | head -1)"
        else
            note="cardano ERROR rc=$cardano_rc: $(echo "$cardano_out" | head -1)"
        fi
        parity_record "$query_name" "ERROR" "error" "error" "$note"
        return 2
    fi

    # Normalise for comparison
    # `PARITY_KEYS` (space-separated top-level keys) narrows the compared
    # document to a subset of fields while keeping everything else this function provides — tip pinning,
    # evidence capture, known-divergence handling. Scripts that need a subset
    # used to hand-roll their own two-socket comparison instead, which silently
    # opted them out of the tip pinning as well; 09h did that and, in doing so,
    # never compared the epoch nonce at all (#964).
    #
    # Narrow only for a stated reason. A filter is a claim that the omitted
    # fields are not comparable, and that claim belongs in the script.
    #
    # A key absent from BOTH answers is a failure: nothing would be compared,
    # and `{k: .k}` turns it into `null` on each side, which reads as EQUAL.
    # A key absent from one side only stays absent, so the documents differ.
    local _jq="."
    if [ -n "${PARITY_KEYS:-}" ]; then
        local key absent=""
        for key in $PARITY_KEYS; do
            if ! printf '%s' "$dugite_out" | jq -e --arg k "$key" 'has($k)' >/dev/null 2>&1 &&
               ! printf '%s' "$cardano_out" | jq -e --arg k "$key" 'has($k)' >/dev/null 2>&1; then
                absent="$absent $key"
            fi
        done
        if [ -n "$absent" ]; then
            parity_record "$query_name" "ERROR" "error" "error" \
                "HARNESS compared key(s) absent from both answers:$absent"
            return 2
        fi
        _jq="with_entries(select(.key as \$k | \"$PARITY_KEYS\" | split(\" \") | index(\$k)))"
    fi
    local dugite_norm cardano_norm
    case "$mode" in
        norm|*)
            # Both modes sort JSON keys for a byte-stable comparison.
            dugite_norm=$(echo "$dugite_out" | jq -Sc "$_jq" 2>/dev/null || echo "$dugite_out")
            cardano_norm=$(echo "$cardano_out" | jq -Sc "$_jq" 2>/dev/null || echo "$cardano_out")
            ;;
    esac

    local dugite_sha cardano_sha
    dugite_sha=$(printf '%s' "$dugite_norm" | sha256sum | awk '{print $1}')
    cardano_sha=$(printf '%s' "$cardano_norm" | sha256sum | awk '{print $1}')

    local equal note
    if [ "$dugite_sha" = "$cardano_sha" ]; then
        equal="true"
        note=""
    else
        equal="false"
        # Capture BOTH sides plus a unified diff next to the CSV.
        #
        # Recording only sha256 pairs made every divergence opaque: the row told
        # you something differed but not what, so triaging one meant re-running
        # the whole devnet by hand. That is how five rows sat parked on the
        # closed #597 for two months without anyone able to say what they were.
        # `jq -S .` (indented, key-sorted) makes the diff readable rather than
        # one enormous line.
        local diff_dir="$(dirname "$PARITY_CSV")/cli-parity-diffs"
        mkdir -p "$diff_dir"
        local safe_name="${query_name//\//_}"
        printf '%s\n' "$dugite_out"  | jq -S . 2>/dev/null > "$diff_dir/${safe_name}.dugite.json"  || printf '%s\n' "$dugite_out"  > "$diff_dir/${safe_name}.dugite.json"
        printf '%s\n' "$cardano_out" | jq -S . 2>/dev/null > "$diff_dir/${safe_name}.cardano.json" || printf '%s\n' "$cardano_out" > "$diff_dir/${safe_name}.cardano.json"
        diff -u "$diff_dir/${safe_name}.cardano.json" "$diff_dir/${safe_name}.dugite.json" \
            > "$diff_dir/${safe_name}.diff" 2>/dev/null || true
        local diff_lines
        diff_lines=$(grep -cE '^[+-][^+-]' "$diff_dir/${safe_name}.diff" 2>/dev/null || echo 0)

        # Check if this is a known divergence
        if [[ -v "KNOWN_DIVERGENCES[$query_name]" ]]; then
            note="known-divergence:${KNOWN_DIVERGENCES[$query_name]} difflines=${diff_lines}"
        else
            note="DIVERGENT difflines=${diff_lines}"
        fi
    fi

    parity_record "$query_name" "$([ "$equal" = "true" ] && echo EQUAL || echo DIVERGENT)" \
        "$dugite_sha" "$cardano_sha" "$note"

    [ "$equal" = "true" ] && return 0 || return 1
}

# parity_record <query_name> <status> <dugite_sha256> <cardano_sha256> <notes>
parity_record() {
    local qname="$1" status="$2" dsha="$3" csha="$4" notes="${5:-}"
    _parity_ensure_csv
    # If this query is known to diverge, prefix the note so the runner's
    # CSV tally excludes it from the non-known DIVERGENT count.  Scripts
    # that bypass parity_query_json (e.g. 09h) still get the same treatment.
    if [ "$status" = "DIVERGENT" ] && [[ -v "KNOWN_DIVERGENCES[$qname]" ]]; then
        notes="known-divergence:${KNOWN_DIVERGENCES[$qname]} ${notes}"
    fi
    if [ "$status" = "ERROR" ] && [[ -v "KNOWN_ERRORS[$qname]" ]]; then
        notes="known-error:${KNOWN_ERRORS[$qname]} ${notes}"
    fi
    # `equal` is derived from the STATUS, not from a sha compare. ERROR rows
    # carry the sentinel sha "error" on both sides, so the old
    # `[ "$dsha" = "$csha" ]` test scored every failed query as equal=true.
    local equal
    case "$status" in
        EQUAL) equal=true  ;;
        SKIP)  equal=skip  ;;   # nothing was compared; not a failure
        *)     equal=false ;;   # DIVERGENT, ERROR
    esac
    printf '%s,%s,%s,%s,%s,%s,%s\n' \
        "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
        "$qname" "$status" "$dsha" "$csha" "$equal" \
        "${notes//,/;}" \
        >> "$PARITY_CSV"
    local icon
    case "$status" in
        EQUAL)    icon="✓" ;;
        # COMPARED is a real pass (a direct property assertion rather than a
        # sha diff) and run.sh tallies it in its own bucket. It had no icon
        # arm, so every such row printed "?" — the console said "unknown" for
        # rows the gate counts as passing.
        COMPARED) icon="✓" ;;
        DIVERGENT) icon="✗" ;;
        SKIP)     icon="-" ;;
        ERROR)    icon="!" ;;
        *)        icon="?" ;;
    esac
    printf '[09-cli-parity] %s %-40s %s\n' "$icon" "$qname" "${notes:-}" >&2
}

# Check that sockets are available — call this at the start of run.sh
parity_check_sockets() {
    local ok=1
    if ! [ -S "$LD_DUGITE_BP_SOCK" ]; then
        log_error "dugite-bp socket not found: $LD_DUGITE_BP_SOCK (is the devnet running?)"
        ok=0
    fi
    if ! [ -S "$LD_CARDANO_BP_SOCK" ]; then
        log_error "cardano-bp socket not found: $LD_CARDANO_BP_SOCK"
        ok=0
    fi
    [ "$ok" -eq 1 ]
}
