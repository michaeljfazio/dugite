#!/usr/bin/env bash
# Regenerates the `dijkstra sub-transaction` goldens from the real
# cardano-cli 11.7.0.0 (git rev 875ce5c93fb46ae6ce81d7f30cf68bf430efd5e4).
# Run gen-certificates.sh first: it writes the keys and certificates used
# here.
#
#   CARDANO_CLI=/path/to/cardano-cli-11.7.0.0 ./gen-subtx.sh
#
# Every file under subtx/, badaddr/ and byron/ except *.args is cardano-cli's
# output; the build-raw argument lists are in *.args, which
# tests/cli_11_7_golden.rs replays against dugite-cli.
set -euo pipefail
C="${CARDANO_CLI:?set CARDANO_CLI to the cardano-cli 11.7.0.0 binary}"
"$C" --version | grep -q '^cardano-cli 11\.7\.0\.0 ' || { echo "need cardano-cli 11.7.0.0" >&2; exit 1; }
cd "$(dirname "$0")"
rm -rf subtx badaddr byron
mkdir -p subtx badaddr byron
K=keys
"$C" dijkstra address key-gen --verification-key-file $K/pay.vkey --signing-key-file $K/pay.skey
"$C" dijkstra address key-gen --verification-key-file $K/pay2.vkey --signing-key-file $K/pay2.skey
"$C" dijkstra address key-gen --byron-key --verification-key-file $K/byron.vkey --signing-key-file $K/byron.skey

# `sign` below uses three keys (pay, stake, pay2). The ledger orders the
# witness set by key HASH; with these three keys that order must differ from
# the order of the raw verification keys, or the golden could not tell the
# two apart. Re-run the script if this check fails (the keys are random).
python3 - $K/pay.vkey $K/stake.vkey $K/pay2.vkey <<'PY'
import hashlib, json, sys
vks = [bytes.fromhex(json.load(open(f))["cborHex"])[2:] for f in sys.argv[1:]]
by_hash = sorted(vks, key=lambda v: hashlib.blake2b(v, digest_size=28).digest())
if by_hash == sorted(vks):
    sys.exit("key-hash order equals raw-vkey order for these keys; re-run gen-subtx.sh")
PY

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

# One case per file: <dir>/<name>.args holds the build-raw arguments, one
# per line (values contain spaces). tests/cli_11_7_golden.rs replays them.
args() { local f=$1; shift; printf '%s\n' "$@" > "$f.args"; }
args subtx/minimal --tx-in $T1#0 --tx-out "$ADDR+5000000"
args subtx/full --tx-in $T1#1 --tx-in $T2#7 --tx-in $T1#0 --tx-in $T1#1 \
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
args subtx/nodonation --tx-in $T1#0 --tx-out "$ADDR+5000000" --treasury-donation 0 --invalid-hereafter 5

