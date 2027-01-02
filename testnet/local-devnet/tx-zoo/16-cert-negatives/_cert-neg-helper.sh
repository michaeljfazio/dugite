#!/usr/bin/env bash
# Shared assertions for the certificate-level negative cases (#979).
#
# These exist because "both nodes rejected it" is a weaker statement than it
# looks. The bidirectional parity oracle scores a rejection whose REASON
# differs as CLASSDIFF, and a client cannot act on the wrong reason: it has no
# way to tell "you already registered that key" from "that pool does not
# exist". Every assertion here therefore names the Conway predicate-failure
# constructor it expects.
#
# Before #979 these all reached cardano-cli as
# `ConwayMempoolFailure "transaction validation failed"`, so a test that only
# checked for rejection passed while the wire form was wrong.

# expect_cert_rejection <name> <signed-tx> <expected-constructor> <reply> [<note>]
# The constructor is an extended regex: `A|B` for one that was renamed. <reply> is one for the bytes of
# the whole reply, as cardano-node 12.0.1 sent them (cert_reply for the certificates).
#
# Three outcomes, all distinct:
#   accepted            -> FAIL (dugite too lax)
#   rejected, named     -> PASS, if both nodes reply with the same bytes, and those are <reply>.
#                          Both replies are in the row.
#   rejected, different -> FAIL (reject-reason divergence)
expect_cert_rejection() {
    local name="$1" signed="$2" want="$3" reply="$4" note="${5:-}"
    local out rc
    out=$(cardano-cli conway transaction submit \
            --testnet-magic "$LD_MAGIC" --socket-path "$ZOO_SOCKET" \
            --tx-file "$signed" 2>&1) && rc=0 || rc=1

    if [ "$rc" -eq 0 ]; then
        zoo_fail "$name: ACCEPTED — expected rejection with $want"
        zoo_record "$name" FAIL "" "accepted-expected-$want"
        return 1
    fi
    # cardano-node has a constructor for every reason asked here. A reason that arrives as the text of
    # a MempoolFailure may contain the name all the same, so this comes before the look for the name.
    if grep -q 'MempoolFailure' <<<"$out"; then
        zoo_fail "$name: degraded to a MempoolFailure instead of $want (#979)"
        zoo_record "$name" FAIL "" "degraded-to-mempool-failure-want-$want"
        return 1
    fi
    local matched
    matched=$(echo "$out" | grep -oE "$want" | head -1 || true)
    if [ -n "$matched" ]; then
        local raw
        if ! raw=$(zoo_same_refusal "$signed" "$reply"); then
            zoo_fail "$name: rejected with $matched, but the replies are not equal or another refusal: $raw"
            zoo_record "$name" FAIL "" "replies-differ-or-not-$matched: $raw"
            return 1
        fi
        zoo_ok "$name: rejected with $matched${note:+ ($note)}: $raw"
        zoo_record "$name" PASS "" "rejected-$matched $raw"
        return 0
    fi
    local got
    got=$(echo "$out" | grep -oE '\(Conway[A-Za-z]*Failure[^)]*|[A-Za-z]+DELEG|[A-Za-z]*POOL' \
          | head -1 | tr -d ',' | cut -c1-110 || true)
    [ -z "$got" ] && got=$(echo "$out" | grep -m1 Error | tr -d ',' | cut -c1-110 || true)
    zoo_fail "$name: rejected, but as '${got}' not $want"
    zoo_record "$name" FAIL "" "rejected-wrong-reason-want-$want"
    return 1
}

# Build + sign a certificate-bearing tx without submitting.
# Prints the signed file path.
cert_build_signed() {   # cert_build_signed <name> <addr> <skey...> -- <build args...>
    local name="$1" addr="$2"; shift 2
    local skeys=()
    while [ "$1" != "--" ]; do skeys+=("$1"); shift; done
    shift
    local utxo raw signed
    utxo=$(zoo_largest_utxo "$addr") || return 1
    raw="$ZOO_BUILT/$name.raw"; signed="$ZOO_BUILT/$name.signed"
    cardano-cli conway transaction build \
        --testnet-magic "$LD_MAGIC" --socket-path "$ZOO_SOCKET" \
        --tx-in "${utxo%% *}" --change-address "$addr" \
        "$@" --out-file "$raw" >/dev/null 2> "$ZOO_LOGS/$name.err" || return 1
    local args=(--testnet-magic "$LD_MAGIC" --tx-body-file "$raw")
    local k
    for k in "${skeys[@]}"; do args+=(--signing-key-file "$k"); done
    cardano-cli conway transaction sign "${args[@]}" --out-file "$signed" >/dev/null || return 1
    printf '%s' "$signed"
}

# The reply to a certificate: the levels above CERT of the era, then <bytes of the CERT failure>.
cert_reply() {
    echo "^$(zoo_rule_of_era 82028182068182028201 8202818207818201820282008201)$1\$"
}
KEY_HASH='8200581c[0-9a-f]{56}'

# A stake account that the ledger has never seen: <path>.vkey, .skey and .addr.
cert_fresh_account() { # <path>
    cardano-cli conway stake-address key-gen \
        --verification-key-file "$1.vkey" --signing-key-file "$1.skey" || return 1
    cardano-cli conway stake-address build --stake-verification-key-file "$1.vkey" \
        --testnet-magic "$LD_MAGIC" --out-file "$1.addr"
}
