#!/usr/bin/env python3
"""Compare two replies to `query ledger-state --output-text`, byte for byte.

Both replies must come from the same block. The reply is a `NewEpochState`; it is
compared field by field, and last as a whole, so a difference in a field that has
no name here still fails. cardano-node completes the DRep pulser before it writes
the reply (`finishDRepPulser`), so the frozen inputs and the completed
`RatifyState` can be compared at any block of an epoch.

What the reply cannot show: the UTxO map in it is always empty, because
cardano-node keeps the UTxO outside the state.

    compare-ledger-state.py sample <dugite> <cardano-node>
        One line per field: verdict, field, entries on both sides, note.
          PASS   equal, and there is something in it
          EMPTY  equal, but empty on both sides: nothing was measured
          FAIL   differs; the note has the offsets and the bytes of both sides
        Exit 0 nothing differs, 1 a difference (or only dugite's reply cannot be
        read), 3 cardano-node's reply cannot be read.

    compare-ledger-state.py red <reply>
        The red control. Changes one bit in one field of the reply at a time and
        requires that the comparison reports that field and no unrelated one.
        Exit 0 every change was reported, 1 one was not, 3 the reply cannot be read.

    compare-ledger-state.py round <dir> <last epoch> --need <field,...>
        The verdict over the samples of a round, one line each:
        PASS|FAIL|NOTMEASURED <tab> name <tab> detail. <dir>/samples.tsv has a
        line per attempt (epoch, phase, verdict, block, hash, note) and
        <dir>/e<epoch>-<phase>/fields.tsv the output of `sample`.
        Exit 0 all PASS, 1 a FAIL, 3 no FAIL but something was not measured.

    Every command: 2 a wrong call, 4 a crash of this script.
"""

from __future__ import annotations

import hashlib
import sys
import traceback
from functools import lru_cache
from pathlib import Path


class Unreadable(Exception):
    """The reply is not the CBOR that this script expects."""


# ---- CBOR, just enough to find an item and its end ---------------------------


def head(b: bytes, p: int) -> tuple[int, int | None, int]:
    """(major type, argument, position after the head); None = indefinite length."""
    if p >= len(b):
        raise Unreadable(f"ends at {p}")
    major, info = b[p] >> 5, b[p] & 31
    p += 1
    if info < 24:
        return major, info, p
    if info < 28:
        n = 1 << (info - 24)
        if p + n > len(b):
            raise Unreadable(f"ends at {p}")
        return major, int.from_bytes(b[p : p + n], "big"), p + n
    if info == 31:
        return major, None, p
    raise Unreadable(f"byte {b[p - 1]:#x} at {p - 1}")


def end(b: bytes, p: int) -> int:
    """The position after the item at p. No recursion: a list may nest deeply."""
    left: list[int | None] = [1]
    while left:
        if left[-1] == 0:
            left.pop()
            continue
        if left[-1] is None:
            if p < len(b) and b[p] == 0xFF:
                p += 1
                left.pop()
                continue
        else:
            left[-1] -= 1
        major, arg, p = head(b, p)
        if major in (2, 3):
            if arg is None:
                left.append(None)
            else:
                p += arg
        elif major == 4:
            left.append(arg)
        elif major == 5:
            left.append(None if arg is None else 2 * arg)
        elif major == 6:
            left.append(1)
        if p > len(b):
            raise Unreadable("ends inside an item")
    return p


@lru_cache(maxsize=4096)
def items(b: bytes, p: int) -> list[tuple[int, int]]:
    """(start, end) of the items of the array, set or map at p; the keys and values
    of a map alternate."""
    major, arg, p = head(b, p)
    if major == 6:
        major, arg, p = head(b, p)
    if major not in (4, 5):
        raise Unreadable(f"no array or map at {p}")
    count = None if arg is None else arg * (2 if major == 5 else 1)
    out: list[tuple[int, int]] = []
    while (p < len(b) and b[p] != 0xFF) if count is None else len(out) < count:
        q = end(b, p)
        out.append((p, q))
        p = q
    return out


def at(b: bytes, path: tuple[int, ...]) -> int:
    p = 0
    for i in path:
        x = items(b, p)
        if i >= len(x):
            raise Unreadable(f"element {i} of {len(x)}")
        p = x[i][0]
    return p


