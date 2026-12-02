#!/usr/bin/env bash
# Regenerates the `debug certificate view` and
# `stake-pool bls-registration-certificate offline` goldens from the real
# cardano-cli 11.7.0.0 (git rev 875ce5c93fb46ae6ce81d7f30cf68bf430efd5e4, the
# cli shipped with cardano-node 11.2.2).
#
#   CARDANO_CLI=/path/to/cardano-cli-11.7.0.0 ./gen-certificates.sh
#
# Keys are generated fresh, so a re-run produces different bytes; the
# committed files are one frozen run. Every `*.view.json` / `*.view.yaml` /
# `blsreg-*` output below is cardano-cli's own output for the committed
# input next to it, and `tests/cli_11_7_golden.rs` byte-compares dugite-cli
# against it.
set -euo pipefail
C="${CARDANO_CLI:?set CARDANO_CLI to the cardano-cli 11.7.0.0 binary}"
"$C" --version | grep -q '^cardano-cli 11\.7\.0\.0 ' || { echo "need cardano-cli 11.7.0.0" >&2; exit 1; }
cd "$(dirname "$0")"
rm -rf keys certs bls
mkdir -p keys certs
K=keys

"$C" conway stake-address key-gen --verification-key-file $K/stake.vkey --signing-key-file $K/stake.skey
"$C" conway governance drep key-gen --verification-key-file $K/drep.vkey --signing-key-file $K/drep.skey
"$C" conway governance committee key-gen-cold --cold-verification-key-file $K/cc-cold.vkey --cold-signing-key-file $K/cc-cold.skey
"$C" conway governance committee key-gen-hot --verification-key-file $K/cc-hot.vkey --signing-key-file $K/cc-hot.skey
"$C" conway node key-gen --cold-verification-key-file $K/cold.vkey --cold-signing-key-file $K/cold.skey --operational-certificate-issue-counter-file $K/cold.counter
"$C" conway node key-gen-VRF --verification-key-file $K/vrf.vkey --signing-key-file $K/vrf.skey
"$C" dijkstra node key-gen-BLS --verification-key-file $K/bls1.vkey --signing-key-file $K/bls1.skey
"$C" dijkstra node key-gen-BLS --verification-key-file $K/bls2.vkey --signing-key-file $K/bls2.skey
cat > $K/script.json <<'EOF'
{"type": "all", "scripts": []}
EOF
SH=$("$C" hash script --script-file $K/script.json)
POOL=$("$C" conway stake-pool id --cold-verification-key-file $K/cold.vkey)
A=https://example.com/anchor.json
AH=0000000000000000000000000000000000000000000000000000000000000001
P=certs
SA="$C conway stake-address"

$SA registration-certificate --stake-verification-key-file $K/stake.vkey --key-reg-deposit-amt 2000000 --out-file $P/stake-reg.cert
$SA registration-certificate --stake-script-file $K/script.json --key-reg-deposit-amt 2000000 --out-file $P/stake-reg-script.cert
$SA deregistration-certificate --stake-verification-key-file $K/stake.vkey --key-reg-deposit-amt 2000000 --out-file $P/stake-dereg.cert
$SA stake-delegation-certificate --stake-verification-key-file $K/stake.vkey --stake-pool-id "$POOL" --out-file $P/deleg-stake.cert
$SA vote-delegation-certificate --stake-verification-key-file $K/stake.vkey --drep-verification-key-file $K/drep.vkey --out-file $P/deleg-vote-key.cert
$SA vote-delegation-certificate --stake-verification-key-file $K/stake.vkey --drep-script-hash "$SH" --out-file $P/deleg-vote-script.cert
$SA vote-delegation-certificate --stake-verification-key-file $K/stake.vkey --always-abstain --out-file $P/deleg-vote-abstain.cert
$SA vote-delegation-certificate --stake-verification-key-file $K/stake.vkey --always-no-confidence --out-file $P/deleg-vote-noconf.cert
$SA stake-and-vote-delegation-certificate --stake-verification-key-file $K/stake.vkey --stake-pool-id "$POOL" --always-abstain --out-file $P/deleg-stake-vote.cert
$SA registration-and-delegation-certificate --stake-verification-key-file $K/stake.vkey --stake-pool-id "$POOL" --key-reg-deposit-amt 2000000 --out-file $P/reg-deleg-stake.cert
$SA registration-and-vote-delegation-certificate --stake-verification-key-file $K/stake.vkey --drep-verification-key-file $K/drep.vkey --key-reg-deposit-amt 2000000 --out-file $P/reg-deleg-vote.cert
$SA registration-stake-and-vote-delegation-certificate --stake-verification-key-file $K/stake.vkey --stake-pool-id "$POOL" --always-no-confidence --key-reg-deposit-amt 2000000 --out-file $P/reg-deleg-stake-vote.cert

