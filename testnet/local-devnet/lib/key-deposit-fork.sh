# shellcheck shell=bash
# fork-depth-round.sh --key-deposit: the fork goes across the epoch boundary that enacts a new
# keyDeposit, and both sides register and deregister stake credentials after it.
#
#   before the fork   the credentials old-1 and old-2 are registered with the old deposit, and a
#                     ParameterChange (keyDeposit + 1 ada) has the votes of the DRep and the CC
#   common block      60 slots before the boundary that enacts it
#   dugite-bp's fork  registers fork-1 (new deposit), deregisters old-1 (the old deposit back)
#   cardano-bp's fork registers fork-2 (new deposit), deregisters old-2 (the old deposit back)
#   after the switch  the followers have to have cardano-bp's: old-1 back with the old deposit,
#                     fork-2 with the new one, neither old-2 nor fork-1
#
# Sourced by fork-depth-round.sh, whose functions say, tip, sig and nothing_measured it uses.

. ./tx-zoo/lib/tx-zoo-common.sh
. ./lib/gov-votes.sh
. ./lib/ledger-state-parity.sh
set +e
KD_FAILED=0
ok()  { say "PASS: $*"; }
bad() { say "FAIL: $*"; KD_FAILED=1; }
WA="tx-zoo/state/keys/wallet-a"
ZOO_TMP="$EVID/key-deposit"; mkdir -p "$ZOO_TMP"

kd_query() { timeout 20 cardano-cli conway query "$@" --testnet-magic "$LD_MAGIC" 2>/dev/null; }
kd_slot() { kd_query tip --socket-path "$1" | jq -r '.slot // empty'; }
kd_wait_slot() { # <socket> <slot>
    local s
    while :; do s=$(kd_slot "$1"); [ -n "$s" ] && [ "$s" -ge "$2" ] && return 0; sleep 1; done
}
kd_deposit() { # <socket> <name>: the deposit of that credential, or "none"
    kd_query stake-address-info --socket-path "$1" --address "$(cat "$ZOO_TMP/$2.addr")" \
        | jq -r 'if length == 0 then "none" else .[0].stakeRegistrationDeposit end'
}
kd_key_deposit() { kd_query protocol-parameters --socket-path "$1" | jq -r '.stakeAddressDeposit // empty'; }

