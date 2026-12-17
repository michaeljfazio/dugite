#!/usr/bin/env python3
"""d1.py LOGDIR T1 T2 : forge(bp TraceForgedBlock) -> relay 'Chain extended' -> cardano-bp AddedToCurrentChain latencies (ms), per block, same host clock."""
import sys, re, os, json, datetime
logdir, t1, t2 = sys.argv[1], sys.argv[2], sys.argv[3]
def ep(s): return datetime.datetime.strptime(s.rstrip('Z'), '%Y-%m-%dT%H:%M:%S.%f').replace(tzinfo=datetime.timezone.utc).timestamp()
def pct(a, p): a = sorted(a); return a[min(len(a)-1, int(len(a)*p))] if a else float('nan')
forge = {}
for ln in open(f'{logdir}/dugite-bp.log', errors='replace'):
    m = re.match(r'(\S+)Z\s+INFO forge: TraceForgedBlock slot=(\d+) block_no=\d+ block_hash=([0-9a-f]+) txs=(\d+)', ln)
    if m and t1 <= m.group(1) <= t2: forge[m.group(3)] = (ep(m.group(1)), int(m.group(2)), int(m.group(4)))
rel = {}
for ln in open(f'{logdir}/dugite-relay.log', errors='replace'):
    m = re.match(r'(\S+)Z\s+INFO dugite_node::node: Chain extended .*hash=([0-9a-f]+)', ln)
    if m and m.group(2) in forge: rel.setdefault(m.group(2), ep(m.group(1)))
card = {}
for ln in open(f'{logdir}/cardano-bp.log', errors='replace'):
    if 'AddedToCurrentChain' not in ln and 'SwitchedToAFork' not in ln: continue
    m = re.search(r'"at":"([^"]+)Z".*?"newtip":"([0-9a-f]{64})', ln)
    if m and m.group(2) in forge: card.setdefault(m.group(2), ep(m.group(1)))
def stats(name, xs): print(f'{name}: n={len(xs)} p50={pct(xs,.5):.1f} p90={pct(xs,.9):.1f} p99={pct(xs,.99):.1f} max={max(xs or [0]):.1f} ms')
for lab, flt in (('all blocks', lambda t: True), ('blocks with txs>=3', lambda t: t >= 3), ('empty blocks', lambda t: t == 0)):
    hs = [h for h, f in forge.items() if flt(f[2])]
    stats(f'[{lab}] forge->relay', [(rel[h]-forge[h][0])*1000 for h in hs if h in rel])
    stats(f'[{lab}] relay->cardano', [(card[h]-rel[h])*1000 for h in hs if h in rel and h in card])
    stats(f'[{lab}] forge->cardano (end-to-end)', [(card[h]-forge[h][0])*1000 for h in hs if h in card])
print(f'forged={len(forge)} seen_by_relay={len(rel)} seen_by_cardano={len(card)} missing_at_cardano={[ (forge[h][1]) for h in forge if h not in card][:10]}')