for a in subtx/*.args; do
  name=$(basename "$a" .args)
  argv=(); while IFS= read -r l; do argv+=("$l"); done < "$a"
  "$C" dijkstra sub-transaction build-raw "${argv[@]}" --out-file subtx/$name.raw
  "$C" dijkstra sub-transaction build-raw "${argv[@]}" --out-canonical-cbor --out-file subtx/$name.canonical.raw
  "$C" dijkstra sub-transaction txid --sub-tx-file subtx/$name.raw > subtx/$name.txid.json
  "$C" dijkstra sub-transaction txid --sub-tx-file subtx/$name.raw --output-text > subtx/$name.txid.text
  "$C" dijkstra sub-transaction txid --sub-tx-file subtx/$name.raw --output-yaml > subtx/$name.txid.yaml
  "$C" dijkstra sub-transaction sign --sub-tx-file subtx/$name.raw --signing-key-file $K/pay.skey --signing-key-file $K/stake.skey --signing-key-file $K/pay2.skey --out-file subtx/$name.signed
  "$C" dijkstra sub-transaction sign --sub-tx-file subtx/$name.raw --out-file subtx/$name.signed-nokeys
  "$C" dijkstra sub-transaction witness --sub-tx-file subtx/$name.raw --signing-key-file $K/pay.skey --out-file subtx/$name.pay.witness
  "$C" dijkstra sub-transaction witness --sub-tx-file subtx/$name.raw --signing-key-file $K/stake.skey --out-file subtx/$name.stake.witness
  "$C" dijkstra sub-transaction assemble --sub-tx-file subtx/$name.raw --witness-file subtx/$name.stake.witness --witness-file subtx/$name.pay.witness --out-file subtx/$name.assembled
  "$C" dijkstra sub-transaction txid --signed-sub-tx-file subtx/$name.signed > subtx/$name.signed.txid.json
done

set +e
# A witness for one body does not assemble into another.
"$C" dijkstra sub-transaction assemble --sub-tx-file subtx/full.raw --witness-file subtx/minimal.pay.witness --out-file subtx/bad.assembled 2> subtx/bad-witness.stderr
echo "$?" > subtx/bad-witness.rc
"$C" dijkstra sub-transaction build-raw --tx-in $T1#0 --tx-out $ADDR+1 --guard-key-hash $PKH --guard-key-hash $PKH --out-file subtx/dup.raw 2> subtx/dup-guards.stderr
echo "$?" > subtx/dup-guards.rc

# Byron keys: `sign` refuses them before it reads the sub-transaction (the
# sub-transaction file here does not exist); `witness` after.
"$C" dijkstra sub-transaction sign --sub-tx-file byron/does-not-exist.raw --signing-key-file $K/pay.skey --signing-key-file $K/byron.skey --out-file byron/sign.out 2> byron/sign.stderr
echo "$?" > byron/sign.rc
"$C" dijkstra sub-transaction witness --sub-tx-file subtx/minimal.raw --signing-key-file $K/byron.skey --out-file byron/witness.out 2> byron/witness.stderr
echo "$?" > byron/witness.rc

# Addresses cardano-cli's parser refuses. The payloads are built by hand
# (bech32.py): no cardano-cli command writes them.
KH=$("$C" dijkstra address key-hash --payment-verification-key-file $K/pay.vkey)
B="python3 -I bech32.py"
bad_out() { args badaddr/$1 --tx-in $T1#0 --tx-out "$2+1"; }
bad_wdrl() { args badaddr/$1 --tx-in $T1#0 --tx-out "$ADDR+1" --withdrawal "$2+5"; }
bad_out truncated "$($B addr_test 60${KH:0:10})"
bad_out trailing-byte "$($B addr_test 60${KH}00)"
bad_out reward-header "$($B addr_test e0$KH)"
bad_out header-type-8 "$($B addr_test 80$KH)"
bad_out header-type-9 "$($B addr_test 90$KH)"
bad_out network-2 "$($B addr_test 62$KH)"
bad_out testnet-under-addr "$($B addr 60$KH)"
bad_out mainnet-under-addr_test "$($B addr_test 61$KH)"
bad_out stake-hrp "$($B stake_test e0$KH)"
bad_out bech32m "$($B addr_test 60$KH m)"
bad_out nonzero-padding "$($B addr_test 60$KH pad)"
bad_wdrl wdrl-network-mismatch "$($B stake_test e1$KH)"
bad_wdrl wdrl-testnet-under-stake "$($B stake e0$KH)"
bad_wdrl wdrl-trailing-byte "$($B stake_test e0${KH}00)"
bad_wdrl wdrl-payment-header "$($B stake_test 60$KH)"
bad_wdrl wdrl-bech32m "$($B stake_test e0$KH m)"
for a in badaddr/*.args; do
  name=$(basename "$a" .args)
  argv=(); while IFS= read -r l; do argv+=("$l"); done < "$a"
  "$C" dijkstra sub-transaction build-raw "${argv[@]}" --out-file badaddr/$name.raw 2> badaddr/$name.stderr
  echo "$?" > badaddr/$name.rc
done
# Every case above must have been refused.
if ls badaddr/*.raw >/dev/null 2>&1; then echo "cardano-cli accepted a bad address" >&2; exit 1; fi
exit 0
