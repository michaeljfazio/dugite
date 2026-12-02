#!/usr/bin/env python3
"""bech32.py HRP HEX [m] -- print the BIP-173 bech32 encoding of HEX under HRP
(bech32m when a third argument is given). Used by gen-subtx.sh to build
malformed addresses that cardano-cli's own commands will not write."""
import sys

CHARSET = "qpzry9x8gf2tvdw0s3jn54khce6mua7l"


def polymod(values):
    gen = [0x3B6A57B2, 0x26508E6D, 0x1EA119FA, 0x3D4233DD, 0x2A1462B3]
    chk = 1
    for v in values:
        top = chk >> 25
        chk = (chk & 0x1FFFFFF) << 5 ^ v
        for i in range(5):
            chk ^= gen[i] if ((top >> i) & 1) else 0
    return chk


def hrp_expand(hrp):
    return [ord(x) >> 5 for x in hrp] + [0] + [ord(x) & 31 for x in hrp]


def to_5bit(data):
    acc = bits = 0
    out = []
    for v in data:
        acc = (acc << 8) | v
        bits += 8
        while bits >= 5:
            bits -= 5
            out.append((acc >> bits) & 31)
    if bits:
        out.append((acc << (5 - bits)) & 31)
    return out


hrp, payload = sys.argv[1], bytes.fromhex(sys.argv[2])
const = 0x2BC830A3 if len(sys.argv) > 3 else 1
data = to_5bit(payload)
pm = polymod(hrp_expand(hrp) + data + [0] * 6) ^ const
checksum = [(pm >> 5 * (5 - i)) & 31 for i in range(6)]
print(hrp + "1" + "".join(CHARSET[x] for x in data + checksum))