def load(path: str) -> bytes:
    """The reply as bytes; cardano-cli may write it as hex text."""
    b = Path(path).read_bytes()
    text = b.strip()
    if text[:1] in (b"8", b"9") and all(c in b"0123456789abcdefABCDEF" for c in text):
        b = bytes.fromhex(text.decode())
    if head(b, 0)[:2] != (4, 7):
        raise Unreadable("not a NewEpochState (an array of 7)")
    if head(b, at(b, (1,)))[0] != 0:
        raise Unreadable(
            "the layout of cardano-node 11, which has no slot before the epoch"
        )
    if end(b, 0) != len(b):
        raise Unreadable(f"{len(b) - end(b, 0)} bytes left over")
    return b


# ---- The fields --------------------------------------------------------------

# The layout of cardano-node 12.0.1, the same in Conway and Dijkstra (cardano-ledger 12.0.1,
# Shelley/LedgerState/Types.hs L396-406 NewEpochState, L507-513 LedgerState): the slot of the last
# TICK comes first, the pool distribution is gone, and the last announcement of an endorser block
# is behind the UTxO state.
LS = (4, 1)  # esLState
VSTATE = (*LS, 0, 0)
GOV = (*LS, 1, 3)  # ConwayGovState
PULSER = (*GOV, 6)
SNAPSHOT = (*PULSER, 0)  # PulsingSnapshot
RATIFY = (*PULSER, 1)  # RatifyState
ENACT = (*RATIFY, 0)  # EnactState

# name: (path, kind). map, seq and opt: the number of entries; num: the number
# itself; val: a record or a value that is never empty.
FIELDS: dict[str, tuple[tuple[int, ...], str]] = {
    "last-tick-slot": ((0,), "num"),
    "epoch": ((1,), "val"),
    "blocks-made-before": ((2,), "map"),
    "blocks-made": ((3,), "map"),
    "treasury,reserves": ((4, 0), "val"),
    "DReps": ((*VSTATE, 0), "map"),
    "committee-state": ((*VSTATE, 1), "map"),
    "dormant-epochs": ((*VSTATE, 2), "num"),
    "pools": ((*LS, 0, 1), "val"),
    "accounts": ((*LS, 0, 2, 0), "map"),
    "future-genesis-delegates": ((*LS, 0, 2, 1), "map"),
    "genesis-delegates": ((*LS, 0, 2, 2), "map"),
    "instantaneous-rewards": ((*LS, 0, 2, 3), "val"),
    "UTxO": ((*LS, 1, 0), "map"),
    "deposited": ((*LS, 1, 1), "num"),
    "fees": ((*LS, 1, 2), "num"),
    "proposal-roots": ((*GOV, 0, 0), "val"),
    "proposals": ((*GOV, 0, 1), "seq"),
    "committee": ((*GOV, 1), "opt"),
    "constitution": ((*GOV, 2), "val"),
    "parameters": ((*GOV, 3), "val"),
    "previous-parameters": ((*GOV, 4), "val"),
    "future-parameters": ((*GOV, 5), "val"),
    "pulser.proposals": ((*SNAPSHOT, 0), "seq"),
    "pulser.DRep-stake": ((*SNAPSHOT, 1), "map"),
    "pulser.DReps": ((*SNAPSHOT, 2), "map"),
    "pulser.pool-stake": ((*SNAPSHOT, 3), "map"),
    "ratify.committee": ((*ENACT, 0), "opt"),
    "ratify.constitution": ((*ENACT, 1), "val"),
    "ratify.parameters": ((*ENACT, 2), "val"),
    "ratify.previous-parameters": ((*ENACT, 3), "val"),
    "ratify.treasury": ((*ENACT, 4), "num"),
    "ratify.withdrawals": ((*ENACT, 5), "map"),
    "ratify.previous-actions": ((*ENACT, 6), "val"),
    "ratify.enacted": ((*RATIFY, 1), "seq"),
    "ratify.expired": ((*RATIFY, 2), "seq"),
    "ratify.delayed": ((*RATIFY, 3), "val"),
    "instant-stake": ((*LS, 1, 4), "val"),
    "donation": ((*LS, 1, 5), "num"),
    "last-endorser-block-announcement": ((*LS, 2), "opt"),
    "snapshots": ((4, 2), "val"),
    "non-myopic": ((4, 3), "val"),
    "reward-update": ((5,), "opt"),
    "stashed-AVVM": ((6,), "val"),
}


