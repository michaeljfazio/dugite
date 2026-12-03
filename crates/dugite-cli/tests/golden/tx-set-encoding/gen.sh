#!/usr/bin/env bash
# Regenerate the cardano-cli goldens for tests/tx_set_encoding_parity.rs.
#
# Run from this directory with CARDANO_CLI pointing at cardano-cli 11.7.0.0
# (as shipped with cardano-node 11.2.2). Every command is offline.
#
# Fixtures (all made by the same cardano-cli, test keys only):
#   pay1.skey, pay2.skey       address key-gen
#   stake{1,2}.reg.cert        stake-address registration-certificate
#   p{1,2}.action              governance action create-info
#   oset24-*.hex               cborHex of 24 more certificates / proposals
#   s{1,2,3}.plutus            a 14-byte script as PlutusScriptV1/V2/V3
#   d{1,2}.json, r1.json       datums and redeemer (ScriptData JSON)
#   pp.json                    protocol parameters (build-raw needs them
#                              for scripts; only the cost models matter)
#
# Outputs: <case>.body (body hex), <case>.tx (whole transaction hex),
# <case>.ws (witness set hex).
set -euo pipefail
cli=${CARDANO_CLI:?set CARDANO_CLI to cardano-cli 11.7.0.0}
out=addr_test1vp2fg770ddmqxxduasjsas39l5wwvwa04nj8ud95fde7f7guscp6v+1000000
h() { printf '%064x' "$1"; }
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
hexof() { jq -r .cborHex "$1"; }
# Element <n> (0 = body, 1 = witness set) of a transaction file.
part() {
  python3 - "$1" "$2" <<'PY'
import json, sys
def hdr(b, i):
    ib = b[i]; mt = ib >> 5; ai = ib & 31; i += 1
    if ai < 24: return mt, ai, i
    if ai == 31: return mt, None, i
    n = {24: 1, 25: 2, 26: 4, 27: 8}[ai]
    return mt, int.from_bytes(b[i:i+n], 'big'), i + n
def skip(b, i):
    mt, v, i = hdr(b, i)
    if mt in (0, 1, 7): return i
    if mt in (2, 3):
        if v is None:
            while b[i] != 0xff: i = skip(b, i)
            return i + 1
        return i + v
    if mt == 6: return skip(b, i)
    k = 2 if mt == 5 else 1
    if v is None:
        while b[i] != 0xff: i = skip(b, i)
        return i + 1
    for _ in range(v * k): i = skip(b, i)
    return i
b = bytes.fromhex(json.load(open(sys.argv[1]))['cborHex'])
_, n, i = hdr(b, 0)
for _ in range(int(sys.argv[2])): i = skip(b, i)
print(b[i:skip(b, i)].hex())
PY
}
build() { "$cli" conway transaction build-raw "$@"; }

# Inputs out of command-line order, one given twice.
build --tx-in "$(h 2)#1" --tx-in "$(h 1)#3" --tx-in "$(h 1)#0" --tx-in "$(h 1)#0" \
  --tx-out "$out" --fee 200000 --out-file "$tmp/inputs-unsorted"
part "$tmp/inputs-unsorted" 0 > inputs-unsorted.body

# 23 inputs (definite array) and 25 inputs (indefinite), given descending.
args=(); for i in $(seq 23 -1 1); do args+=(--tx-in "$(h "$i")#0"); done
build "${args[@]}" --tx-out "$out" --fee 200000 --out-file "$tmp/inputs-23"
part "$tmp/inputs-23" 0 > inputs-23.body
args=(); for i in $(seq 25 -1 1); do args+=(--tx-in "$(h "$i")#$((i % 3))"); done
build "${args[@]}" --tx-out "$out" --fee 200000 --out-file "$tmp/inputs-25"
part "$tmp/inputs-25" 0 > inputs-25.body

# 24 collateral inputs, reference inputs and required signers.
args=(); for i in $(seq 24 -1 1); do
  args+=(--tx-in-collateral "$(h $((i + 100)))#0" --read-only-tx-in-reference "$(h $((i + 200)))#1"
         --required-signer-hash "$(printf '%056x' "$i")"); done
build --tx-in "$(h 1)#0" "${args[@]}" --tx-out "$out" --fee 200000 --out-file "$tmp/sets-24"
part "$tmp/sets-24" 0 > sets-24.body

