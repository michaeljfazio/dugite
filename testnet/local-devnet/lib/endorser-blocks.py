#!/usr/bin/env python3
"""The endorser blocks of a devnet's chain, read from a stopped or running node's database.

    endorser-blocks.py <cardano-node db> <tip hash> <out.tsv> <name>=<pool id, hex>...

Follows the chain from the tip back to the first block, so a block of a lost fork does not count.
Writes one line per block: block number, slot, hash, issuer, transactions in the block, the
announced endorser block (or -), and, if the block has a certificate, the issuer whose endorser
block it certifies (or -).

Prints one line `<certifying issuer> <announcing issuer> <number>` for every pair, zeros too, a
line `announced <issuer> <number>` per issuer, and `last <slot of the last certificate>`.

Exit 0 read; 1 the chain contradicts itself: a certificate without an announcement in the block
before it, or a header flag without a certificate; 2 a wrong call or an unreadable chain.
"""

import glob
import hashlib
import sys


def end(b, i):
    """The position after the CBOR item at i."""
    major, info = b[i] >> 5, b[i] & 31
    i += 1
    if info == 31:
        while b[i] != 0xFF:
            i = end(b, i)
        return i + 1
    n = info
    if info >= 24:
        size = 1 << (info - 24)
        n = int.from_bytes(b[i : i + size], "big")
        i += size
    if major in (2, 3):
        return i + n
    if major in (4, 5):
        for _ in range(n * (major - 3)):
            i = end(b, i)
        return i
    return end(b, i) if major == 6 else i


def items(b):
    """The encoded items of the array b."""
    if b[0] >> 5 != 4:
        raise ValueError("not an array")
    info, i, out = b[0] & 31, 1, []
    if info == 31:
        while b[i] != 0xFF:
            j = end(b, i)
            out.append(b[i:j])
            i = j
        return out
    n = info
    if info >= 24:
        size = 1 << (info - 24)
        n = int.from_bytes(b[i : i + size], "big")
        i += size
    for _ in range(n):
        j = end(b, i)
        out.append(b[i:j])
        i = j
    return out


def number(b):
    return b[0] if b[0] < 24 else int.from_bytes(b[1:], "big")


def read(db):
    """hash -> (number, slot, previous, pool id, transactions, flag, announcement, certificate)"""
    blocks = {}
    for path in sorted(glob.glob(db + "/immutable/*.chunk")) + sorted(glob.glob(db + "/volatile/*.dat")):
        data, i = open(path, "rb").read(), 0
        while i < len(data):
            try:
                j = end(data, i)
            except IndexError:
                break  # the node is writing this one
            if j > len(data):
                break
            _, block = items(data[i:j])
            i = j
            header, body = items(block)
            head, signature = items(header)
            fields = items(head)
            txs, certificate = items(body)[:2]
            if fields[10] not in (b"\xf4", b"\xf5"):
                raise ValueError("a header without the flag of a certificate: not Dijkstra")
            # The hash is over the header's body and the bare bytes of its signature.
            blocks[hashlib.blake2b(head + signature[3:], digest_size=32).hexdigest()] = (
                number(fields[0]),
                number(fields[1]),
                fields[2][2:].hex() if fields[2] != b"\xf6" else None,
                hashlib.blake2b(fields[3][2:], digest_size=28).hexdigest(),
                len(items(txs)),
                fields[10] == b"\xf5",
                items(fields[11])[0][2:].hex() if fields[11] != b"\xf6" else None,
                certificate != b"\xf6",
            )
    return blocks


def main(argv):
    if len(argv) < 5:
        print(__doc__, file=sys.stderr)
        return 2
    db, tip, out = argv[1:4]
    names = {p: n for n, p in (a.split("=") for a in argv[4:])}
    blocks, chain = read(db), []
    while tip is not None:
        if tip not in blocks:
            print(f"block {tip} is not in {db}", file=sys.stderr)
            return 2
        chain.append((tip, *blocks[tip]))
        tip = blocks[tip][2]
    chain.reverse()
    if chain[0][1] != 0:
        print(f"the chain begins at block {chain[0][1]}", file=sys.stderr)
        return 2

    order = list(names.values())
    pairs = {(a, b): 0 for a in order for b in order}
    announced, last, wrong, before = dict.fromkeys(order, 0), -1, 0, None
    with open(out, "w") as f:
        for h, no, slot, _, pool, txs, flag, eb, cert in chain:
            issuer, certified = names[pool], None
            if flag != cert:
                print(f"block {no}: flag {flag}, certificate {cert}", file=sys.stderr)
                wrong += 1
            if cert:
                if before is None or before[1] is None:
                    print(f"block {no} certifies, and the block before announces nothing", file=sys.stderr)
                    wrong += 1
                else:
                    certified = before[0]
                    pairs[issuer, certified] += 1
                    last = slot
            announced[issuer] += eb is not None
            print(no, slot, h, issuer, txs, eb or "-", certified or "-", sep="\t", file=f)
            before = issuer, eb
    for (a, b), n in pairs.items():
        print(a, b, n)
    for a, n in announced.items():
        print("announced", a, n)
    print("last", last)
    return 1 if wrong else 0


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv))
    except (ValueError, KeyError, IndexError) as e:
        print(f"unreadable: {e!r}", file=sys.stderr)
        sys.exit(2)
