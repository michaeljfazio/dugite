#!/usr/bin/env python3
"""Diff dugite's `dump-snapshot` output against cardano-streamer's, epoch by epoch.

    scripts/validation/diff-cstreamer-dumps.py \
        --dugite  reports/mainnet-exactness/dugite \
        --cstreamer reports/mainnet-exactness/cstreamer \
        [--json report.json] [--max-examples N]

Both sides dump at the SAME instant — the first block of the new epoch, after
every boundary transition has been applied, labelled with the NEW epoch.
cardano-streamer's README states this outright ("all fields reflect the
post-boundary state") and dugite's `run_dump_snapshot` writes post-`apply_block`
when `current_epoch > last_epoch`. Verify that before trusting any output here:
different instants inside one boundary make every epoch look divergent for a
reason that is not a bug.

WHY BISECTION RATHER THAN A SINGLE END-STATE NUMBER
---------------------------------------------------
A single number at the tip cannot distinguish a step change from a slow drift,
and those have completely different causes. #1073's predecessor investigation
burned ten hypotheses on one tail number. This reports the FIRST epoch at which
each field path diverges.

WHAT GETS COMPARED: EVERYTHING
------------------------------
This walks both JSON trees and compares every leaf, rather than a whitelist of
interesting fields. The first version of this tool DID use a whitelist, and it
silently never compared `rupdApplied`, `poolDistribution`, `snapshots`,
`conwayGov` or `instantaneousRewards` — five of cardano-streamer's largest
fields, including the entire mark/set/go stake state. A whitelist reports full
marks for whatever it happens to list, which is the defect class this tool
exists to catch.

ERA AWARENESS
-------------
Eras carry different ledger information, so a field's absence is only
meaningful relative to its era:

  * cardano-streamer emits NOTHING for Byron epochs — `buildSnapshotJson`
    returns `Nothing` there, because `ChainAccountState` (treasury/reserves) is
    introduced BY the Shelley translation. Byron epochs are reported
    ORACLE-SILENT, never divergent. Back-projecting a Shelley shape onto Byron
    is modelling, not reporting — that is what disqualified Koios, whose Byron
    rows satisfy the Shelley-only supply invariant.
  * `conwayGov` is null before Conway.
  * `instantaneousRewards` is Shelley-Babbage only (always empty in Conway+).
  * `epochNonce` is null for Byron and for the neutral nonce.

A field expected in its era and MISSING on one side is a hard failure, not a
skip. Null on both is counted VACUOUS and reported separately — two
implementations agreeing that there is nothing to say is not evidence.

UNMEASURED
----------
`ORACLE_REQUIRED` names the Conway sections the comparison needs and the oracle
may not write yet. A Conway epoch without one of them on the oracle's side is
reported as UNMEASURED for that section, whether or not dugite wrote it: a field
that neither side writes would otherwise compare as equal by default. An
unmeasured section is never counted as a match, and a run with one never exits 0.

EXIT CODES
----------
  0  every compared leaf matched, nothing was unmeasured, and the comparison was
     non-vacuous
  1  at least one leaf diverged
  2  the comparison is incomplete: a schema gap (a key expected in its era was
     absent on one side), or a section the oracle does not write (UNMEASURED)
  3  the comparison was vacuous (nothing was actually compared)
"""

from __future__ import annotations

import argparse
import json
import os
import sys
from collections import defaultdict
import hashlib
from math import gcd

# ── Era model ────────────────────────────────────────────────────────────
ERA_ORDER = [
    "Byron", "Shelley", "Allegra", "Mary",
    "Alonzo", "Babbage", "Conway", "Dijkstra",
]


def era_index(name: str) -> int:
    try:
        return ERA_ORDER.index(name)
    except ValueError:
        return -1


# Keys that exist ONLY in Byron. Byron is not a cut-down Shelley — it has no
# treasury, reserves, reward pot, stake distribution or pools — so it is dumped
# in its own shape, and these are that shape.
BYRON_ONLY_KEYS = frozenset(
    {
        "utxo",
        "byronDelegation",
        "byronProtocolParams",
        "byronUpdateEpoch",
        "lastSlot",
    }
)

