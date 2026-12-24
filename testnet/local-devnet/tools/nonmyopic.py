#!/usr/bin/env python3
"""GetNonMyopicMemberRewards (Shelley query tag 2) of dugite against cardano-node, byte for byte.

With it the two other queries on the live stake: GetRewardInfoPools (18) and
GetStakeDistribution2 (37).

usage: python3 -I nonmyopic.py STAGE SETUP.json OUT_DIR CARDANO_SOCK NAME=DUGITE_SOCK...

STAGE is what the ledger state must show for the comparison to mean something, read from
cardano-node's own replies (tags 2, 18, 36 and 37), never from dugite's:
  always    the live total stake (37) is neither that of the `set` snapshot (36) nor the part of
            it in the registered pools, so a reply with a wrong one of them is seen
  before    the pool that will retire is registered and its delegator has stake
  retired   that pool is gone and its delegator is still asked for
  final     a pool below its pledge, one that missed its blocks and still pays something, one
            without history, and more ranked pools than nOpt
SETUP.json: {"magic", "pools": {"forging", "missed", "below", "retiring", "fresh"}, "keys":
{"forging", "missed", "below", "retiring"}, "coins": [..]}, hashes in hex.

Exit 0: every reply is the same and the state shows the stage. 1: a reply differs, or dugite
refuses what cardano-node answers. 2: not measured (a socket, the point, or the stage).
"""
import json, os, struct, sys, time
from fractions import Fraction
from math import exp, floor, log
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), 'lvdev4'))
import cb
import lsq


class NotMeasured(Exception):
    pass


def query_set(setup):
    """tag(258) of `Either Coin (Credential Staking)`, ascending: coins, scripts, keys."""
    coins = sorted(set(setup['coins']))
    keys = sorted(set(bytes.fromhex(k) for k in setup['keys'].values()) | {b'\x5a' * 28})
    items = [[0, c] for c in coins] + [[1, [1, b'\x5a' * 28]]] + [[1, [0, k]] for k in keys]
    return b'\xd9\x01\x02' + cb.dumps(items), len(items)


class Node:
    """One client held on one acquired point."""

    def __init__(self, name, path, magic):
        self.name = name
        try:
            self.c = lsq.N2C(path, magic=magic, timeout=60)
        except (OSError, EOFError, AssertionError) as e:
            raise NotMeasured(f'{name}: no connection: {e!r}')

    def raw(self, tag, argument=b''):
        """The whole MsgResult of `BlockQuery (QueryIfCurrent (era, [tag, argument]))`."""
        inner = cb._hd(4, 2 if argument else 1) + cb.dumps(tag) + argument
        era = self.c.era()
        q = b'\x82\x03' + b'\x82\x00' + b'\x82\x00' + b'\x82' + cb.dumps(era) + inner
        self.c.send(7, q)
        r = self.c.recv(7)
        if r[0] != 4:
            raise NotMeasured(f'{self.name}: tag {tag} answered with message {r[0]}')
        return self.c.raw, r[1]


def member_rewards(result):
    """{key: {pool: lovelace}} of a tag 2 reply; `result` is the HFC success wrapper [map]."""
    if not isinstance(result, list) or len(result) != 1 or not isinstance(result[0], dict):
        raise NotMeasured('tag 2: not a success reply')
    return result[0]


def reward_info(result):
    (params, pools), = result
    n_opt, a0, pot, total = params
    q = lambda t: Fraction(t.value[0], t.value[1])
    names = ('stake', 'pledge', 'owner', 'cost', 'margin', 'perf')
    out = {k.hex(): dict(zip(names, v)) for k, v in pools.items()}
    for p in out.values():
        p['margin'] = q(p['margin'])
    return dict(n_opt=n_opt, a0=q(a0), pot=pot, total=total, pools=out)


def expected(info, no_history, coins, ranked=True):
    """cardano-ledger 8af7a3a915's formula (PoolRank.hs, Wallet.hs, Rewards.hs) on what
    cardano-node itself reports, for the amounts. `ranked=False` treats every pool as top."""
    Q, total, r, a0 = Fraction, info['total'], info['pot'], info['a0']
    z0 = Q(1, info['n_opt'] or 1)
    part = lambda x: Q(x, total) if total else Q(0)

    def desirability(p):
        f = p['perf'] * float(r * (z0 + min(Q(p['pledge'], max(1, total)), z0) * a0)) / float(1 + a0)
        return 0.0 if f <= float(p['cost']) else (f - float(p['cost'])) * (1 - float(p['margin']))
    rank = [(k, desirability(p)) for k, p in sorted(info['pools'].items()) if k not in no_history]
    top = {k for k, _ in sorted(rank, key=lambda e: -e[1])[:info['n_opt']]}
    out = {}
    for c in coins:
        t, row = part(c), {}
        for k, p in info['pools'].items():
            row[k] = 0
            if p['pledge'] > p['owner']:
                continue
            s = part(p['pledge'])
            nm = max(part(p['stake']) + t, z0) if k in top or not ranked else s + t
            sg, pl = min(nm, z0), min(s, z0)
            f = floor(Q(r) / (1 + a0) * (sg + pl * a0 * ((sg - pl * ((z0 - sg) / z0)) / z0)))
            hat = floor(p['perf'] * float(f))
            if hat > p['cost']:
                row[k] = floor((hat - p['cost']) * (1 - p['margin']) * t / nm)
        out[c] = row
    return out, len(rank)


