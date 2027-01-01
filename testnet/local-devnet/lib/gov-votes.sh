# shellcheck shell=bash
# What a round needs to get a governance action enacted: setup certificates, voting power behind
# drep-1, and the votes. Used by gov-enactment-round.sh and lib/key-deposit-fork.sh.
#
# Source it after lib/common.sh and tx-zoo/lib/tx-zoo-common.sh, in testnet/local-devnet. The caller
# has the functions ok and bad, and $ZOO_TMP; vote_all also needs $WA (the wallet that pays) and
# $ADDR (its address).

# delegate_votes_to_drep — put real stake behind drep-1.
#
# Uses the GENESIS stake delegators: their credentials are already registered
# on-chain (so no deposit or registration cert is needed) and they hold the
# entire delegated supply, which makes drep-1's share of the DRep distribution
# 100% — the only thing that matters, since the denominator is the total
# VOTE-delegated stake, not the total stake.
delegate_votes_to_drep() {
    local d="$LD_GENESIS/stake-delegators/delegator1"
    local drep="tx-zoo/state/keys/drep-1/drep.vkey"
    local tmp="$LD_STATE/gov-vote-deleg"
    mkdir -p "$tmp"
    [ -f "$d/staking.skey" ] || { bad "genesis delegator keys absent — DRep would have zero power"; return 1; }
    [ -f "$drep" ] || { bad "drep-1 vkey absent — run tx-zoo --setup first"; return 1; }

    # `create-testnet-data` funds a stake delegator at its BASE address
    # (payment + stake), not the enterprise one — the enterprise address holds
    # nothing. Checking only the enterprise address reported "no UTxO at the
    # genesis delegator address" against a wallet holding 1.35e15 lovelace.
    # Try both, largest first.
    local ent base addr txin=""
    cardano-cli conway address build --payment-verification-key-file "$d/payment.vkey" \
        --testnet-magic "$LD_MAGIC" --out-file "$tmp/ent.addr" 2>/dev/null
    cardano-cli conway address build --payment-verification-key-file "$d/payment.vkey" \
        --stake-verification-key-file "$d/staking.vkey" \
        --testnet-magic "$LD_MAGIC" --out-file "$tmp/base.addr" 2>/dev/null
    ent=$(cat "$tmp/ent.addr" 2>/dev/null)
    base=$(cat "$tmp/base.addr" 2>/dev/null)
    for a in "$base" "$ent"; do
        [ -z "$a" ] && continue
        txin=$(cardano-cli conway query utxo --testnet-magic "$LD_MAGIC" --socket-path "$LD_RELAY_SOCK" \
                 --address "$a" --output-json 2>/dev/null \
               | jq -r 'to_entries | max_by(.value.value.lovelace) | .key // empty')
        [ -n "$txin" ] && { addr="$a"; break; }
    done
    [ -z "$txin" ] && { bad "no UTxO at either genesis delegator address (base=$base ent=$ent)"; return 1; }
    # Spend change back to whichever address actually funded us.

    cardano-cli conway stake-address vote-delegation-certificate \
        --stake-verification-key-file "$d/staking.vkey" \
        --drep-verification-key-file "$drep" \
        --out-file "$tmp/vote.cert" 2>"$tmp/err" || { bad "vote-delegation cert build failed: $(tail -2 "$tmp/err")"; return 1; }

    cardano-cli conway transaction build --testnet-magic "$LD_MAGIC" --socket-path "$LD_RELAY_SOCK" \
        --tx-in "$txin" --change-address "$addr" \
        --certificate-file "$tmp/vote.cert" --out-file "$tmp/raw" 2>>"$tmp/err" \
    && cardano-cli conway transaction sign --tx-body-file "$tmp/raw" \
        --signing-key-file "$d/payment.skey" --signing-key-file "$d/staking.skey" \
        --testnet-magic "$LD_MAGIC" --out-file "$tmp/signed" 2>>"$tmp/err" \
    && cardano-cli conway transaction submit --testnet-magic "$LD_MAGIC" \
        --socket-path "$LD_RELAY_SOCK" --tx-file "$tmp/signed" >/dev/null 2>>"$tmp/err" \
    || { bad "vote-delegation submit failed: $(tail -3 "$tmp/err" | tr '\n' ' ')"; return 1; }

    ok "genesis delegator1 stake vote-delegated to drep-1"
    sleep 8
    return 0
}

# 04a and 05a exit 0 when their tx is not included, so the row they record decides.
setup_cert() {
    local csv="$ZOO_TMP/setup-cert.csv" row
    rm -f "$csv"
    ZOO_SOCKET="$LD_RELAY_SOCK" ZOO_RESULTS_CSV="$csv" bash "./tx-zoo/$1" 2>&1 | tail -2
    row=$(tail -n 1 "$csv" 2>/dev/null)
    case "$row" in
        *,PASS,*|*,SKIP,*,already-registered) ;;
        *) bad "setup certificate $1 failed: ${row:-no result row}" ;;
    esac
}