# Keys that exist from Shelley onwards and have no Byron counterpart. Before the
# oracle learned to dump Byron these never had to be gated: Byron produced no
# oracle file at all, so the whole era was skipped as ORACLE-SILENT and the
# question never arose. Now that Byron IS dumped, every one of these would be
# reported as a schema gap in all 207 mainnet Byron epochs — ~1,600 false gaps
# that say only "Byron has no treasury", which is not news.
SHELLEY_ONWARD_KEYS = frozenset(
    {
        "activeStake",
        "commonProtocolParams",
        "deposits",
        "epochFees",
        "eta",
        "expectedBlocks",
        "poolDistribution",
        "protocolParams",
        "reserves",
        "rupdApplied",
        "rupdNext",
        "snapshots",
        "totalPools",
        "totalStake",
        "treasury",
    }
)


def era_applicable(top_key: str, era: str) -> bool:
    """Is `top_key` expected to carry a value in `era`?"""
    i = era_index(era)
    if top_key == "conwayGov":
        return i >= era_index("Conway")
    if top_key == "instantaneousRewards":
        return era_index("Shelley") <= i <= era_index("Babbage")
    if top_key == "epochNonce":
        return i >= era_index("Shelley")
    if top_key in BYRON_ONLY_KEYS:
        return i == era_index("Byron")
    if top_key in SHELLEY_ONWARD_KEYS:
        return i >= era_index("Shelley")
    # Alonzo introduced cost models, execution units and collateral; Babbage and
    # Conway add to the same object. Gated at Alonzo because that is the earliest
    # era in which the key carries anything.
    if top_key == "eraProtocolParams":
        return i >= era_index("Alonzo")
    return True


# Conway sections that must be compared, and what each one is. `finishDRepPulser`
# forces the pulser to completion on the oracle's side and dugite completes it at
# the boundary, so both are the COMPLETED state although the dump is taken at the
# first block of the epoch.
ORACLE_REQUIRED = {
    "conwayGov.vState": "VState (per-DRep expiry, anchor, deposit, delegators; "
                        "numDormantEpochs)",
    "conwayGov.pulsingSnapshot": "frozen DRep pulser inputs (psProposals, "
                                 "psDRepState, psPoolDistr)",
    "conwayGov.ratifyState": "completed RatifyState",
}


# Leaf paths deliberately not compared, each with a stated reason. Anything NOT
# listed here IS compared — there is no silent skip.
#
# Honoured in TWO places, and both are needed: `walk` skips them on the
# leaf-comparison path, and `summarise` drops them before anything is digested.
# Only `walk` did, so an excluded field still went into every digest — and
# `poolDistribution` is 734 entries, over LARGE_MAP_THRESHOLD, so it is always
# digested. Result: 62 epochs reported divergent because 178 pools' display-only
# `stakePercent` differed in its last ULP (0.05076962733815808 vs
# 0.050769627338158076), the exact thing the exclusion exists to ignore.
EXCLUDED_SUFFIXES = {
    # Display-only float, derived from stakeLovelace, which IS compared. Two
    # correct implementations can differ in its last bit for no ledger reason.
    "stakePercent",
}


LARGE_MAP_THRESHOLD = 500

def _fold_numbers(v):
    """Render an integral float as an int, recursively.

    Python evaluates `0.0 == 0` as True, so a structural comparison sees no
    difference — but `json.dumps` writes `0.0` and `0`. The DIGEST path is
    string-based, so it diverged on the 50 of 737 mainnet pools whose `margin`
    is zero (dugite emits `0.0`, cstreamer `0`) while the deep-diff path called
    the very same pools equal. One value, two spellings, visible only to the
    comparison that hashes.

    Non-integral floats are untouched, so a real margin of 0.02 still compares
    as itself. `bool` subclasses `int`, not `float`, so it is unaffected.
    """
    if isinstance(v, float) and v.is_integer():
        return int(v)
    if isinstance(v, dict):
        return {k: _fold_numbers(x) for k, x in v.items()}
    if isinstance(v, list):
        return [_fold_numbers(x) for x in v]
    return v


