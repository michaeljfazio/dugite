#!/usr/bin/env python3
"""winrep.py LOGDIR T1 T2 LOADTSV|- : per-window table. T1/T2 'YYYY-MM-DDTHH:MM:SS' UTC.
Pattern (identical every window, both dugite logs): grep -E 'demoting hot -> warm|did not drain to zero'
Late block = forge->cardano-bp AddedToCurrentChain > 1000 ms. 'tied' = forge time within [demotion-1s, demotion+12s]."""
import sys, re, datetime, statistics
logdir, t1, t2, lt = sys.argv[1:5]
def ep(s): return datetime.datetime.strptime(s.rstrip('Z'), '%Y-%m-%dT%H:%M:%S.%f').replace(tzinfo=datetime.timezone.utc).timestamp()
inw = lambda ts: t1 <= ts[:19] <= t2
dur = (ep(t2+'.0')-ep(t1+'.0'))
PAT = re.compile(r'demoting hot -> warm|did not drain to zero')
dem = {}
for n in ('dugite-bp', 'dugite-relay'):
    dem[n] = []
    for ln in open(f'{logdir}/{n}.log', errors='replace'):
        if PAT.search(ln) and inw(ln[:19]): dem[n].append(ln[:26] + ' ' + ('demote' if 'demoting' in ln else 'nodrain'))
forge = {}
for ln in open(f'{logdir}/dugite-bp.log', errors='replace'):
    m = re.match(r'(\S+)Z\s+INFO forge: TraceForgedBlock slot=(\d+) block_no=\d+ block_hash=([0-9a-f]+)', ln)
    if m and inw(m.group(1)): forge[m.group(3)] = (ep(m.group(1)), int(m.group(2)))
card = {}
for ln in open(f'{logdir}/cardano-bp.log', errors='replace'):
    if 'AddedToCurrentChain' not in ln and 'SwitchedToAFork' not in ln: continue
    m = re.search(r'"at":"([^"]+)Z".*?"newtip":"([0-9a-f]{64})', ln)
    if m and m.group(2) in forge: card.setdefault(m.group(2), ep(m.group(1)))
late = [(forge[h][1], forge[h][0], (card[h]-forge[h][0])*1000) for h in forge if h in card and (card[h]-forge[h][0]) > 1.0]
missing = [h for h in forge if h not in card]
dts = [ep(l[:26].rstrip('Z')[:26]) for l in dem['dugite-bp'] + dem['dugite-relay'] if 'demote' in l]
tied = [x for x in late if any(d-1 <= x[1] <= d+12 for d in dts)]
print(f'window {t1}Z..{t2}Z duration {dur/60:.1f} min ({dur/3600:.3f} h)')
print(f'blocks forged {len(forge)}, reached cardano-bp {len(card)}, missing {len(missing)}')
for n in dem:
    print(f'{n}: matches {len(dem[n])}  ({sum("demote" in l for l in dem[n])} demoting, {sum("nodrain" in l for l in dem[n])} did-not-drain); per hour {len(dem[n])/(dur/3600):.2f}')
    for l in dem[n]: print('   ', l)
print(f'late blocks (>1 s e2e): {len(late)}  -> ' + '; '.join(f'slot {s} {ms:.0f} ms' for s, _, ms in late), f'| tied to a demotion: {len(tied)}')
if lt != '-':
    rows = [l.split('\t') for l in open(lt) if t1 <= l[:19] <= t2]
    l1 = [float(r[1].split()[0]) for r in rows]; busy = [100-float(r[2].split()[2]) for r in rows if len(r[2].split()) == 3]
    print(f'loadavg1 min/median/max {min(l1)}/{statistics.median(l1)}/{max(l1)} ({len(rows)} samples); host CPU busy median {statistics.median(busy):.1f}% max {max(busy):.1f}%')
