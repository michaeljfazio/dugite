#!/usr/bin/env bash
# Regenerates the `dijkstra sub-transaction` goldens from the real
# cardano-cli 11.7.0.0 (git rev 875ce5c93fb46ae6ce81d7f30cf68bf430efd5e4).
# Run gen-certificates.sh first: it writes the keys and certificates used
# here.
#
#   CARDANO_CLI=/path/to/cardano-cli-11.7.0.0 ./gen-subtx.sh
#
# Every file under subtx/ except *.args is cardano-cli's output; the
# build-raw argument lists are in subtx/*.args, which tests/cli_11_7_golden.rs
# replays against dugite-cli.
set -euo pipefail
C="${CARDANO_CLI:?set CARDANO_CLI to the cardano-cli 11.7.0.0 binary}"
"$C" --version | grep -q '^cardano-cli 11\.7\.0\.0 ' || { echo "need cardano-cli 11.7.0.0" >&2; exit 1; }
cd "$(dirname "$0")"
rm -rf subtx
mkdir -p subtx
K=keys
"$C" dijkstra address key-gen --verification-key-file $K/pay.vkey --signing-key-file $K/pay.skey
"$C" dijkstra address key-gen --verification-key-file $K/pay2.vkey --signing-key-file $K/pay2.skey
ADDR=$("$C" dijkstra address build --payment-verification-key-file $K/pay.vkey --testnet-magic 42)
ADDR2=$("$C" dijkstra address build --payment-verification-key-file $K/pay2.vkey --stake-verification-key-file $K/stake.vkey --mainnet)
STAKE=$("$C" dijkstra stake-address build --stake-verification-key-file $K/stake.vkey --testnet-magic 42)
STAKE_SCRIPT=$("$C" dijkstra stake-address build --stake-script-file $K/script.json --testnet-magic 42)
STAKE_MAIN=$("$C" dijkstra stake-address build --stake-verification-key-file $K/stake.vkey --mainnet)
PKH=$("$C" dijkstra address key-hash --payment-verification-key-file $K/pay2.vkey)
POL1=$("$C" hash script --script-file $K/script.json)
POL0=00000000000000000000000000000000000000000000000000000000
T1=1111111111111111111111111111111111111111111111111111111111111111
T2=0000000000000000000000000000000000000000000000000000000000000002
DH=ff00000000000000000000000000000000000000000000000000000000000001

# One case per file: subtx/<name>.args holds the build-raw arguments, one
# per line (values contain spaces). tests/cli_11_7_golden.rs replays them.
args() { local n=$1; shift; printf '%s\n' "$@" > subtx/$n.args; }
args minimal --tx-in $T1#0 --tx-out "$ADDR+5000000"
args full --tx-in $T1#1 --tx-in $T2#7 --tx-in $T1#0 --tx-in $T1#1 \
  --read-only-tx-in-reference $T2#0 --read-only-tx-in-reference $T1#3 \
  --tx-out "$ADDR+2000000" \
  --tx-out "$ADDR2+3000000 + 7 $POL1.cafe + 1 $POL0 + 2 $POL1" --tx-out-datum-hash $DH \
  --tx-out "$ADDR+1" \
  --invalid-before 100 --invalid-hereafter 2000 \
  --certificate-file certs/stake-reg.cert --certificate-file certs/deleg-vote-key.cert \
  --certificate-file certs/pool-reg.cert --certificate-file certs/pool-reg-bls.cert \
  --certificate-file certs/stake-reg.cert \
  --withdrawal "$STAKE+5" --withdrawal "$STAKE_SCRIPT+6" --withdrawal "$STAKE_MAIN+7" \
  --current-treasury-value 1000 --treasury-donation 10 \
  --guard-key-hash $PKH --guard-verification-key-file $K/pay.vkey
args nodonation --tx-in $T1#0 --tx-out "$ADDR+5000000" --treasury-donation 0 --invalid-hereafter 5

for a in subtx/*.args; do
  name=$(basename "$a" .args)
  argv=(); while IFS= read -r l; do argv+=("$l"); done < "$a"
  "$C" dijkstra sub-transaction build-raw "${argv[@]}" --out-file subtx/$name.raw
  "$C" dijkstra sub-transaction build-raw "${argv[@]}" --out-canonical-cbor --out-file subtx/$name.canonical.raw
  "$C" dijkstra sub-transaction txid --sub-tx-file subtx/$name.raw > subtx/$name.txid.json
  "$C" dijkstra sub-transaction txid --sub-tx-file subtx/$name.raw --output-text > subtx/$name.txid.text
  "$C" dijkstra sub-transaction txid --sub-tx-file subtx/$name.raw --output-yaml > subtx/$name.txid.yaml
  "$C" dijkstra sub-transaction sign --sub-tx-file subtx/$name.raw --signing-key-file $K/pay.skey --signing-key-file $K/stake.skey --out-file subtx/$name.signed
  "$C" dijkstra sub-transaction sign --sub-tx-file subtx/$name.raw --out-file subtx/$name.signed-nokeys
  "$C" dijkstra sub-transaction witness --sub-tx-file subtx/$name.raw --signing-key-file $K/pay.skey --out-file subtx/$name.pay.witness
  "$C" dijkstra sub-transaction witness --sub-tx-file subtx/$name.raw --signing-key-file $K/stake.skey --out-file subtx/$name.stake.witness
  "$C" dijkstra sub-transaction assemble --sub-tx-file subtx/$name.raw --witness-file subtx/$name.stake.witness --witness-file subtx/$name.pay.witness --out-file subtx/$name.assembled
  "$C" dijkstra sub-transaction txid --signed-sub-tx-file subtx/$name.signed > subtx/$name.signed.txid.json
done

# A witness for one body does not assemble into another.
set +e
"$C" dijkstra sub-transaction assemble --sub-tx-file subtx/full.raw --witness-file subtx/minimal.pay.witness --out-file subtx/bad.assembled 2> subtx/bad-witness.stderr
echo "$?" > subtx/bad-witness.rc
"$C" dijkstra sub-transaction build-raw --tx-in $T1#0 --tx-out $ADDR+1 --guard-key-hash $PKH --guard-key-hash $PKH --out-file subtx/dup.raw 2> subtx/dup-guards.stderr
echo "$?" > subtx/dup-guards.rc