G="$C conway governance"
$G drep registration-certificate --drep-verification-key-file $K/drep.vkey --key-reg-deposit-amt 500000000 --drep-metadata-url $A --drep-metadata-hash $AH --out-file $P/drep-reg.cert
$G drep registration-certificate --drep-script-hash "$SH" --key-reg-deposit-amt 500000000 --out-file $P/drep-reg-script.cert
$G drep retirement-certificate --drep-verification-key-file $K/drep.vkey --deposit-amt 500000000 --out-file $P/drep-unreg.cert
$G drep update-certificate --drep-verification-key-file $K/drep.vkey --drep-metadata-url $A --drep-metadata-hash $AH --out-file $P/drep-update.cert
$G drep update-certificate --drep-verification-key-file $K/drep.vkey --out-file $P/drep-update-noanchor.cert
$G committee create-hot-key-authorization-certificate --cold-verification-key-file $K/cc-cold.vkey --hot-verification-key-file $K/cc-hot.vkey --out-file $P/cc-hot-auth.cert
$G committee create-hot-key-authorization-certificate --cold-script-hash "$SH" --hot-verification-key-file $K/cc-hot.vkey --out-file $P/cc-hot-auth-coldscript.cert
$G committee create-hot-key-authorization-certificate --cold-verification-key-file $K/cc-cold.vkey --hot-script-hash "$SH" --out-file $P/cc-hot-auth-hotscript.cert
$G committee create-cold-key-resignation-certificate --cold-verification-key-file $K/cc-cold.vkey --resignation-metadata-url $A --resignation-metadata-hash $AH --out-file $P/cc-resign.cert
$G committee create-cold-key-resignation-certificate --cold-verification-key-file $K/cc-cold.vkey --out-file $P/cc-resign-noanchor.cert
$G committee create-cold-key-resignation-certificate --cold-script-hash "$SH" --out-file $P/cc-resign-script.cert

SP="$C conway stake-pool"
$SP registration-certificate --cold-verification-key-file $K/cold.vkey --vrf-verification-key-file $K/vrf.vkey \
  --pool-pledge 1000 --pool-cost 340000000 --pool-margin 0.05 \
  --pool-reward-account-verification-key-file $K/stake.vkey --pool-owner-stake-verification-key-file $K/stake.vkey \
  --pool-relay-ipv4 1.2.3.4 --pool-relay-port 3001 \
  --single-host-pool-relay relay.example.com --pool-relay-port 3002 \
  --multi-host-pool-relay srv.example.com \
  --metadata-url https://example.com/pool.json --metadata-hash $AH \
  --testnet-magic 42 --out-file $P/pool-reg.cert
$SP registration-certificate --cold-verification-key-file $K/cold.vkey --vrf-verification-key-file $K/vrf.vkey \
  --pool-pledge 0 --pool-cost 170000000 --pool-margin 1/3 \
  --pool-reward-account-verification-key-file $K/stake.vkey --pool-owner-stake-verification-key-file $K/stake.vkey \
  --mainnet --out-file $P/pool-reg-min.cert
"$C" dijkstra stake-pool registration-certificate --cold-verification-key-file $K/cold.vkey --vrf-verification-key-file $K/vrf.vkey \
  --bls-signing-key-file $K/bls1.skey \
  --pool-pledge 1000 --pool-cost 340000000 --pool-margin 0.05 \
  --pool-reward-account-verification-key-file $K/stake.vkey --pool-owner-stake-verification-key-file $K/stake.vkey \
  --testnet-magic 42 --out-file $P/pool-reg-bls.cert
$SP deregistration-certificate --cold-verification-key-file $K/cold.vkey --epoch 300 --out-file $P/pool-retire.cert
$SP registration-certificate --cold-verification-key-file $K/cold.vkey --vrf-verification-key-file $K/vrf.vkey \
  --pool-pledge 0 --pool-cost 170000000 --pool-margin 0 \
  --pool-reward-account-verification-key-file $K/stake.vkey --pool-owner-stake-verification-key-file $K/stake.vkey \
  --pool-relay-ipv6 2001:db8:0:1::abcd --pool-relay-ipv4 10.0.0.1 --pool-relay-port 1 \
  --testnet-magic 42 --out-file $P/pool-reg-ipv6.cert

# Conway's deposit-less registration/unregistration (tags 0 and 1): no
# 11.7 command writes them any more, so the envelopes are written by hand.
# Dijkstra cannot decode them; cardano-cli falls back to Conway.
SKH=$("$C" conway stake-address key-hash --stake-verification-key-file $K/stake.vkey)
for t in 0 1; do
  n=$([ $t = 0 ] && echo legacy-reg || echo legacy-unreg)
  printf '{\n    "type": "Certificate",\n    "description": "",\n    "cborHex": "820%s8200581c%s"\n}\n' "$t" "$SKH" > $P/$n.cert
done

for f in $P/*.cert; do
  b="${f%.cert}"
  "$C" debug certificate view --certificate-file "$f" > "$b.view.json"
  "$C" debug certificate view --certificate-file "$f" --output-yaml > "$b.view.yaml"
done

# bls-registration-certificate: from a Conway-shaped certificate (no BLS key
# yet), from a Dijkstra one with a different key, and with the same key.
B="$C dijkstra stake-pool bls-registration-certificate offline"
mkdir -p bls
$B --registration-certificate-file $P/pool-reg.cert --bls-signing-key-file $K/bls2.skey --out-file bls/from-conway.cert 2> bls/from-conway.stderr
$B --registration-certificate-file $P/pool-reg-bls.cert --bls-signing-key-file $K/bls2.skey --out-file bls/from-dijkstra.cert 2> bls/from-dijkstra.stderr
$B --registration-certificate-file $P/pool-reg-bls.cert --bls-signing-key-file $K/bls1.skey --out-file bls/same-key.cert 2> bls/same-key.stderr
set +e
$B --registration-certificate-file $P/pool-retire.cert --bls-signing-key-file $K/bls2.skey --out-file bls/not-reg.cert 2> bls/not-reg.stderr
echo "$?" > bls/not-reg.rc