def _count(i: int):
    return lambda b, state: len(items(b, state[i][0]))


def _number(i: int):
    return lambda b, state: head(b, state[i][0])[1]


# Parts of the entries of a map: how many entries have one. The bytes are already
# compared with the map; this tells whether there was something to compare.
PARTS = {
    "DReps.expiry": ((*VSTATE, 0), _number(0)),
    "DReps.anchor": ((*VSTATE, 0), _count(1)),
    "DReps.deposit": ((*VSTATE, 0), _number(2)),
    "DReps.delegators": ((*VSTATE, 0), _count(3)),
    "pulser.DReps.expiry": ((*SNAPSHOT, 2), _number(0)),
    "pulser.DReps.anchor": ((*SNAPSHOT, 2), _count(1)),
}


def size(b: bytes, p: int, kind: str) -> int:
    if kind == "val":
        return 1
    if kind == "num":
        return head(b, p)[1] or 0
    return len(items(b, p)) // (2 if kind == "map" else 1)


def parts(b: bytes, path: tuple[int, ...], part) -> int:
    x = items(b, at(b, path))
    return sum(bool(part(b, items(b, v))) for v, _ in x[1::2])


# ---- Where two items differ --------------------------------------------------

SHOWN = 48  # bytes of each side in a note; both replies are kept in full


def shown(b: bytes) -> str:
    return b[:SHOWN].hex() + ("..." if len(b) > SHOWN else "")


def first_difference(a: bytes, p: int, b: bytes, q: int) -> str:
    """The first differing byte of the item at p of a and the one at q of b, its
    offsets in the replies, and both byte strings from 4 bytes before it."""
    x, y = a[p : end(a, p)], b[q : end(b, q)]
    i = next((i for i, (c, d) in enumerate(zip(x, y)) if c != d), min(len(x), len(y)))
    j = max(0, i - 4)
    return (
        f"first at byte {i} of the field ({len(x)} and {len(y)} bytes), offset "
        f"{p + i} in dugite's reply, {q + i} in cardano-node's; from 4 bytes before: "
        f"dugite {shown(x[j:])} cardano-node {shown(y[j:])}"
    )


def map_difference(a: bytes, p: int, b: bytes, q: int) -> str:
    """Which entries differ, for a map."""

    def entries(z: bytes, at_: int) -> dict[bytes, bytes]:
        x = items(z, at_)
        return {z[k:l]: z[v:w] for (k, l), (v, w) in zip(x[0::2], x[1::2], strict=True)}

    x, y = entries(a, p), entries(b, q)
    changed = sorted(k for k in x.keys() & y.keys() if x[k] != y[k])
    if x == y:
        return "the same entries in another order or encoding"
    key = (changed or sorted(x.keys() ^ y.keys()))[0]
    return (
        f"{len(changed)} entries differ, {len(x.keys() - y.keys())} only in dugite's, "
        f"{len(y.keys() - x.keys())} only in cardano-node's; entry {key.hex()}: "
        f"dugite {shown(x[key]) if key in x else 'absent'} "
        f"cardano-node {shown(y[key]) if key in y else 'absent'}"
    )


def compare(a: bytes, b: bytes) -> list[tuple[str, str, str, str]]:
    rows = []
    for name, (path, kind) in FIELDS.items():
        p, q = at(a, path), at(b, path)
        x, y = a[p : end(a, p)], b[q : end(b, q)]
        m, n = size(a, p, kind), size(b, q, kind)
        if x != y:
            note = first_difference(a, p, b, q)
            if kind == "map":
                note += "; " + map_difference(a, p, b, q)
            rows.append(("FAIL", name, f"{m}/{n}", note))
        else:
            note = hashlib.sha256(x).hexdigest()[:12]
            rows.append(("PASS" if m else "EMPTY", name, f"{m}/{n}", note))
    for name, (path, part) in PARTS.items():
        m, n = parts(a, path, part), parts(b, path, part)
        verdict = "FAIL" if m != n else "PASS" if m else "EMPTY"
        rows.append((verdict, name, f"{m}/{n}", "entries that have one"))
    if a == b:
        verdict, note = "PASS", hashlib.sha256(a).hexdigest()
    else:
        verdict, note = "FAIL", first_difference(a, 0, b, 0)
    rows.append((verdict, "whole-reply", f"{len(a)}/{len(b)}", note))
    return rows