def _canon(v):
    return json.dumps(_fold_numbers(v), sort_keys=True, separators=(",", ":"),
                      default=str)


def digest_of_map(m: dict) -> dict:
    """Reduce a flat `key -> scalar` map to `{count, sum, digest}`.

    MUST stay byte-identical to `digest_of_map` in
    `crates/dugite-node/src/main.rs` — dugite emits this form directly under
    `DUGITE_DUMP_DIGEST=1`, and cardano-streamer emits the raw map, so the two
    are only comparable if both reduce the same way.

    Canonical form is deliberately NOT JSON: sorted by key, joined as
    `key:value;`, values rendered bare. JSON would drag in key ordering, float
    formatting and escaping — three ways for two implementations to disagree
    about identical data.

    `sum` is omitted (not zeroed) when any value is non-integer, because a zero
    total would read as a real measurement.
    """
    h = hashlib.sha256()
    total = 0
    summable = True
    for k in sorted(m):
        v = m[k]
        if isinstance(v, bool):
            summable = False
            rendered = str(v)
        elif isinstance(v, int):
            if summable:
                total += v
            rendered = str(v)
        elif isinstance(v, str):
            summable = False
            rendered = v
        else:
            summable = False
            rendered = json.dumps(v, sort_keys=True, separators=(",", ":"))
        h.update(k.encode())
        h.update(b":")
        h.update(rendered.encode())
        h.update(b";")
    out = {"__count__": len(m), "__digest__": h.hexdigest()}
    if summable:
        out["__sum__"] = total
    return out


# Paths dugite may emit pre-digested. When one side is a digest record and the
# other is the raw map, the raw side is reduced with the SAME function so the
# comparison is digest-to-digest rather than silently skipped.
DIGESTABLE_KEYS = {"stake", "delegations"}

# Credential SETS dugite may emit pre-digested, as `digest_of_map` of `{key: 1}`.
DIGESTABLE_SETS = {"delegators"}

# Maps that are walked entry by entry whatever their size, so that a difference
# names the DRep and the field. Their keys are collapsed in the summary.
KEYED_MAPS = {"dreps", "psDRepState", "psPoolDistr", "ensWithdrawals"}


def is_data_absence(path: str) -> bool:
    """Is a one-sided key at `path` a difference in the DATA, not in the schema?

    True for an entry of a keyed map, and for a DRep's `anchor`, which upstream
    omits for `SNothing`. Reporting these as schema gaps would file a DRep that
    one node does not have under "the dump does not write this field".
    """
    shape = collapse_path(path)
    return shape.endswith("[]") and shape[:-2].rsplit(".", 1)[-1] in KEYED_MAPS \
        or shape.endswith(("dreps[].anchor", "psDRepState[].anchor"))


def digest_of_set(keys: list) -> dict:
    """Must stay identical to `credential_set_json` in `main.rs`."""
    if len(set(keys)) != len(keys):
        raise ValueError("a credential set holds a duplicate")
    return digest_of_map({k: 1 for k in keys})


def is_digestable_set(key, v) -> bool:
    return (key in DIGESTABLE_SETS and isinstance(v, list)
            and all(isinstance(x, str) for x in v))


