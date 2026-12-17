#!/usr/bin/env python3
"""f1758.py LOGDIR T1 T2 : #1758 counters on dugite-bp.log within [T1,T2] (UTC 'YYYY-MM-DDTHH:MM:SS').
Patterns (exact, applied to dugite-bp.log; same strings exist in 5cb0feebde and 0ac2659395 mod.rs):
  leadership evaluations : r'forge: TraceStartLeadershipCheck current_slot=(\\d+)'   (per-slot count)
  forged blocks          : r'forge: TraceForgedBlock slot=(\\d+) .*block_hash=([0-9a-f]+)'  (per-slot count)
  own slot battle        : r'TraceSlotBattle.*competing_with=([0-9a-f]+)' with competing_with in this log's own TraceForgedBlock hashes
  didnt adopt            : 'TraceDidntAdoptBlock' ; also 'stored as fork'
  stall opportunity      : TraceStartLeadershipCheck wall time - slot start >= 0.2 s / >= 0.5 s; slot start = per-run systemStart estimated as the median of (log time - slot) over the run's first 600 checks."""
import sys, re, datetime, statistics, collections
logdir, t1, t2 = sys.argv[1:4]
def ep(s): return datetime.datetime.strptime(s.rstrip('Z'), '%Y-%m-%dT%H:%M:%S.%f').replace(tzinfo=datetime.timezone.utc).timestamp()
chk = collections.Counter(); fg = collections.Counter(); hashes = set(); first = {}; offs = []; battle = []; didnt = 0; stored = 0
rows = []
for ln in open(f'{logdir}/dugite-bp.log', errors='replace'):
    if 'forge:' not in ln: continue
    ts = ln[:26]
    m = re.search(r'forge: TraceStartLeadershipCheck current_slot=(\d+)', ln)
    if m:
        s = int(m.group(1)); t = ep(ts); 
        if len(offs) < 600: offs.append(t - s)
        rows.append((ts, s, t))
        continue
    inw = t1 <= ts[:19] <= t2
    m = re.search(r'forge: TraceForgedBlock slot=(\d+) .*block_hash=([0-9a-f]+)', ln)
    if m:
        hashes.add(m.group(2))
        if inw: fg[int(m.group(1))] += 1
        continue
    m = re.search(r'TraceSlotBattle.*competing_with=([0-9a-f]+)', ln)
    if m and inw: battle.append((ts, m.group(1)))
    if 'TraceDidntAdoptBlock' in ln and inw: didnt += 1
    if 'stored as fork' in ln and inw: stored += 1
base = statistics.median(offs)
d = []
for ts, s, t in rows:
    if t1 <= ts[:19] <= t2:
        chk[s] += 1; d.append((t - s - base) * 1000)
own = sum(1 for _, h in battle if h in hashes)
q = lambda a, p: sorted(a)[min(len(a)-1, int(len(a)*p))]
print(f'window {t1}..{t2}: checks {sum(chk.values())} over {len(chk)} slots; slots with >1 leadership evaluation: {sum(1 for v in chk.values() if v>1)}')
print(f'forged blocks {sum(fg.values())} in {len(fg)} slots; slots with >1 forged block: {sum(1 for v in fg.values() if v>1)} {[s for s,v in fg.items() if v>1]}')
print(f'TraceSlotBattle lines {len(battle)}, competitor = dugite-bp OWN block: {own}; TraceDidntAdoptBlock {didnt}; "stored as fork" {stored}')
print(f'check start delay vs slot start (ms): p50 {q(d,.5):.1f} p99 {q(d,.99):.1f} max {max(d):.1f}; STALL OPPORTUNITIES >=0.2 s: {sum(1 for x in d if x>=200)}, >=0.5 s: {sum(1 for x in d if x>=500)}, >=1 s: {sum(1 for x in d if x>=1000)}')
