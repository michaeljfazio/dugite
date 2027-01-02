#!/usr/bin/env bash
# 16h — withdraw from a stake account that was never registered, signed by its own key.
# The constructor is the one of cardano-node 12.0.1's reply, and the bytes have to be equal. Dijkstra
# has the withdrawals in another rule than Conway (Dijkstra/Rules/Entities.hs).
set -euo pipefail
ZOO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
. "$ZOO_DIR/lib/tx-zoo-common.sh"
. "$ZOO_DIR/16-cert-negatives/_cert-neg-helper.sh"

NAME="$(zoo_name)"
zoo_require_devnet
WA="$ZOO_KEYS/wallet-a"
FRESH="$ZOO_BUILT/$NAME-stake"
cert_fresh_account "$FRESH" || { zoo_record "$NAME" FAIL "" "keygen"; exit 1; }
SIGNED=$(cert_build_signed "$NAME" "$(cat "$WA/payment-stake.addr")" "$WA/payment.skey" "$FRESH.skey" -- \
            --withdrawal "$(cat "$FRESH.addr")+1000000") || {
    zoo_fail "build failed: $(grep -m1 Error "$ZOO_LOGS/$NAME.err" | cut -c1-140)"
    zoo_record "$NAME" FAIL "" "build-failed"; exit 1
}
expect_cert_rejection "$NAME" "$SIGNED" "$(zoo_rule_of_era ConwayWithdrawalsMissingAccounts WithdrawalAccountsMissingFromOriginal)" \
    "$(zoo_rule_of_era "^820281820682820481581c[0-9a-f]{56}8208a1581de0[0-9a-f]{56}1a000f4240\$" \
                       "^820281820781820182028203a1581de0[0-9a-f]{56}1a000f4240\$")"