def summarise(obj, key=None):
    """Reduce one epoch's tree so two of them fit in memory at once.

    Mainnet dumps reach 416 MB per epoch — the mark/set/go snapshots carry one
    entry per stake credential. Holding two of those as Python objects is
    several GB, so each large map is replaced by a digest record BEFORE the
    other side is loaded.

    This does not weaken the comparison: a sha256 over every sorted entry
    detects ANY difference, down to one lovelace on one credential. What it
    gives up is knowing WHICH entry differs from the summary alone — use
    `--drill <path> --drill-epoch <n>` to enumerate that, on demand and for one
    epoch at a time.
    """
    if is_digestable_set(key, obj):
        return digest_of_set(obj)
    if isinstance(obj, dict):
        # Canonicalise relays HERE, before any digesting: poolParams is a large
        # map and gets hashed, so a wrapper difference inside it would be baked
        # into the digest and be undiagnosable from the summary.
        r = canon_relay(obj)
        if r is not None:
            return r
        # Already a digest record (dugite under DUGITE_DUMP_DIGEST=1) — pass
        # it through untouched so it can be compared against the other side's.
        if "__digest__" in obj:
            return obj
        # `stake` and `delegations` reduce with the SHARED digest, whatever
        # their size, so a digest-mode dump and a raw dump are comparable.
        # Using the generic JSON-based digest below for these would produce a
        # different hash for identical data — a false divergence on 98% of the
        # payload.
        if key in DIGESTABLE_KEYS and all(
            isinstance(v, (int, str)) and not isinstance(v, bool) for v in obj.values()
        ):
            return digest_of_map(obj)
        if len(obj) > LARGE_MAP_THRESHOLD and key not in KEYED_MAPS:
            vals = list(obj.values())
            total = sum(vals) if all(isinstance(v, (int, float)) and not isinstance(v, bool)
                                     for v in vals) else None
            h = hashlib.sha256()
            for k in sorted(obj):
                h.update(_canon(k).encode())
                h.update(b"=")
                # RECURSE, do not hash the raw value. The relay canonicalisation
                # above only fires when `summarise` is called ON a relay dict, so
                # hashing `obj[k]` directly skipped every nested value in exactly
                # the maps big enough to be digested — which is where the comment
                # above says it matters most. It cost 248 false divergences:
                # `snapshots.{mark,set,go}.poolParams.__digest__` differed at
                # every epoch while `__count__` matched at every epoch, because
                # 726 of 737 mainnet pools spell `relays` differently on the two
                # sides and nothing else in a pool differed at all.
                h.update(_canon(summarise(obj[k], k)).encode())
                h.update(b";")
            rec = {"__count__": len(obj), "__digest__": h.hexdigest()}
            if total is not None:
                rec["__sum__"] = total
            return rec
        return {k: summarise(v, k) for k, v in obj.items()
                if k not in EXCLUDED_SUFFIXES}
    if isinstance(obj, list):
        if len(obj) > LARGE_MAP_THRESHOLD:
            h = hashlib.sha256()
            # Recurse for the same reason as the large-map branch above: a long
            # list of relays would otherwise be hashed in whichever spelling its
            # side happens to use.
            for e in sorted((_canon(summarise(x)) for x in obj)):
                h.update(e.encode())
                h.update(b";")
            return {"__count__": len(obj), "__digest__": h.hexdigest()}
        return [summarise(v) for v in obj]
    return obj


class Result:
    def __init__(self) -> None:
        self.match = defaultdict(int)
        self.diff = defaultdict(list)        # path -> [(epoch, a, b)]
        self.absent_one = defaultdict(list)  # path -> [(epoch, missing_side)]
        self.vacuous = defaultdict(int)
        self.unmeasured = defaultdict(list)  # required path -> [epoch]
        self.oracle_silent: list[int] = []
        self.unpaired_dugite: list[int] = []
        self.unpaired_cstreamer: list[int] = []

    @property
    def comparisons(self) -> int:
        return sum(self.match.values()) + sum(len(v) for v in self.diff.values())


_MISSING = object()


# A pool relay is the same ledger datum on both sides, written two ways:
#
#   dugite     {"dnsName": "x", "port": 3001, "type": "SingleHostName"}
#   cstreamer  {"single host name": {"dnsName": "x", "port": 3001}}
#
# Measured at mainnet epoch 210: 648 / 557 / 2 of each variant on BOTH sides,
# an exact 1:1 correspondence — yet 726 of 737 pools compared as divergent
# purely because of the wrapper. Left unnormalised this is a presentation
# difference masquerading as a ledger difference, and worse, it would MASK a
# real poolParams divergence behind noise that is already red.
RELAY_VARIANTS = {
    "single host address": "singlehostaddr",
    "single host name": "singlehostname",
    "multi host name": "multihostname",
    "singlehostaddr": "singlehostaddr",
    "singlehostaddress": "singlehostaddr",
    "singlehostname": "singlehostname",
    "multihostname": "multihostname",
}