# Collateral, required signers, reference inputs and certificates, each out
# of order with a duplicate; then signed by two keys (one given twice), and
# the same witnesses assembled.
build --tx-in "$(h 2)#0" --tx-in "$(h 1)#5" --tx-out "$out" --fee 200000 --invalid-hereafter 1000 \
  --tx-in-collateral "$(h 9)#1" --tx-in-collateral "$(h 3)#0" --tx-in-collateral "$(h 9)#1" \
  --required-signer-hash 7daf0b1e26d97d74f28e665afa49966689476ffe7e496eaf9778852a \
  --required-signer-hash 79cdafc41f3c23e28a74074d00b19c1cd51111584d9106e664749138 \
  --required-signer-hash 7daf0b1e26d97d74f28e665afa49966689476ffe7e496eaf9778852a \
  --read-only-tx-in-reference "$(h 8)#2" --read-only-tx-in-reference "$(h 4)#7" \
  --certificate-file stake1.reg.cert --certificate-file stake2.reg.cert --certificate-file stake1.reg.cert \
  --out-file "$tmp/mixed"
part "$tmp/mixed" 0 > mixed.body
"$cli" conway transaction sign --tx-file "$tmp/mixed" --signing-key-file pay2.skey \
  --signing-key-file pay1.skey --signing-key-file pay2.skey --out-file "$tmp/mixed.signed"
hexof "$tmp/mixed.signed" > mixed-signed.tx
for k in 1 2; do
  "$cli" conway transaction witness --tx-body-file "$tmp/mixed" --signing-key-file "pay$k.skey" \
    --testnet-magic 2 --out-file "$tmp/w$k"
done
"$cli" conway transaction assemble --tx-body-file "$tmp/mixed" --witness-file "$tmp/w2" \
  --witness-file "$tmp/w1" --witness-file "$tmp/w2" --out-file "$tmp/mixed.asm"
cmp <(hexof "$tmp/mixed.asm") mixed-signed.tx

# Proposal procedures out of order with a duplicate.
build --tx-in "$(h 1)#0" --tx-out "$out" --fee 200000 \
  --proposal-file p1.action --proposal-file p2.action --proposal-file p1.action \
  --out-file "$tmp/proposals"
part "$tmp/proposals" 0 > proposals.body

# 24 certificates and 24 proposals (OSet, indefinite above 23).
args=(); n=0
while read -r c && read -r p <&3; do
  n=$((n + 1))
  printf '{"type":"Certificate","description":"","cborHex":"%s"}' "$c" > "$tmp/c$n"
  printf '{"type":"Governance proposal","description":"","cborHex":"%s"}' "$p" > "$tmp/p$n"
  args+=(--certificate-file "$tmp/c$n" --proposal-file "$tmp/p$n")
done < oset24-certs.hex 3< oset24-proposals.hex
build --tx-in "$(h 1)#0" "${args[@]}" --tx-out "$out" --fee 200000 --out-file "$tmp/oset-24"
part "$tmp/oset-24" 0 > oset-24.body

# Plutus spends: a V2 and a V1 script on inputs out of order, the V2 script
# and its datum again on a third input, and a V3 script.
build --tx-in "$(h 5)#0" --tx-in-script-file s2.plutus --tx-in-datum-file d1.json \
    --tx-in-redeemer-file r1.json --tx-in-execution-units "(100,200)" \
  --tx-in "$(h 3)#0" --tx-in-script-file s1.plutus --tx-in-datum-file d2.json \
    --tx-in-redeemer-file r1.json --tx-in-execution-units "(300,400)" \
  --tx-in "$(h 4)#0" --tx-in-script-file s2.plutus --tx-in-datum-file d1.json \
    --tx-in-redeemer-file r1.json --tx-in-execution-units "(5,6)" \
  --tx-in "$(h 7)#0" --tx-in-script-file s3.plutus --tx-in-datum-file d2.json \
    --tx-in-redeemer-file r1.json --tx-in-execution-units "(7,8)" \
  --tx-in-collateral "$(h 9)#0" --tx-out "$out" --fee 200000 \
  --protocol-params-file pp.json --out-file "$tmp/plutus"
part "$tmp/plutus" 0 > plutus.body
part "$tmp/plutus" 1 > plutus.ws

# One Plutus spend per language, so that key 11 (the script integrity hash)
# covers each language view alone: V1 (legacy double-bagged key, value an
# indefinite list inside a byte string), V2 and V3 (plain key, definite list).
for n in 1 2 3; do
  build --tx-in "$(h 5)#0" --tx-in-script-file "s$n.plutus" --tx-in-datum-file d1.json \
      --tx-in-redeemer-file r1.json --tx-in-execution-units "(100,200)" \
    --tx-in-collateral "$(h 9)#0" --tx-out "$out" --fee 200000 \
    --protocol-params-file pp.json --out-file "$tmp/plutus-v$n"
  part "$tmp/plutus-v$n" 0 > "plutus-v$n.body"
done