def pool_distr_total(result):
    """`pdTotalActiveStake` of a tag 36 or 37 reply."""
    (_, total), = result
    return total


def set_stake_of(pools, result):
    """The stake in a tag 36 reply of `pools` alone (`individualTotalPoolStake`)."""
    (distr, _), = result
    return sum(entry[1] for pool, entry in distr.items() if pool.hex() in pools)


def stage_faults(stage, setup, rewards, info, live_total, set_total, set_registered):
    """What cardano-node's replies do NOT show of the stage. Empty: the stage is there."""
    pool, key = setup['pools'], {k: (1, (0, bytes.fromhex(v))) for k, v in setup['keys'].items()}
    faults = []

    def need(ok, what):
        if not ok:
            faults.append(what)
    big = (0, max(setup['coins']))
    need(info['pot'] > 0, 'the reward pot is 0')
    need(live_total != set_total, f'the live total stake equals the set snapshot\'s: {live_total}')
    need(live_total != set_registered,
         f'the live total stake equals the registered pools\' in the set snapshot: {live_total}')
    need(any(rewards[big].values()), 'no pool pays the largest amount anything')
    need(any(rewards[key['forging']].values()), 'the delegator of the forging pool gets nothing')
    listed = set(k.hex() for k in rewards[big])
    need(listed == set(info['pools']), 'tags 2 and 18 list different pools')
    if stage == 'before':
        need(pool['retiring'] in listed, 'the retiring pool is not registered')
        need(any(rewards[key['retiring']].values()), 'its delegator has no stake')
        return faults
    need(pool['retiring'] not in listed, 'the retired pool is still registered')
    if stage == 'final':
        absent = [n for n in ('forging', 'missed', 'below', 'fresh') if pool[n] not in listed]
        need(not absent, f'not registered: {absent}')
        if absent:
            return faults
        p = {n: info['pools'][pool[n]] for n in ('forging', 'missed', 'below', 'fresh')}
        need(p['below']['pledge'] > p['below']['owner'], 'no pool is below its pledge')
        need(all(row[bytes.fromhex(pool['below'])] == 0 for row in rewards.values()),
             'the pool below its pledge pays something')
        need(p['missed']['perf'] < 0.5 < p['forging']['perf'], 'the estimates show no missed blocks: '
             f"{p['missed']['perf']} and {p['forging']['perf']}")
        need(any(rewards[(0, c)][bytes.fromhex(pool['missed'])] for c in setup['coins']),
             'the pool with missed blocks pays nothing for any amount')
        need(p['fresh']['perf'] == 0.885, f"the fresh pool has a history: {p['fresh']['perf']}")
        fresh = {pool['fresh']}
        # Whether the ranking matters is judged by our reading of the Haskell source, so that
        # has to give cardano-node's own amounts first.
        port = expected(info, fresh, setup['coins'])[0]
        haskell = {c: {k.hex(): v for k, v in rewards[(0, c)].items()} for c in setup['coins']}
        need(port == haskell, 'the formula as read from the source does not give cardano-node\'s amounts')
        need(port != expected(info, fresh, setup['coins'], False)[0], 'the ranking changes no amount')
    return faults


def first_difference(a, b):
    n = next((i for i, (x, y) in enumerate(zip(a, b)) if x != y), min(len(a), len(b)))
    return f'lengths {len(a)} and {len(b)}, first at byte {n}: {a[n:n+12].hex()} and {b[n:n+12].hex()}'


def key_name(k):
    return f'{k[1]} lovelace' if k[0] == 0 else f"{('key', 'script')[k[1][0]]} {k[1][1].hex()[:8]}"


