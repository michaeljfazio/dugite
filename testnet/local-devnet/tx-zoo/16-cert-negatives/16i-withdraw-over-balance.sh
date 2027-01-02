#!/usr/bin/env bash
# 16i — withdraw more than a registered account holds: 1 ada from a new account with nothing.
# The account votes, or the refusal is about the missing DRep delegation instead (from version 10).
# The constructor is the one of cardano-node 12.0.1's reply, and the bytes have to be equal.
set -euo pipefail
ZOO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
. "$ZOO_DIR/lib/tx-zoo-common.sh"
. "$ZOO_DIR/16-cert-negatives/_cert-neg-helper.sh"

NAME="$(zoo_name)"
zoo_require_devnet
WA="$ZOO_KEYS/wallet-a"
ADDR=$(cat "$WA/payment-stake.addr")
FRESH="$ZOO_BUILT/$NAME-stake"
cert_fresh_account "$FRESH" || { zoo_record "$NAME" FAIL "" "keygen"; exit 1; }
DEPOSIT=$(jq -r '.stakeAddressDeposit // .keyDeposit // 2000000' "$(zoo_pparams_file)")
cardano-cli conway stake-address registration-and-vote-delegation-certificate \
    --stake-verification-key-file "$FRESH.vkey" --always-abstain \
    --key-reg-deposit-amt "$DEPOSIT" --out-file "$FRESH.cert" \
    || { zoo_record "$NAME" FAIL "" "cert-create"; exit 1; }
SETUP=$(cert_build_signed "$NAME-setup" "$ADDR" "$WA/payment.skey" "$FRESH.skey" -- \
            --certificate-file "$FRESH.cert") || { zoo_record "$NAME" FAIL "" "setup-build"; exit 1; }
TXID=$(zoo_submit "$SETUP") || { zoo_record "$NAME" FAIL "" "setup-submit"; exit 1; }
zoo_wait_all_observers "$TXID" 120 "$ADDR" || { zoo_record "$NAME" FAIL "$TXID" "setup-not-included"; exit 1; }

SIGNED=$(cert_build_signed "$NAME" "$ADDR" "$WA/payment.skey" "$FRESH.skey" -- \
            --withdrawal "$(cat "$FRESH.addr")+1000000") || {
    zoo_fail "build failed: $(grep -m1 Error "$ZOO_LOGS/$NAME.err" | cut -c1-140)"
    zoo_record "$NAME" FAIL "" "build-failed"; exit 1
}
expect_cert_rejection "$NAME" "$SIGNED" "$(zoo_rule_of_era ConwayIncompleteWithdrawals WithdrawalAmountsExceedingOriginalBalance)" \
    "$(zoo_rule_of_era "^8202818206818209a1581de0[0-9a-f]{56}821a000f424000\$" \
                       "^820281820781820182028205a1581de0[0-9a-f]{56}821a000f424000\$")"
