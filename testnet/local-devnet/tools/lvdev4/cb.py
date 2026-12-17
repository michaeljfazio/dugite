"""Tiny pure-python CBOR (no Rust cbor2: its decoder panics -> BaseException on truncated input)."""
import struct
class Inc(Exception): pass
class Tag:
    __slots__ = ('tag', 'value')
    def __init__(s, t, v): s.tag = t; s.value = v
    def __eq__(s, o): return isinstance(o, Tag) and s.tag == o.tag and s.value == o.value
    def __hash__(s): return hash((s.tag, repr(s.value)))
    def __repr__(s): return f'Tag({s.tag},{s.value!r})'
class Brk: pass
BRK = Brk()
def _arg(b, i, ai):
    if ai < 24: return ai, i
    n = {24: 1, 25: 2, 26: 4, 27: 8}.get(ai)
    if n is None: raise ValueError(f'bad additional info {ai}')
    if i + n > len(b): raise Inc()
    return int.from_bytes(b[i:i+n], 'big'), i + n
def dec(b, i=0):
    if i >= len(b): raise Inc()
    ib = b[i]; mt = ib >> 5; ai = ib & 31; i += 1
    if mt == 7:
        if ai == 31: return BRK, i
        if ai == 20: return False, i
        if ai == 21: return True, i
        if ai in (22, 23): return None, i
        if ai == 25:
            if i + 2 > len(b): raise Inc()
            return struct.unpack('>e', b[i:i+2])[0], i + 2
        if ai == 26:
            if i + 4 > len(b): raise Inc()
            return struct.unpack('>f', b[i:i+4])[0], i + 4
        if ai == 27:
            if i + 8 > len(b): raise Inc()
            return struct.unpack('>d', b[i:i+8])[0], i + 8
        return ('simple', ai), i
    if ai == 31:  # indefinite
        if mt in (2, 3):
            out = b'' if mt == 2 else ''
            while True:
                v, i = dec(b, i)
                if v is BRK: return out, i
                out += v
        if mt == 4:
            out = []
            while True:
                v, i = dec(b, i)
                if v is BRK: return out, i
                out.append(v)
        if mt == 5:
            out = {}
            while True:
                k, i = dec(b, i)
                if k is BRK: return out, i
                v, i = dec(b, i); out[_key(k)] = v
        raise ValueError('bad indefinite')
    n, i = _arg(b, i, ai)
    if mt == 0: return n, i
    if mt == 1: return -1 - n, i
    if mt == 2:
        if i + n > len(b): raise Inc()
        return bytes(b[i:i+n]), i + n
    if mt == 3:
        if i + n > len(b): raise Inc()
        return bytes(b[i:i+n]).decode('utf8', 'replace'), i + n
    if mt == 4:
        out = []
        for _ in range(n):
            v, i = dec(b, i); out.append(v)
        return out, i
    if mt == 5:
        out = {}
        for _ in range(n):
            k, i = dec(b, i); v, i = dec(b, i); out[_key(k)] = v
        return out, i
    v, i = dec(b, i); return Tag(n, v), i
def _key(k):
    if isinstance(k, list): return tuple(_key(x) for x in k)
    if isinstance(k, dict): return tuple(sorted((repr(a), repr(c)) for a, c in k.items()))
    return k
def loads(b):
    v, i = dec(b, 0); return v
def _hd(mt, n):
    if n < 24: return bytes([mt << 5 | n])
    for ai, ln in ((24, 1), (25, 2), (26, 4), (27, 8)):
        if n < (1 << (8 * ln)): return bytes([mt << 5 | ai]) + n.to_bytes(ln, 'big')
    raise ValueError
def dumps(x):
    if x is False: return b'\xf4'
    if x is True: return b'\xf5'
    if x is None: return b'\xf6'
    if isinstance(x, int): return _hd(0, x) if x >= 0 else _hd(1, -1 - x)
    if isinstance(x, bytes): return _hd(2, len(x)) + x
    if isinstance(x, str): e = x.encode(); return _hd(3, len(e)) + e
    if isinstance(x, (list, tuple)): return _hd(4, len(x)) + b''.join(dumps(y) for y in x)
    if isinstance(x, dict): return _hd(5, len(x)) + b''.join(dumps(k) + dumps(v) for k, v in x.items())
    raise TypeError(type(x))