def acquire(cardano, node, budget):
    """Both on cardano-node's tip. dugite may be a moment behind, so ask again."""
    cardano.c.acquire_tip()
    point = cardano.c.chain_point()
    if point is None:
        raise NotMeasured('cardano-node is at genesis')
    end = time.time() + budget
    while True:
        try:
            node.c.acquire_at(*point)
            break
        except RuntimeError as e:
            if time.time() > end:
                raise NotMeasured(f'{node.name} does not acquire {point}: {e}')
            time.sleep(1)
    if node.c.chain_point() != point:
        raise NotMeasured(f'{node.name} acquired another point')
    return point


def compare(stage, setup, out, cardano_path, name, path, budget=30):
    cardano = Node('cardano-node', cardano_path, setup['magic'])
    node = Node(name, path, setup['magic'])
    point = acquire(cardano, node, budget)
    if cardano.c.version != node.c.version:
        raise NotMeasured(f'versions {cardano.c.version} and {node.c.version}')
    argument, asked = query_set(setup)
    raw2, result2 = cardano.raw(2, argument)
    raw18, result18 = cardano.raw(18)
    raw37, result37 = cardano.raw(37)
    _, result36 = cardano.raw(36, b'\x80')  # Nothing: every pool
    base = os.path.join(out, f'{stage}-{name}')
    for suffix, raw in (('cardano.tag2', raw2), ('cardano.tag18', raw18), ('cardano.tag37', raw37)):
        open(f'{base}.{suffix}.hex', 'w').write(raw.hex())
    rewards, info = member_rewards(result2), reward_info(result18)
    live_total, set_total = pool_distr_total(result37), pool_distr_total(result36)
    set_registered = set_stake_of(info['pools'], result36)
    if len(rewards) != asked:
        raise NotMeasured(f'cardano-node answered {len(rewards)} of {asked} keys')
    print(f'{stage} {name}: point {point[0]}.{point[1][:16]}, version {node.c.version}, '
          f"{asked} keys, {len(info['pools'])} pools, nOpt {info['n_opt']}, pot {info['pot']}")
    listed = sum(p['stake'] for p in info['pools'].values())
    print(f'  total stake: live {live_total}, set snapshot {set_total}, '
          f'of it in the registered pools {set_registered}, '
          f'live outside the listed pools {live_total - listed}')
    for what, pid in setup['pools'].items():
        if pid in info['pools']:
            p = info['pools'][pid]
            print(f"  {what:8} {pid[:12]} stake {p['stake']} pledge {p['pledge']} owner {p['owner']} "
                  f"estimate {p['perf']!r}")
        else:
            print(f'  {what:8} {pid[:12]} not registered')
    faults = stage_faults(stage, setup, rewards, info, live_total, set_total, set_registered)
    for f in faults:
        print(f'  STAGE NOT SHOWN: {f}')

    same = True
    for tag, arg, raw in ((2, argument, raw2), (18, b'', raw18), (37, b'', raw37)):
        try:
            mine, value = node.raw(tag, arg)
        except NotMeasured as e:
            print(f'  tag {tag}: DIFFERS: cardano-node answers, {e}')
            same = False
            continue
        open(f'{base}.{name}.tag{tag}.hex', 'w').write(mine.hex())
        if mine == raw:
            print(f'  tag {tag}: SAME, {len(raw)} bytes')
            continue
        same = False
        print(f'  tag {tag}: DIFFERS (cardano-node, {name}): {first_difference(raw, mine)}')
        if tag == 2 and isinstance(value, list) and len(value) == 1 and isinstance(value[0], dict):
            shown = 0
            for k in rewards:
                a, b = rewards[k], value[0].get(k)
                for pid in sorted(set(a) | set(b or {})):
                    x, y = a.get(pid), (b or {}).get(pid)
                    if x != y and shown < 20:
                        shown += 1
                        print(f'    {key_name(k)}, pool {pid.hex()[:12]}: {x} and {y}')
    for n in (cardano, node):
        n.c.release()
        n.c.done()
    if not same:
        return 1
    return 2 if faults else 0


def main(argv):
    if len(argv) < 5 or argv[0] not in ('before', 'retired', 'final'):
        print(__doc__)
        return 2
    stage, setup_path, out, cardano_path = argv[:4]
    setup = json.load(open(setup_path))
    os.makedirs(out, exist_ok=True)
    results = []
    for spec in argv[4:]:
        name, _, path = spec.partition('=')
        try:
            results.append(compare(stage, setup, out, cardano_path, name, path))
        except (NotMeasured, OSError, EOFError, RuntimeError, AssertionError) as e:
            print(f'{stage} {name}: NOT MEASURED: {e}')
            results.append(2)
    verdict = 1 if 1 in results else 2 if 2 in results else 0
    print(f"{stage}: {('SAME', 'DIFFERS', 'NOT MEASURED')[verdict]} ({len(results)} dugite nodes)")
    return verdict


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
