#!/usr/bin/env python3
"""chain.py SOCK OUT.json : LocalChainSync from origin; writes the node's current best chain [(blockNo,slot,hash,issuerHash,vrfOutHex)]. Read-only."""
import sys, os, json, hashlib
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import lsq, cb
def b2(b, n=32): return hashlib.blake2b(b, digest_size=n).digest()
def run(sock, out, magic=42):
    c = lsq.N2C(sock, magic, timeout=60)
    chain = []
    while True:
        c.send(5, cb.dumps([0])); r = c.recv(5)
        if r[0] == 2:
            tg = r[1]; data = tg.value if isinstance(tg, cb.Tag) else tg
            era, i0 = cb.dec(data, 1); inner = data[i0:]
            body, _ = cb.dec(inner, 0)
            hb = body[0][0]
            _, hend = cb.dec(inner, 1)
            h = b2(inner[1:hend]).hex()
            issuer = b2(bytes(hb[3]), 28).hex()
            vrf = hb[5][0]; vrf = bytes(vrf).hex() if not isinstance(vrf, str) else vrf
            chain.append((hb[0], hb[1], h, issuer, vrf))
        elif r[0] == 1: break
        elif r[0] == 3:
            pt = r[1]
            slot = pt[0] if isinstance(pt, list) and pt else -1
            while chain and chain[-1][1] > slot: chain.pop()
        else: raise RuntimeError(f'unexpected {r[:1]}')
    json.dump(chain, open(out, 'w'))
    print(sock, len(chain), chain[-1][:3] if chain else None)
if __name__ == '__main__': run(sys.argv[1], sys.argv[2])
