#!/usr/bin/env python3
"""Minimal N2C LocalStateQuery client (no build needed): pinned MsgAcquire SpecificPoint + queries.
usage: lsq.py tip SOCK | lsq.py ness SOCK SLOT HASHHEX OUT.hex | lsq.py pin SOCK MAGIC ... (see main)
"""
import socket, struct, time, io, sys, select, binascii, os
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import cb as cbor2

def dec_one(b):
    return cbor2.dec(b, 0)

class N2C:
    def __init__(self, path, magic=42, timeout=30):
        self.s = socket.socket(socket.AF_UNIX); self.s.settimeout(timeout); self.s.connect(path)
        self.buf = {}
        vers = {}
        for v in range(16, 24):
            vers[v | 0x8000] = [magic] if v == 16 else [magic, False]
        self.send(0, cbor2.dumps([0, vers]))
        r = self.recv(0)
        assert r[0] == 1, f"handshake refused: {r}"
        self.version = r[1] & 0x7fff
    def send(self, proto, payload):
        for i in range(0, len(payload), 12288):
            c = payload[i:i+12288]
            self.s.sendall(struct.pack('>IHH', int(time.time()*1e6) & 0xffffffff, proto, len(c)) + c)
    def _rd(self, n):
        out = b''
        while len(out) < n:
            c = self.s.recv(n - len(out))
            if not c: raise EOFError("bearer closed")
            out += c
        return out
    def recv(self, proto):
        buf = self.buf.setdefault(proto, b'')
        while True:
            h = self._rd(8); _, p, ln = struct.unpack('>IHH', h)
            data = self._rd(ln) if ln else b''
            if (p & 0x7fff) != proto: continue
            buf += data
            if select.select([self.s], [], [], 0)[0]: continue
            try:
                v, used = dec_one(buf)
            except cbor2.Inc:
                continue
            except Exception:
                continue
            self.buf[proto] = buf[used:]
            self.raw = buf[:used]
            return v
    def acquire_at(self, slot, hashhex):
        self.send(7, cbor2.dumps([0, [slot, bytes.fromhex(hashhex)]]))
        r = self.recv(7)
        if r[0] != 1: raise RuntimeError(f"acquire refused: {r}")
    def acquire_tip(self):
        self.send(7, cbor2.dumps([8])); r = self.recv(7)
        if r[0] != 1: raise RuntimeError(f"acquire tip refused: {r}")
    def query(self, q):
        self.send(7, cbor2.dumps([3, q])); return self.recv(7)
    def chain_point(self):
        r = self.query([3]); assert r[0] == 4, r
        p = r[1]
        return (p[0], p[1].hex()) if p else None
    def era(self):
        r = self.query([0, [2, [1]]]); assert r[0] == 4, r; return r[1]
    def shelley(self, tag):
        era = self.era()
        return self.query([0, [0, [era, [tag]]]])
    def release(self):
        self.send(7, cbor2.dumps([5]))
    def done(self):
        try: self.send(7, cbor2.dumps([7]))
        except Exception: pass
        try: self.s.close()
        except Exception: pass

def tip(sock, magic=42):
    c = N2C(sock, magic); c.acquire_tip(); p = c.chain_point(); c.release(); c.done(); return p

def ness(sock, slot, hashhex, out, magic=42):
    c = N2C(sock, magic); c.acquire_at(slot, hashhex)
    r = c.shelley(12); open(out, 'w').write(c.raw.hex()); c.release(); c.done(); return len(c.raw)

if __name__ == '__main__':
    a = sys.argv
    if a[1] == 'tip':
        p = tip(a[2], int(a[3]) if len(a) > 3 else 42); print(p[0], p[1])
    elif a[1] == 'ness':
        print(ness(a[2], int(a[3]), a[4], a[5], int(a[6]) if len(a) > 6 else 42))