# vote_all <action-id> <tag> [roles]
#
# roles defaults to "drep,cc" — NOT "drep,spo,cc". Voter eligibility is
# per-action-type and a disallowed voter is a HARD phase-1 rejection
# (DisallowedVoters), not a vote that is merely uncounted, so including an
# ineligible role kills the whole vote transaction and every eligible vote in
# it. Per Governance/Internal.hs:
#
#   action               SPO   CC    DRep
#   NoConfidence         yes   NO    yes
#   UpdateCommittee      yes   NO    yes
#   NewConstitution      NO    yes   yes
#   HardForkInitiation   yes   yes   yes
#   ParameterChange      only-if-SecurityGroup   yes   yes
#   TreasuryWithdrawals  NO    yes   yes
#   InfoAction           yes   yes   yes
#
# Learned the hard way: this round submitted DRep+SPO+CC on a
# TreasuryWithdrawals and cardano-node rejected the transaction outright with
# DisallowedVoters (StakePoolVoter ...) — which is exactly what tx-zoo 14c
# asserts, so the harness was contradicting its own test.
vote_all() {
    local action_id="$1" tag="$2" roles="${3:-drep,cc}"
    local tx="${action_id%#*}" ix="${action_id#*#}"
    local votes=() signs=()
    local D="tx-zoo/state/keys/drep-1"
    if [[ ",$roles," == *",drep,"* ]]; then
        cardano-cli conway governance vote create --yes \
            --governance-action-tx-id "$tx" --governance-action-index "$ix" \
            --drep-verification-key-file "$D/drep.vkey" \
            --out-file "$ZOO_TMP/$tag-drep.vote" 2>/dev/null \
            && { votes+=(--vote-file "$ZOO_TMP/$tag-drep.vote"); signs+=(--signing-key-file "$D/drep.skey"); }
    fi
    if [[ ",$roles," == *",spo,"* ]]; then
        cardano-cli conway governance vote create --yes \
            --governance-action-tx-id "$tx" --governance-action-index "$ix" \
            --cold-verification-key-file "$LD_KEYS/pool1/cold.vkey" \
            --out-file "$ZOO_TMP/$tag-spo.vote" 2>/dev/null \
            && { votes+=(--vote-file "$ZOO_TMP/$tag-spo.vote"); signs+=(--signing-key-file "$LD_KEYS/pool1/cold.skey"); }
    fi
    local CC="tx-zoo/state/keys/cc-2"
    if [[ ",$roles," == *",cc,"* ]] && [ -s "$CC/cc-hot.vkey" ]; then
        cardano-cli conway governance vote create --yes \
            --governance-action-tx-id "$tx" --governance-action-index "$ix" \
            --cc-hot-verification-key-file "$CC/cc-hot.vkey" \
            --out-file "$ZOO_TMP/$tag-cc.vote" 2>/dev/null \
            && { votes+=(--vote-file "$ZOO_TMP/$tag-cc.vote"); signs+=(--signing-key-file "$CC/cc-hot.skey"); }
    fi
    [ ${#votes[@]} -eq 0 ] && { echo "  no votes could be created"; return 1; }

    local u; u=$(cardano-cli conway query utxo --testnet-magic "$LD_MAGIC" \
        --socket-path "$LD_RELAY_SOCK" --address "$ADDR" --output-json 2>/dev/null \
        | jq -r 'to_entries|sort_by(-.value.value.lovelace)|.[0].key // empty')
    if ! cardano-cli conway transaction build --testnet-magic "$LD_MAGIC" \
            --socket-path "$LD_RELAY_SOCK" --tx-in "$u" --change-address "$ADDR" \
            "${votes[@]}" --out-file "$ZOO_TMP/$tag-votes.raw" 2>"$ZOO_TMP/$tag-build.err"; then
        echo "  vote BUILD failed: $(grep -m1 -E 'Error|Failure' "$ZOO_TMP/$tag-build.err" | cut -c1-180)"
        return 1
    fi
    cardano-cli conway transaction sign --testnet-magic "$LD_MAGIC" \
        --tx-body-file "$ZOO_TMP/$tag-votes.raw" \
        --signing-key-file "$WA/payment.skey" "${signs[@]}" \
        --out-file "$ZOO_TMP/$tag-votes.signed" 2>"$ZOO_TMP/$tag-sign.err" || {
            echo "  vote SIGN failed: $(head -1 "$ZOO_TMP/$tag-sign.err" | cut -c1-180)"; return 1; }
    if ! SUBV=$(cardano-cli conway transaction submit --testnet-magic "$LD_MAGIC" \
            --socket-path "$LD_RELAY_SOCK" --tx-file "$ZOO_TMP/$tag-votes.signed" 2>&1); then
        echo "  vote SUBMIT rejected: $(echo "$SUBV" | grep -m1 -E 'Error|Failure' | cut -c1-180)"
        return 1
    fi
    echo "  cast ${#votes[@]} vote(s) on $action_id"
    return 0
}