# ---- The commands ------------------------------------------------------------

READ_ERRORS = (Unreadable, OSError, ValueError, TypeError, IndexError)


def report(rows) -> None:
    for row in rows:
        print("\t".join(row))


def genesis_pool_deposits(
    a: bytes, b: bytes, rows: list[tuple[str, str, str, str]], amount: int
) -> list[tuple[str, str, str, str]]:
    """The one difference that is known: `deposited` in epoch 0.

    cardano-node gives the pools of the genesis file a deposit, but adds it to the pot only at
    the first boundary (cardano-ledger 12.0.1, Shelley/Transition.hs L555-569 and
    Conway/Rules/Epoch.hs L357). dugite's reply has it from the start. Everything else has to be
    equal: dugite's reply with cardano-node's number in it is cardano-node's reply."""
    epoch, path = FIELDS["epoch"][0], FIELDS["deposited"][0]
    p, q = at(a, path), at(b, path)
    numbers = [head(a, at(a, epoch)), head(b, at(b, epoch)), head(a, p), head(b, q)]
    if amount <= 0 or any(n[0] != 0 for n in numbers):
        return rows
    (_, e1, _), (_, e2, _), (_, x, _), (_, y, _) = numbers
    same = a[:p] + b[q : end(b, q)] + a[end(a, p) :] == b
    if (e1, e2) != (0, 0) or x - y != amount or not same:
        return rows
    note = f"dugite has the deposits of the genesis pools, {amount}, before the first boundary"
    return [
        ("KNOWN", r[1], r[2], note) if r[1] in ("deposited", "whole-reply") else r
        for r in rows
    ]


def sample(dugite: str, cardano: str, pool_deposits: int = 0) -> int:
    try:
        b = load(cardano)
        compare(b, b)  # the paths fit this reply
    except READ_ERRORS as e:
        report([("UNREADABLE", "cardano-node", "-", f"{type(e).__name__}: {e}")])
        return 3
    try:
        a = load(dugite)
        rows = genesis_pool_deposits(a, b, compare(a, b), pool_deposits)
    except READ_ERRORS as e:
        note = f"dugite's reply cannot be read, cardano-node's can: {type(e).__name__}: {e}"
        report([("FAIL", "whole-reply", "-", note)])
        return 1
    report(rows)
    return 1 if any(r[0] == "FAIL" for r in rows) else 0


def red_targets(b: bytes) -> dict[str, tuple[int, set[str]]]:
    """field: (the byte to change, the fields that may be reported with it)."""
    out = {}
    for name, part in (
        ("DReps", "DReps.expiry"),
        ("pulser.DReps", "pulser.DReps.expiry"),
    ):
        x = items(b, at(b, FIELDS[name][0]))
        if x:  # the last byte of the first DRep's expiry
            out[name] = (items(b, x[1][0])[0][1] - 1, {name, part})
    for name in ("treasury,reserves", "ratify.delayed", "dormant-epochs"):
        out[name] = (end(b, at(b, FIELDS[name][0])) - 1, {name})
    return out


def red(reply: str) -> int:
    try:
        b = load(reply)
        compare(b, b)
        targets = red_targets(b)
    except READ_ERRORS as e:
        report([("UNREADABLE", "red-control", f"{type(e).__name__}: {e}")])
        return 3
    missed = 0
    for name, (byte, related) in targets.items():
        changed = bytearray(b)
        changed[byte] ^= 1
        found = {r[1] for r in compare(bytes(changed), b) if r[0] == "FAIL"}
        good = {name, "whole-reply"} <= found <= related | {"whole-reply"}
        missed += not good
        report(
            [
                (
                    "PASS" if good else "FAIL",
                    name,
                    f"one bit changed at offset {byte}, reported: "
                    + (" ".join(sorted(found)) or "nothing"),
                )
            ]
        )
    return 1 if missed else 0