# kd_tx <socket> <paying key> <its address> <name> <last slot or -> <signing key...> -- <build args...>
kd_tx() {
    local sock="$1" skey="$2" addr="$3" name="$4" until="$5" in keys=() limit=()
    shift 5
    while [ "$1" != -- ]; do keys+=(--signing-key-file "$1"); shift; done; shift
    [ "$until" = - ] || limit=(--invalid-hereafter "$until")
    in=$(kd_query utxo --socket-path "$sock" --address "$addr" --output-json \
        | jq -r 'to_entries | max_by(.value.value.lovelace) | .key // empty')
    timeout 30 cardano-cli conway transaction build --testnet-magic "$LD_MAGIC" --socket-path "$sock" \
        --tx-in "$in" --change-address "$addr" "$@" ${limit[@]+"${limit[@]}"} --witness-override $((1 + ${#keys[@]} / 2)) \
        --out-file "$ZOO_TMP/$name.raw" >> "$ZOO_TMP/tx.log" 2>&1 \
    && cardano-cli conway transaction sign --testnet-magic "$LD_MAGIC" --tx-body-file "$ZOO_TMP/$name.raw" \
        --signing-key-file "$skey" ${keys[@]+"${keys[@]}"} --out-file "$ZOO_TMP/$name.signed" >> "$ZOO_TMP/tx.log" 2>&1 \
    && timeout 30 cardano-cli conway transaction submit --testnet-magic "$LD_MAGIC" --socket-path "$sock" \
        --tx-file "$ZOO_TMP/$name.signed" >> "$ZOO_TMP/tx.log" 2>&1
}

kd_cert() { # <registration|deregistration> <name> <deposit>
    cardano-cli conway stake-address "$1-certificate" --stake-verification-key-file "$ZOO_TMP/$2.vkey" \
        --key-reg-deposit-amt "$3" --out-file "$ZOO_TMP/$2.$1.cert"
}

# Everything up to 60 slots before the boundary. Sets KD_BOUNDARY, KD_OLD and KD_NEW.
kd_prepare() {
    local n length slot epoch action txid
    zoo_anchor_start || die "the anchor web server did not start"
    sleep 30
    ./tx-zoo/run-all.sh --setup > "$ZOO_TMP/zoo-setup.log" 2>&1 || die "zoo setup failed"
    ADDR=$(cat "$WA/payment-stake.addr")
    setup_cert 04-stake/04a-stake-register.sh
    setup_cert 05-governance-certs/05a-drep-register.sh
    setup_cert 05-governance-certs/05g-cc-hot-key-authorization.sh
    delegate_votes_to_drep
    for n in old-1 old-2 fork-1 fork-2; do
        cardano-cli conway stake-address key-gen --verification-key-file "$ZOO_TMP/$n.vkey" --signing-key-file "$ZOO_TMP/$n.skey"
        cardano-cli conway stake-address build --stake-verification-key-file "$ZOO_TMP/$n.vkey" \
            --testnet-magic "$LD_MAGIC" --out-file "$ZOO_TMP/$n.addr"
    done
    KD_OLD=$(kd_key_deposit "$LD_RELAY_SOCK"); KD_NEW=$((KD_OLD + 1000000))
    kd_cert registration old-1 "$KD_OLD"; kd_cert registration old-2 "$KD_OLD"
    kd_tx "$LD_RELAY_SOCK" "$WA/payment.skey" "$ADDR" register-old - "$ZOO_TMP/old-1.skey" "$ZOO_TMP/old-2.skey" -- \
        --certificate-file "$ZOO_TMP/old-1.registration.cert" --certificate-file "$ZOO_TMP/old-2.registration.cert" \
        || nothing_measured "the two credentials were not registered (key-deposit/tx.log)"
    [ "$KD_FAILED" = 0 ] || nothing_measured "the governance setup failed"

    # The voting power has to be in the pulser that ratifies, so propose in the next epoch. An
    # action proposed and voted on in epoch E is enacted at the boundary that begins E + 2.
    length=$(jq .epochLength "$LD_GENESIS/shelley-genesis.json")
    epoch=$(($(kd_slot "$LD_RELAY_SOCK") / length + 1))
    kd_wait_slot "$LD_RELAY_SOCK" $((epoch * length + 5))
    cardano-cli conway governance action create-protocol-parameters-update --testnet \
        --governance-action-deposit "$(kd_query protocol-parameters --socket-path "$LD_RELAY_SOCK" | jq .govActionDeposit)" \
        --deposit-return-stake-verification-key-file "$WA/stake.vkey" \
        --anchor-url "$(zoo_anchor_url gov-proposal)" --anchor-data-hash "$(zoo_anchor_hash gov-proposal)" \
        --key-reg-deposit-amt "$KD_NEW" --out-file "$ZOO_TMP/key-deposit.action" \
        && kd_tx "$LD_RELAY_SOCK" "$WA/payment.skey" "$ADDR" propose - -- --proposal-file "$ZOO_TMP/key-deposit.action" \
        || nothing_measured "the proposal was not accepted (key-deposit/tx.log)"
    txid=$(cardano-cli conway transaction txid --tx-file "$ZOO_TMP/propose.signed" --output-text)
    action="$txid#0"
    sleep 25
    vote_all "$action" key-deposit drep,cc || nothing_measured "the votes were not accepted"
    sleep 25
    slot=$(kd_slot "$LD_RELAY_SOCK")
    [ $((slot / length)) = "$epoch" ] || nothing_measured "the votes came after the end of epoch $epoch"
    KD_BOUNDARY=$(((epoch + 2) * length))
    say "keyDeposit $KD_OLD -> $KD_NEW proposed and voted on in epoch $epoch, to be enacted at slot $KD_BOUNDARY"
    # A node takes an inbound peer of 15 minutes into the peers that it dials itself, as
    # cardano-node does. The relay would then dial cardano-bp through the partition. So cardano-bp
    # is away while the round waits, and is back just long enough to have the common block.
    sig TERM cardano-bp
    kd_wait_slot "$LD_RELAY_SOCK" $((KD_BOUNDARY - 180))
    kill -0 "$(node_pid cardano-bp)" 2>/dev/null && nothing_measured "cardano-bp did not stop"
    start_cardano cardano-bp "$LD_CARDANO_BP_PORT" "$LD_CARDANO_BP_SOCK" "$LD_LOGS/cardano-bp.log"
    kd_wait_slot "$LD_RELAY_SOCK" $((KD_BOUNDARY - 60))
}

# kd_on_fork <socket> <paying key> <address> <new credential> <old credential>: both transactions
# of one side, as soon as it has the new deposit. They expire before the followers are joined again,
# so that a transaction that was rolled back cannot come onto the other fork.
kd_on_fork() {
    local i until
    for i in $(seq 1 300); do [ "$(kd_key_deposit "$1")" = "$KD_NEW" ] && break; sleep 1; done
    until=$(($(kd_slot "$1") + 60))
    kd_cert registration "$4" "$KD_NEW"; kd_cert deregistration "$5" "$KD_OLD"
    kd_tx "$1" "$2" "$3" "fork-$4" "$until" "$ZOO_TMP/$4.skey" "$ZOO_TMP/$5.skey" -- \
        --certificate-file "$ZOO_TMP/$4.registration.cert" --certificate-file "$ZOO_TMP/$5.deregistration.cert"
}
kd_start_forks() {
    kd_on_fork "$LD_DUGITE_BP_SOCK" "$WA/payment.skey" "$ADDR" fork-1 old-1 &
    kd_on_fork "$LD_CARDANO_BP_SOCK" "$LD_KEYS/utxo/payment.skey" "$(cat "$LD_KEYS/utxo/payment.addr")" fork-2 old-2 &
}

kd_view() { # <socket>: keyDeposit and the deposits of the four credentials
    echo "$(kd_key_deposit "$1") $(kd_deposit "$1" old-1) $(kd_deposit "$1" old-2) $(kd_deposit "$1" fork-1) $(kd_deposit "$1" fork-2)"
}
# Both sides have to be across the boundary with their transactions, or the switch undoes nothing.
kd_check_held() {
    local held="$KD_NEW none $KD_OLD $KD_NEW none" got
    for s in "$LD_RELAY_SOCK" "$LD_CARDANO_ARBITER_SOCK"; do
        got=$(kd_view "$s"); [ "$got" = "$held" ] || nothing_measured "a follower's fork has '$got', not '$held'"
    done
    got=$(kd_view "$LD_CARDANO_BP_SOCK")
    [ "$got" = "$KD_NEW $KD_OLD none none $KD_NEW" ] || nothing_measured "cardano-bp's fork has '$got'"
    say "both forks enacted the new deposit, each with its own registration and refund"
}
# kd_dropped_peers <node> <first line>: the log lines since the join that drop a peer for its chain.
# No fork here is deeper than k, so there should be none, with one exception: the relay, already on
# the longer chain, finds dugite-bp still on its old one, whose last common block is more than k
# back. cardano-node ends that session too ("NoMoreIntersection") and asks again later. It is
# accepted only if cardano-arbiter did so with the same peer.
kd_dropped_peers() {
    local peers
    peers=$(tail -n "+$ARB_FROM" "$LD_LOGS/cardano-arbiter.log" | jq -rR 'fromjson?
        | select(.ns == "ChainSync.Client.Termination" and (.data.reason | startswith("NoMoreIntersection")))
        | .data.peer.connectionId | split(" ")[1]' | sort -u)
    tail -n "+$2" "$LD_LOGS/$1.log" | sed $'s/\x1b\\[[0-9;]*m//g' | grep 'no longer following a peer' \
        | while IFS= read -r line; do
            peer=$(grep -o 'peer_addr=[^ ]*' <<< "$line"); peer=${peer#*=}
            [[ "$line" == *"that is behind us"* ]] && grep -qxF -- "$peer" <<< "$peers" || echo "$line"
        done
}
kd_verdict() {
    local want="$KD_NEW $KD_OLD none none $KD_NEW" got name sock i refused
    sig CONT dugite-bp
    for i in $(seq 1 120); do
        [ -n "$(tip "$LD_DUGITE_BP_SOCK")" ] && [ "$(tip "$LD_DUGITE_BP_SOCK")" = "$(tip "$LD_CARDANO_ARBITER_SOCK")" ] && break; sleep 2
    done
    got=$(tip "$LD_DUGITE_BP_SOCK")
    if [ -n "$got" ] && [ "$got" = "$(tip "$LD_CARDANO_ARBITER_SOCK")" ]; then
        ok "dugite-bp left its own fork and has cardano-arbiter's tip: $got"
    else
        bad "dugite-bp did not come to cardano-arbiter's tip in $((i * 2)) s: $got"
    fi
    LSP_CARDANO="$LD_CARDANO_ARBITER_SOCK" LSP_DIR="$ZOO_TMP/ledger-state"; mkdir -p "$LSP_DIR"
    for name in dugite-relay dugite-bp; do
        sock="$LD_RELAY_SOCK"; [ "$name" = dugite-relay ] || sock="$LD_DUGITE_BP_SOCK"
        got=$(kd_view "$sock")
        if [ "$got" = "$want" ]; then ok "$name has the deposits of cardano-bp's fork: $got"; else bad "$name has '$got', not '$want'"; fi
        LSP_DUGITE="$sock"
        lsp_sample "$(kd_query tip --socket-path "$LD_CARDANO_ARBITER_SOCK" | jq .epoch)" "$name"
        case "$(tail -n 1 "$LSP_DIR/samples.tsv" | cut -f3) $(tail -n 1 "$LSP_DIR/red.tsv" | cut -f3)" in
            "PASS 0") ok "$name: the whole ledger state is cardano-arbiter's, byte for byte" ;;
            FAIL*) bad "$name: the ledger state differs: $(grep -h '^FAIL' "$LSP_DIR"/e*-"$name"/fields.tsv | cut -f2 | tr '\n' ' ')" ;;
            *) bad "$name: the ledger state was not measured: $(tail -n 1 "$LSP_DIR/samples.tsv" | cut -f6)" ;;
        esac
    done
    for name in "dugite-relay $RELAY_FROM" "dugite-bp $DBP_FROM"; do
        refused=$(kd_dropped_peers ${name})
        if [ -z "$refused" ]; then
            ok "${name% *} dropped no peer that cardano-arbiter keeps"
        else
            bad "${name% *} dropped a peer for its chain: $(head -n 1 <<< "$refused")"
        fi
    done
    got=$(kd_view "$LD_CARDANO_ARBITER_SOCK")
    if [ "$got" = "$want" ]; then ok "cardano-arbiter has them too"; else bad "cardano-arbiter has '$got', not '$want'"; fi
    return "$KD_FAILED"
}
