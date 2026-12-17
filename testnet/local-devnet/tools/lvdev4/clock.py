#!/usr/bin/env python3
"""clock.py LOG SYSTEMSTART S1 S2 : leadership checks per slot in [S1,S2]: missed, duplicates, delta (check time - exact slot start) in ms."""
import sys, re, datetime, calendar, time, collections
log, ss, s1, s2 = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4])
t0 = calendar.timegm(time.strptime(ss, '%Y-%m-%dT%H:%M:%SZ'))
cnt = collections.Counter(); delta = {}
for ln in open(log, errors='replace'):
    m = re.match(r'(\S+)Z\s+INFO forge: TraceStartLeadershipCheck current_slot=(\d+)', ln)
    if not m: continue
    s = int(m.group(2))
    if not (s1 <= s <= s2): continue
    t = datetime.datetime.strptime(m.group(1), '%Y-%m-%dT%H:%M:%S.%f').replace(tzinfo=datetime.timezone.utc).timestamp()
    cnt[s] += 1; d = (t - (t0 + s)) * 1000
    delta[s] = min(delta.get(s, 1e9), d)
miss = [s for s in range(s1, s2 + 1) if cnt[s] == 0]; dup = [s for s in cnt if cnt[s] > 1]
ds = sorted(delta.values())
q = lambda p: ds[min(len(ds)-1, int(len(ds)*p))]
print(f'slots {s1}..{s2} n={s2-s1+1} checked={len(cnt)} missed={len(miss)} dup={len(dup)} delta_ms min={ds[0]:.3f} p50={q(.5):.3f} p99={q(.99):.3f} max={ds[-1]:.3f} negative={sum(1 for x in ds if x<0)} >=100ms={sum(1 for x in ds if x>=100)}')
if miss: print('missed (first 20):', miss[:20])
if dup: print('dup (first 20):', dup[:20])