def round_verdict(
    folder: str, last_epoch: int, need: list[str]
) -> list[tuple[str, str, str]]:
    base = Path(folder)
    table = base / "samples.tsv"
    lines = table.read_text().splitlines() if table.exists() else []
    samples = [line.split("\t") for line in lines]
    if not samples:
        return [("NOTMEASURED", "samples", "no sample was taken")]
    out = []
    compared: set[int] = set()
    filled: dict[str, list[str]] = {n: [] for n in need}
    for epoch, phase, verdict, block, tip, note in samples:
        name = f"e{epoch}-{phase}"
        where = f"epoch {epoch}, {phase}, block {block}, {tip}"
        if verdict == "NOTMEASURED":
            out.append((verdict, name, f"{where}: {note}"))
            continue
        compared.add(int(epoch))
        rows = [
            r.split("\t", 3)
            for r in (base / name / "fields.tsv").read_text().splitlines()
        ]
        for r in rows:
            if r[0] == "PASS" and r[1] in filled:
                filled[r[1]].append(name)
        bad = [f"{r[1]} {r[2]}: {r[3]}" for r in rows if r[0] == "FAIL"]
        if verdict == "PASS" and not bad and rows:
            empty = " ".join(r[1] for r in rows if r[0] == "EMPTY")
            known = [r[3] for r in rows if r[0] == "KNOWN"]
            equal = f"equal except: {known[0]}" if known else "equal"
            detail = (
                f"{where}: whole reply {equal}; empty on both sides: {empty or 'none'}"
            )
            out.append(("PASS", name, detail))
        else:
            out.append(("FAIL", name, f"{where}: " + (" | ".join(bad) or note)))
    # The sampler may start after the early phase of its first epoch, and the round
    # may end before the late phase of its last one. Every other phase is due.
    first = int(samples[0][0])
    newest = max(int(s[0]) for s in samples)
    if last_epoch < newest:
        # The caller could not read the tip, and with a smaller number fewer epochs
        # would be due.
        detail = f"the caller says {last_epoch}, but epoch {newest} was sampled"
        out.append(("NOTMEASURED", "last-epoch", detail))
        last_epoch = newest
    due = [(e, p) for e in range(first, last_epoch + 1) for p in ("early", "late")]
    taken = {(int(s[0]), s[1]) for s in samples}
    for epoch, phase in due:
        if (epoch, phase) not in taken | {(first, "early"), (last_epoch, "late")}:
            detail = "no sample was taken in this phase"
            out.append(("NOTMEASURED", f"e{epoch}-{phase}", detail))
    for epoch in range(first, last_epoch + 1):
        if epoch not in compared:
            detail = "no comparison in this epoch"
            out.append(("NOTMEASURED", f"epoch-{epoch}", detail))
    for n in need:
        if filled[n]:
            out.append(("PASS", n, f"not empty and equal in {' '.join(filled[n])}"))
        else:
            out.append(("NOTMEASURED", n, "never both equal and not empty"))
    return out


def command(argv: list[str]) -> int:
    if len(argv) in (3, 4) and argv[0] == "sample":
        return sample(argv[1], argv[2], int(argv[3]) if len(argv) == 4 else 0)
    if len(argv) == 2 and argv[0] == "red":
        return red(argv[1])
    if len(argv) == 5 and argv[0] == "round" and argv[3] == "--need":
        need = argv[4].split(",")
        unknown = set(need) - FIELDS.keys() - PARTS.keys()
        if unknown:
            print("unknown field:", *sorted(unknown), file=sys.stderr)
            return 2
        rows = round_verdict(argv[1], int(argv[2]), need)
        report(rows)
        verdicts = {r[0] for r in rows}
        return 1 if "FAIL" in verdicts else 3 if "NOTMEASURED" in verdicts else 0
    print(__doc__, file=sys.stderr)
    return 2


def main(argv: list[str]) -> int:
    try:
        return command(argv)
    except Exception:  # Python's own code for a crash is 1, which means a difference
        traceback.print_exc()
        return 4


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
