#!/usr/bin/env bash
# Regenerates this directory, which has everything of the goldens that a BLS key of a pool is part
# of, from the real cardano-cli 12.0.0.0 (git rev 3d11801b2dbec354dfcd66943981f553a6b0093b, the cli
# of cardano-node 12.0.1). cardano-cli 11.7 wrote such a key in another form. The other inputs are
# those of ../cli-11.7. Every file but subtx/full.args is cardano-cli's output.
#
#   CARDANO_CLI=/path/to/cardano-cli-12.0.0.0 ./gen.sh
#
# The keys are throwaway test keys: never use them on any network.
set -euo pipefail
C="${CARDANO_CLI:?set CARDANO_CLI to the cardano-cli 12.0.0.0 binary}"
"$C" --version | grep -q '^cardano-cli 12\.0\.0\.0 ' || { echo "need cardano-cli 12.0.0.0" >&2; exit 1; }
cd "$(dirname "$0")"
rm -rf keys certs bls
mkdir -p keys certs bls
O=../cli-11.7
for n in 1 2; do
  "$C" dijkstra node key-gen-BLS --verification-key-file keys/bls$n.vkey --signing-key-file keys/bls$n.skey
done
"$C" dijkstra stake-pool registration-certificate --cold-verification-key-file $O/keys/cold.vkey --vrf-verification-key-file $O/keys/vrf.vkey \
  --bls-signing-key-file keys/bls1.skey \
  --pool-pledge 1000 --pool-cost 340000000 --pool-margin 0.05 \
  --pool-reward-account-verification-key-file $O/keys/stake.vkey --pool-owner-stake-verification-key-file $O/keys/stake.vkey \
  --testnet-magic 42 --out-file certs/pool-reg-bls.cert
"$C" debug certificate view --certificate-file certs/pool-reg-bls.cert > certs/pool-reg-bls.view.json
"$C" debug certificate view --certificate-file certs/pool-reg-bls.cert --output-yaml > certs/pool-reg-bls.view.yaml

# From a Conway-shaped certificate (no BLS key yet), from a Dijkstra one with a different key, and
# with the same key.
B="$C dijkstra stake-pool bls-registration-certificate offline"
$B --registration-certificate-file $O/certs/pool-reg.cert --bls-signing-key-file keys/bls2.skey --out-file bls/from-conway.cert 2> bls/from-conway.stderr
$B --registration-certificate-file certs/pool-reg-bls.cert --bls-signing-key-file keys/bls2.skey --out-file bls/from-dijkstra.cert 2> bls/from-dijkstra.stderr
$B --registration-certificate-file certs/pool-reg-bls.cert --bls-signing-key-file keys/bls1.skey --out-file bls/same-key.cert 2> bls/same-key.stderr
set +e
$B --registration-certificate-file $O/certs/pool-retire.cert --bls-signing-key-file keys/bls2.skey --out-file bls/not-reg.cert 2> bls/not-reg.stderr
echo "$?" > bls/not-reg.rc
set -e

# From pool-state.json: the output of `query pool-state` for the states in
# ../../fixtures/n2c_pool_state_12.json, with a retirement added and a pool that has the key bls2.
# A line of pool-state.args: the name, the byte of the pool id, the arguments.
while read -r name byte args; do
  id=$(printf "$byte%.0s" $(seq 28)); rc=0
  $B --pool-state-file pool-state.json --stake-pool-id "$id" $args --bls-signing-key-file keys/bls2.skey --out-file "bls/$name.cert" 2> "bls/$name.stderr" || rc=$?
  [ $rc = 0 ] || echo $rc > "bls/$name.rc"
done < pool-state.args
# bls/online-* have the same parameters, from a node that answered with the reply in that fixture.

# A sub-transaction with such a certificate and with every option that dugite-cli knows. The
# arguments are in subtx/full.args, one per line.
argv=(); while IFS= read -r l; do argv+=("$l"); done < subtx/full.args
S="$C dijkstra sub-transaction"
F=subtx/full
$S build-raw "${argv[@]}" --out-file $F.raw
$S build-raw "${argv[@]}" --out-canonical-cbor --out-file $F.canonical.raw
$S txid --sub-tx-file $F.raw > $F.txid.json
$S txid --sub-tx-file $F.raw --output-text > $F.txid.text
$S txid --sub-tx-file $F.raw --output-yaml > $F.txid.yaml
$S sign --sub-tx-file $F.raw --signing-key-file $O/keys/pay.skey --signing-key-file $O/keys/stake.skey --signing-key-file $O/keys/pay2.skey --out-file $F.signed
$S sign --sub-tx-file $F.raw --out-file $F.signed-nokeys
$S witness --sub-tx-file $F.raw --signing-key-file $O/keys/pay.skey --out-file $F.pay.witness
$S witness --sub-tx-file $F.raw --signing-key-file $O/keys/stake.skey --out-file $F.stake.witness
$S assemble --sub-tx-file $F.raw --witness-file $F.stake.witness --witness-file $F.pay.witness --out-file $F.assembled
$S txid --signed-sub-tx-file $F.signed > $F.signed.txid.json

# A witness for one body does not assemble into another.
set +e
$S assemble --sub-tx-file $F.raw --witness-file $O/subtx/minimal.pay.witness --out-file subtx/bad.assembled 2> subtx/bad-witness.stderr
echo "$?" > subtx/bad-witness.rc