def _relay_fields(d, skip=()):
    """Relay field names, lowercased.

    The two sides also disagree on CASE inside a relay — dugite writes
    `ipv4`/`ipv6`, cstreamer writes `IPv4`/`IPv6` — which left 426 of 737 pools
    divergent even after the wrapper was normalised. Values are untouched; only
    the key spelling is folded. A collision would mean one relay carried two
    fields differing only in case, which is not a thing either side emits, so
    it is raised rather than silently resolved.
    """
    out = {}
    for k in sorted(d):
        if k in skip:
            continue
        lk = str(k).lower()
        if lk in out:
            raise ValueError(f"relay field case collision on {lk!r}: {sorted(d)}")
        out[lk] = d[k]
    return out


def canon_relay(v):
    """Map either side's relay spelling to one shape, or return None."""
    if not isinstance(v, dict):
        return None
    # cstreamer: a single-key wrapper naming the variant.
    if len(v) == 1:
        (k, inner), = v.items()
        tag = RELAY_VARIANTS.get(str(k).strip().lower())
        if tag and isinstance(inner, dict):
            return {"__relay__": tag, **_relay_fields(inner)}
        return None
    # dugite: flat, with a `type` discriminator.
    if "type" in v:
        tag = RELAY_VARIANTS.get(str(v["type"]).strip().lower())
        if tag:
            return {"__relay__": tag, **_relay_fields(v, skip=("type",))}
    return None


def norm(v):
    """Normalise a leaf for comparison.

    Rationals compare by VALUE, not representation: both sides reduce to
    lowest terms today, but a future change to either reduction must not read
    as a ledger divergence.
    """
    if isinstance(v, dict) and set(v.keys()) == {"numerator", "denominator"}:
        n, d = v.get("numerator"), v.get("denominator")
        if isinstance(n, int) and isinstance(d, int) and d != 0:
            g = gcd(abs(n), abs(d)) or 1
            return ("rational", n // g, d // g)
    if isinstance(v, bool):
        return v
    # 5 and 5.0 are the same ledger quantity; JSON typing differs across encoders.
    if isinstance(v, float) and v.is_integer():
        return int(v)
    return v


def collapse_path(path: str) -> str:
    """Collapse list indices and map keys so the summary groups by SHAPE.

    `poolDistribution[17].stakeLovelace` and `snapshots.go.stake.<cred>` would
    otherwise produce one summary row per pool and per credential — hundreds of
    thousands of rows at mainnet scale, which is a dump, not a report. The
    per-epoch detail is preserved in the divergence list.
    """
    out, i = [], 0
    while i < len(path):
        c = path[i]
        if c == "[":
            j = path.find("]", i)
            out.append("[]")
            i = j + 1 if j != -1 else i + 1
        else:
            out.append(c)
            i += 1
    return "".join(out)


def _is_empty(v) -> bool:
    """Absent, null, or an empty container — the three ways a dump says nothing."""
    return v is _MISSING or v is None or v == {} or v == []


def _is_unwritten(v) -> bool:
    return v is _MISSING or v is None


def walk(res: Result, epoch: int, era: str, path: str, a, b, top: str) -> None:
    """Compare two JSON subtrees leaf-by-leaf."""
    if path.rsplit(".", 1)[-1] in EXCLUDED_SUFFIXES:
        return

    a_missing, b_missing = a is _MISSING, b is _MISSING
    if a_missing and b_missing:
        return
    # Recorded by `compare_epoch`, which also sees the epochs where neither side
    # writes the section.
    if path in ORACLE_REQUIRED and _is_unwritten(b) and era_applicable(top, era):
        return

    # An era-inapplicable key that is EMPTY on both sides says the same thing
    # twice: "this era has no such field". The two sides spell it differently —
    # dugite writes `null`, cardano-streamer writes `{}` — and until this ran
    # before the value comparison rather than only before the absence check,
    # `eraProtocolParams` was reported divergent at every pre-Alonzo epoch on
    # that spelling alone. Measured at 208 and 209 the moment the oracle reached
    # Shelley; it would have grown to every Shelley/Allegra/Mary epoch.
    #
    # Deliberately narrow: only when BOTH sides are empty. A key that carries
    # real content in an era it does not belong to is a genuine finding, and
    # still falls through to be reported.
    if not era_applicable(top, era) and _is_empty(a) and _is_empty(b):
        return

    # An absence is only a gap if the field belongs in this era.
    if (a_missing or b_missing) and not era_applicable(top, era):
        return

    if (a_missing or b_missing) and is_data_absence(path):
        res.diff[collapse_path(path)].append((
            epoch, "<absent>" if a_missing else a, "<absent>" if b_missing else b))
        return

    if a_missing or b_missing:
        res.absent_one[collapse_path(path)].append(
            (epoch, "dugite" if a_missing else "cstreamer")
        )
        return

    if a is None and b is None:
        res.vacuous[collapse_path(path)] += 1
        return

    # Two empty containers hold no leaf, so without this row the path would vanish
    # from the report instead of showing that nothing was compared.
    if a in ({}, []) and b in ({}, []) and type(a) is type(b):
        res.vacuous[collapse_path(path)] += 1
        return

    if isinstance(a, dict) and isinstance(b, dict):
        # Rationals are leaves, not sub-objects.
        if set(a.keys()) == {"numerator", "denominator"} or \
           set(b.keys()) == {"numerator", "denominator"}:
            pass
        else:
            keyed = path.rsplit(".", 1)[-1] in KEYED_MAPS
            for k in sorted(set(a) | set(b)):
                walk(res, epoch, era, f"{path}[{k}]" if keyed else f"{path}.{k}",
                     a.get(k, _MISSING), b.get(k, _MISSING), top)
            return

    if isinstance(a, list) and isinstance(b, list):
        if len(a) != len(b):
            res.diff[collapse_path(path) + ".<length>"].append((epoch, len(a), len(b)))
            return
        # poolDistribution is a list of objects with a `poolId`; order is not
        # semantically meaningful, so match by id rather than position. A
        # positional compare would report every pool as divergent the moment
        # one side sorted differently.
        if a and isinstance(a[0], dict) and "poolId" in a[0]:
            am = {e.get("poolId"): e for e in a}
            bm = {e.get("poolId"): e for e in b}
            for pid in sorted(set(am) | set(bm)):
                walk(res, epoch, era, f"{path}[{pid}]",
                     am.get(pid, _MISSING), bm.get(pid, _MISSING), top)
            return
        for idx, (x, y) in enumerate(zip(a, b)):
            walk(res, epoch, era, f"{path}[{idx}]", x, y, top)
        return

    key = collapse_path(path)
    if norm(a) == norm(b):
        res.match[key] += 1
    else:
        res.diff[key].append((epoch, a, b))


def compare_epoch(res: Result, epoch: int, dug: dict, cst: dict) -> None:
    # Era comes from the ORACLE where available: it decides applicability, and
    # using dugite's own value would let a wrong era on dugite's side switch off
    # the very fields that would have exposed it.
    era = cst.get("snapshotEraName") or dug.get("snapshotEraName") or "Shelley"
    for path in ORACLE_REQUIRED:
        top, key = path.split(".")
        if era_applicable(top, era) and _is_unwritten((cst.get(top) or {}).get(key)):
            res.unmeasured[path].append(epoch)
    for k in sorted(set(dug) | set(cst)):
        walk(res, epoch, era, k, dug.get(k, _MISSING), cst.get(k, _MISSING), k)


def index_dir(path: str, split_slot: bool) -> dict[int, str]:
    """Map epoch -> file path, WITHOUT loading anything.

    dugite writes `<epoch>.json`; cardano-streamer writes `<epoch>-<slot>.json`.
    Loading every epoch up front is not an option: mainnet dumps reach 416 MB
    each and 8.5 GB in total.
    """
    out: dict[int, str] = {}
    for fn in sorted(os.listdir(path)):
        if not fn.endswith(".json"):
            continue
        stem = fn[:-5].split("-")[0] if split_slot else fn[:-5]
        if not stem.isdigit():
            continue
        out[int(stem)] = os.path.join(path, fn)
    return out


def load_summary(path: str):
    """Load one epoch and immediately reduce it to a comparable summary.

    The big tree is dropped before the caller loads the other side, so peak
    memory is one epoch rather than two.
    """
    with open(path) as fh:
        return summarise(json.load(fh))


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--dugite", required=True)
    ap.add_argument("--cstreamer", required=True)
    ap.add_argument("--json", help="write a machine-readable report here")
    ap.add_argument("--max-examples", type=int, default=6)
    ap.add_argument("--progress", action="store_true",
                    help="print each epoch as it is compared")
    args = ap.parse_args()

    dug_files = index_dir(args.dugite, split_slot=False)
    cst_files = index_dir(args.cstreamer, split_slot=True)
    res = Result()

    for epoch in sorted(set(dug_files) | set(cst_files)):
        dpath, cpath = dug_files.get(epoch), cst_files.get(epoch)
        if dpath is not None and cpath is None:
            # Byron is EXPECTED to be oracle-silent: cardano-streamer refuses to
            # dump it because the Shelley pots do not exist there. Read only the
            # era rather than the whole file — a Byron epoch can still be large.
            with open(dpath) as fh:
                era = json.load(fh).get("snapshotEraName", "")
            (res.oracle_silent if era == "Byron" else res.unpaired_dugite).append(epoch)
            continue
        if cpath is not None and dpath is None:
            res.unpaired_cstreamer.append(epoch)
            continue
        if args.progress:
            print(f"  comparing epoch {epoch} …", file=sys.stderr, flush=True)
        d = load_summary(dpath)
        c = load_summary(cpath)
        compare_epoch(res, epoch, d, c)
        del d, c

    paired = sorted(set(dug_files) & set(cst_files))
    print("=" * 74)
    print("dugite vs cardano-streamer — per-epoch ledger-state comparison")
    print("=" * 74)
    print(f"dugite epochs         : {len(dug_files)}")
    print(f"cstreamer epochs      : {len(cst_files)}")
    print(f"paired and compared   : {len(paired)}"
          + (f"  (epochs {paired[0]}..{paired[-1]})" if paired else ""))
    print(f"Byron (oracle-silent) : {len(res.oracle_silent)}"
          "  [expected — no Shelley pots in Byron]")
    print(f"LEAF COMPARISONS MADE : {res.comparisons}")
    print()

    if res.unpaired_dugite:
        print(f"!! {len(res.unpaired_dugite)} NON-Byron epochs dugite dumped and "
              f"cstreamer did not: {res.unpaired_dugite[:10]}")
    if res.unpaired_cstreamer:
        print(f"!! {len(res.unpaired_cstreamer)} epochs cstreamer dumped and "
              f"dugite did not: {res.unpaired_cstreamer[:10]}")
    if res.unpaired_dugite or res.unpaired_cstreamer:
        print()

    all_paths = sorted(set(res.match) | set(res.diff)
                       | set(res.vacuous) | set(res.absent_one))
    print(f"{'field path':<46}{'match':>8}{'diff':>7}{'vac':>6}{'abs1':>6}")
    print("-" * 74)
    # `.get`, never `[]` — these are defaultdicts and indexing here would
    # auto-vivify an entry for every path, which then reads downstream as a
    # real observation. The negative self-test caught exactly that.
    for p in all_paths:
        print(f"{p[:45]:<46}{res.match.get(p, 0):>8}{len(res.diff.get(p, [])):>7}"
              f"{res.vacuous.get(p, 0):>6}{len(res.absent_one.get(p, [])):>6}")
    print()

    rc = 0

    real_gaps = {p: v for p, v in res.absent_one.items() if v}
    if real_gaps:
        rc = 2
        print("SCHEMA GAPS — a key expected in its era was absent on one side:")
        for p, entries in sorted(real_gaps.items()):
            eps = sorted({e for e, _ in entries})
            sides = sorted({s for _, s in entries})
            print(f"  {p}: missing from {'/'.join(sides)}, "
                  f"{len(eps)} epochs, first={eps[0]}")
        print()

    if res.unmeasured:
        print("UNMEASURED — the oracle's dump does not carry these, so nothing "
              "below says anything about them:")
        for p, epochs in sorted(res.unmeasured.items()):
            print(f"  {ORACLE_REQUIRED[p]}: unmeasured "
                  f"({p}, {len(epochs)} epochs, first={min(epochs)})")
        print()

    real_diffs = {p: v for p, v in res.diff.items() if v}
    if real_diffs:
        # NOT `rc = 1`. That overwrote the schema-gap code set above, so a gap
        # was only ever reported when NOTHING else diverged — and a gap is the
        # more serious of the two. A divergence means two values were compared
        # and differ; a gap means a whole field was never compared on one side,
        # which makes the comparison INCOMPLETE and every "N leaf comparisons"
        # headline an overstatement. Masking the completeness failure behind the
        # correctness failure is backwards, and it hid six uncompared top-level
        # fields across all 64 mainnet epochs.
        rc = rc or 1
        print("DIVERGENCES — bisected to the FIRST epoch per field path:")
        ordered = sorted(real_diffs.items(), key=lambda kv: min(e for e, _, _ in kv[1]))
        for p, entries in ordered[: args.max_examples * 4]:
            entries.sort(key=lambda t: t[0])
            first_epoch, a, b = entries[0]
            print(f"  {p}: {len(entries)} epochs, FIRST at epoch {first_epoch}")
            print(f"      dugite    = {str(a)[:160]}")
            print(f"      cstreamer = {str(b)[:160]}")
        if len(ordered) > args.max_examples * 4:
            print(f"  … and {len(ordered) - args.max_examples * 4} more paths "
                  f"(full detail in --json)")
        print()
        earliest = min(min(e for e, _, _ in v) for v in real_diffs.values())
        print(f"EARLIEST DIVERGENT EPOCH: {earliest}")
        print()

    # After the divergences: a divergence is a finding and must not be hidden behind
    # a gap that stands until the oracle is extended.
    if res.unmeasured:
        rc = rc or 2

    if res.comparisons == 0:
        print("VACUOUS: nothing was compared. A green result here would mean nothing.")
        rc = 3
    elif rc == 0:
        print(f"PASS — {res.comparisons} leaf comparisons across {len(paired)} epochs, "
              "0 divergent, 0 schema gaps.")

    def has_leaf_evidence(parent: str) -> bool:
        """Did any leaf UNDER `parent` actually get compared?

        A parent path is counted vacuous only when the whole sub-object was
        null on both sides, which is normal for the early epochs. Listing
        `snapshots.mark` as "no evidence" while its leaves matched at 60 later
        epochs would UNDERSTATE coverage — the mirror of the overstatement this
        report exists to prevent, and just as misleading.
        """
        pre = parent + "."
        return any(k.startswith(pre) and (res.match.get(k, 0) or res.diff.get(k))
                   for k in all_paths)

    only_vacuous = [p for p in all_paths
                    if res.match.get(p, 0) == 0 and not res.diff.get(p)
                    and res.vacuous.get(p, 0) > 0 and not has_leaf_evidence(p)]
    if only_vacuous:
        print(f"\nNOTE — null on BOTH sides at every epoch, so no evidence was "
              f"gathered for: {', '.join(only_vacuous[:12])}"
              + (" …" if len(only_vacuous) > 12 else ""))

    if args.json:
        with open(args.json, "w") as fh:
            json.dump({
                "dugite_epochs": len(dug_files),
                "cstreamer_epochs": len(cst_files),
                "paired": len(paired),
                "byron_oracle_silent": len(res.oracle_silent),
                "leaf_comparisons": res.comparisons,
                "match": dict(res.match),
                "diff": {p: [{"epoch": e, "dugite": a, "cstreamer": b}
                             for e, a, b in v] for p, v in real_diffs.items()},
                "vacuous": dict(res.vacuous),
                "absent_one_side": {p: v for p, v in real_gaps.items()},
                "unmeasured": dict(res.unmeasured),
                "unpaired_dugite_non_byron": res.unpaired_dugite,
                "unpaired_cstreamer": res.unpaired_cstreamer,
                "exit_code": rc,
            }, fh, indent=2, default=str)
        print(f"\nreport written to {args.json}")

    return rc


if __name__ == "__main__":
    sys.exit(main())
