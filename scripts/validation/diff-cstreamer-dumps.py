#!/usr/bin/env python3
"""Diff dugite's `dump-snapshot` output against cardano-streamer's, epoch by epoch.

    scripts/validation/diff-cstreamer-dumps.py \
        --dugite  reports/mainnet-exactness/dugite \
        --cstreamer reports/mainnet-exactness/cstreamer \
        [--from-epoch N] [--to-epoch N] [--json report.json] [--max-examples N]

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

  * Upstream cardano-streamer emits NOTHING for Byron epochs, because
    `ChainAccountState` (treasury/reserves) is introduced BY the Shelley
    translation; our fork dumps them in a shape of their own. With an oracle that
    does not, ask for the range it covers (`--from-epoch 208` on mainnet).
  * `conwayGov` is null before Conway.
  * `instantaneousRewards` moves in Shelley-Babbage only. Conway keeps what the
    last Babbage epoch left pending, so there it is empty on most chains.
  * `epochNonce` is null for Byron and for the neutral nonce.

A field expected in its era and MISSING on one side is a hard failure, not a
skip. Null on both is counted VACUOUS and reported separately — two
implementations agreeing that there is nothing to say is not evidence.

UNMEASURED
----------
A field, an epoch or an era that neither side writes compares as equal by
default, so what the comparison needs is required BY NAME, and whatever is
missing is reported as UNMEASURED:

  * `ORACLE_REQUIRED`: Conway sections the oracle may not write yet, and every
    key inside them.
  * `required_keys(era)`: every key both sides have always written in that era.
    One is unmeasured when it is absent, null or of the wrong type on BOTH sides;
    on one side only, that is a schema gap or a divergence.
  * `snapshotEraName`. Without it nothing says which keys the epoch must have.
  * Every epoch of the range, on both sides. The range is everything either side
    dumped unless `--from-epoch`/`--to-epoch` ask for another one.

Something unmeasured is never counted as a match, and a run with anything
unmeasured never exits 0.

EXIT CODES
----------
  0  every compared leaf matched, nothing was unmeasured, and the comparison was
     non-vacuous
  1  at least one leaf diverged
  2  nothing diverged, and all that is missing is a whole `ORACLE_REQUIRED`
     section: the standing state until the oracle is extended
  3  the comparison was vacuous (nothing was actually compared)
  4  the comparison is incomplete in any other way: a schema gap (a key expected
     in its era was absent on one side), a required key, an epoch or an era name
     missing. Takes precedence over 1, 2 and 3.
  5  the comparer itself failed (a usage error, an input it refuses, an exception);
     there is no result, and the `--json` report of an earlier run is gone

The two sides must hold one file per epoch: a second one is refused (5), because
nothing says which of them is the stale one.

A caller must treat any code it does not know as a failure.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import traceback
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

# The keys of each section. A name ending in `[]` is a map whose every entry must hold
# the keys listed for it. A DRep's `anchor` is not listed: upstream omits it for `SNothing`.
DREP_KEYS = {"expiry": "int", "deposit": "int", "delegators": "list"}
REQUIRED_KEYS = {
    "conwayGov.vState": {"dreps[]": DREP_KEYS, "numDormantEpochs": "int"},
    "conwayGov.pulsingSnapshot": {
        "psProposals": "list", "psDRepState[]": DREP_KEYS, "psPoolDistr": "map"},
    "conwayGov.ratifyState": {
        "enactedGovActions": "list", "expiredGovActions": "list",
        "ratificationDelayed": "bool", "ensWithdrawals": "map"},
}

# The containers of those sections whose size the verdict states.
COUNTED = (("vState", "dreps"), ("pulsingSnapshot", "psProposals"),
           ("pulsingSnapshot", "psDRepState"), ("pulsingSnapshot", "psPoolDistr"),
           ("ratifyState", "enactedGovActions"), ("ratifyState", "expiredGovActions"),
           ("ratifyState", "ensWithdrawals"))


def required_keys(era: str) -> dict:
    """Every key both writers always write in `era`, with its type.

    dugite: `epoch_snapshot` in `crates/dugite-node/src/main.rs`. cardano-streamer:
    `extractByronSnapshotData`, `extractSnapshotData` and `extractConwayGovData` in
    `Run.hs`. A nested dict is an object with those keys. A `?` marks a key that both
    may leave null: the neutral nonce, no committee, and `rupdApplied`, which
    `compare_epoch` allows in one epoch only.
    """
    keys = {"epoch": "int", "snapshotEraName": "str"}
    if era == "Byron":
        return keys | {
            "utxo": {"count": "int", "balance": "int"},
            "byronDelegation": {"count": "int"},
            "byronProtocolParams": {"scriptVersion": "int", "maxBlockSize": "int",
                                    "maxTxSize": "int", "txFeePolicy": "map"},
            "byronUpdateEpoch": "int",
            "lastSlot": "int",
        }
    snapshot = {"name": "str", "stake": "map", "delegations": "map", "poolParams": "map"}
    keys |= {
        "epochNonce": "str?",
        "protocolParams": {
            "rho": "map", "tau": "map", "d": "map", "a0": "map", "nOpt": "int",
            "minPoolCost": "int", "protocolVersion": {"major": "int", "minor": "int"}},
        "commonProtocolParams": dict.fromkeys(
            ("minFeeA", "minFeeB", "maxBlockBodySize", "maxTxSize", "maxBlockHeaderSize",
             "keyDeposit", "poolDeposit", "eMax"), "int"),
        **dict.fromkeys(("totalStake", "activeStake", "expectedBlocks", "treasury",
                         "reserves", "totalPools", "epochFees"), "int"),
        "eta": "map",
        "rupdNext": {"totalDistributed": "int"},
        "rupdApplied": "map?",
        "poolDistribution": "list",
        "deposits": dict.fromkeys(("stakeKey", "pool", "dRep", "proposal", "total"), "int"),
        "snapshots": {"mark": snapshot | {"blocks": "map"}, "set": snapshot,
                      "go": snapshot | {"blocks": "map"}},
    }
    if era_applicable("instantaneousRewards", era):
        keys["instantaneousRewards"] = {"iRReserves": "map", "iRTreasury": "map",
                                        "deltaReserves": "int", "deltaTreasury": "int"}
    if era_applicable("eraProtocolParams", era):
        params = {
            "costModels": "map", "executionUnitPrices": "map", "maxTxExUnits": "map",
            "maxBlockExUnits": "map", "maxValueSize": "int", "collateralPercentage": "int",
            "maxCollateralInputs": "int"}
        if era_index(era) >= era_index("Babbage"):
            params["coinsPerUTxOByte"] = "int"
        if era_index(era) >= era_index("Conway"):
            params |= {
                "poolVotingThresholds": "map", "dRepVotingThresholds": "map",
                "minFeeRefScriptCostPerByte": "map",
                **dict.fromkeys(("committeeMinSize", "committeeMaxTermLength",
                                 "govActionLifetime", "govActionDeposit", "dRepDeposit",
                                 "dRepActivity"), "int")}
        keys["eraProtocolParams"] = params
    if era_applicable("conwayGov", era):
        keys["conwayGov"] = {
            "drepDistr": "map", "committee": "map?", "constitution": "map",
            "committeeState": {"csCommitteeCreds": "map"},
            "nextEnactState": {
                "committee": "map?", "constitution": "map", "curPParams": "map",
                "prevPParams": "map", "prevGovActionIds": "map"}}
    return keys


def usable(value, kind) -> bool:
    """Is `value`, as `summarise` leaves it, one of type `kind`?"""
    if isinstance(kind, dict) or kind == "map":
        return isinstance(value, dict)
    if value is None:
        return kind.endswith("?")
    kind = kind.removesuffix("?")
    if kind == "map":
        return isinstance(value, dict)
    if kind == "list":
        # `summarise` turns a long list into a digest record.
        return isinstance(value, list) or isinstance(value, dict) and "__digest__" in value
    if kind == "bool":
        return isinstance(value, bool)
    if kind == "str":
        return isinstance(value, str)
    return isinstance(value, int) and not isinstance(value, bool) \
        or isinstance(value, float) and value.is_integer()


def both_lack(keys: dict, a: dict, b: dict, at: str = "") -> list[str]:
    """Paths of the `keys` that neither side holds in a usable form."""
    out = []
    for key, kind in keys.items():
        x, y = a.get(key, _MISSING), b.get(key, _MISSING)
        if not usable(x, kind) and not usable(y, kind):
            out.append(at + key)
        elif isinstance(kind, dict) and isinstance(x, dict) and isinstance(y, dict):
            out += both_lack(kind, x, y, f"{at}{key}.")
    return out


def oracle_lacks(gov: dict) -> list[str]:
    """Concrete paths of everything the oracle's three sections lack."""
    out = []
    for section, keys in REQUIRED_KEYS.items():
        value = gov.get(section.split(".")[1])
        if not isinstance(value, dict):
            out.append(section)
            continue
        for key, kind in keys.items():
            name = key.removesuffix("[]")
            entries = value.get(name, _MISSING)
            if not usable(entries, kind):
                out.append(f"{section}.{name}")
            elif key.endswith("[]"):
                out += [f"{section}.{name}[{entry}].{leaf}"
                        for entry, fields in entries.items() for leaf, leaf_kind in kind.items()
                        if not isinstance(fields, dict)
                        or not usable(fields.get(leaf, _MISSING), leaf_kind)]
    return out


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

_MISSING = object()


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
        self.not_dumped = {"dugite": [], "cstreamer": []}  # epochs of the range
        self.entries = {}  # container of a Conway section -> entries the oracle holds

    @property
    def comparisons(self) -> int:
        return sum(self.match.values()) + sum(len(v) for v in self.diff.values())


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


def walk(res: Result, epoch: int, era: str, path: str, a, b, top: str,
         lacking: frozenset = frozenset()) -> None:
    """Compare two JSON subtrees leaf-by-leaf.

    `lacking` holds the required paths the oracle did not write in this epoch.
    `compare_epoch` has already recorded them as unmeasured.
    """
    if path.rsplit(".", 1)[-1] in EXCLUDED_SUFFIXES:
        return

    a_missing, b_missing = a is _MISSING, b is _MISSING
    if a_missing and b_missing:
        return
    if path in lacking:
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
                     a.get(k, _MISSING), b.get(k, _MISSING), top, lacking)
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
                     am.get(pid, _MISSING), bm.get(pid, _MISSING), top, lacking)
            return
        for idx, (x, y) in enumerate(zip(a, b)):
            walk(res, epoch, era, f"{path}[{idx}]", x, y, top, lacking)
        return

    key = collapse_path(path)
    if norm(a) == norm(b):
        res.match[key] += 1
    else:
        res.diff[key].append((epoch, a, b))


def compare_epoch(res: Result, epoch: int, dug: dict, cst: dict,
                  first_shelley_based=lambda: False) -> None:
    """Compare one epoch. `first_shelley_based()` says whether the chain's first
    Shelley-based era starts with it: the only epoch no reward update leads into."""
    # Era comes from the ORACLE where available: it decides applicability, and
    # using dugite's own value would let a wrong era on dugite's side switch off
    # the very fields that would have exposed it.
    era = cst.get("snapshotEraName") or dug.get("snapshotEraName")
    lacking = []
    if era not in ERA_ORDER:
        # Which keys this epoch must have cannot be known.
        res.unmeasured["snapshotEraName"].append(epoch)
        era = "Shelley"
    else:
        lacking = both_lack(required_keys(era), dug, cst)
        if era != "Byron" and dug.get("rupdApplied", 0) is None \
                and cst.get("rupdApplied", 0) is None and not first_shelley_based():
            lacking.append("rupdApplied")
        if era_applicable("conwayGov", era):
            gov = cst.get("conwayGov")
            gov = gov if isinstance(gov, dict) else {}
            lacking += oracle_lacks(gov)
            for section, name in COUNTED:
                held = gov.get(section)
                held = held.get(name) if isinstance(held, dict) else None
                size = held.get("__count__", len(held)) if isinstance(held, dict) \
                    else len(held) if isinstance(held, list) else 0
                res.entries[name] = res.entries.get(name, 0) + size
        for shape in sorted({collapse_path(p) for p in lacking}):
            res.unmeasured[shape].append(epoch)
    lacking = frozenset(lacking)
    for k in sorted(set(dug) | set(cst)):
        walk(res, epoch, era, k, dug.get(k, _MISSING), cst.get(k, _MISSING), k, lacking)


class InputError(Exception):
    """The dumps cannot be compared as they are."""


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
        epoch, full = int(stem), os.path.join(path, fn)
        if epoch in out:
            raise InputError(f"two files for epoch {epoch}: {out[epoch]} and {full}")
        out[epoch] = full
    return out


def follows_byron(epoch: int, *sides: dict[int, str]) -> bool:
    """Does the chain's first Shelley-based era start at `epoch`?

    It does at epoch 0, or if every dump of the epoch before is a Byron one. Without
    such a dump nothing shows it, and the answer is no.
    """
    eras = []
    for files in sides:
        if epoch - 1 in files:
            with open(files[epoch - 1]) as fh:
                eras.append(json.load(fh).get("snapshotEraName"))
    return epoch == 0 or bool(eras) and set(eras) == {"Byron"}


def load_summary(path: str):
    """Load one epoch and immediately reduce it to a comparable summary.

    The big tree is dropped before the caller loads the other side, so peak
    memory is one epoch rather than two.
    """
    with open(path) as fh:
        return summarise(json.load(fh))


def main() -> int:
    ap = argparse.ArgumentParser(allow_abbrev=False)
    ap.add_argument("--dugite", required=True)
    ap.add_argument("--cstreamer", required=True)
    ap.add_argument("--json", help="write a machine-readable report here")
    ap.add_argument("--max-examples", type=int, default=6)
    ap.add_argument("--progress", action="store_true",
                    help="print each epoch as it is compared")
    ap.add_argument("--from-epoch", type=int,
                    help="first epoch to compare (default: the first either side dumped)")
    ap.add_argument("--to-epoch", type=int,
                    help="last epoch to compare (default: the last either side dumped)")
    args = ap.parse_args()

    dug_files = index_dir(args.dugite, split_slot=False)
    cst_files = index_dir(args.cstreamer, split_slot=True)
    res = Result()

    dumped = set(dug_files) | set(cst_files)
    first = args.from_epoch if args.from_epoch is not None else min(dumped, default=0)
    last = args.to_epoch if args.to_epoch is not None else max(dumped, default=-1)
    epochs = range(first, last + 1)
    for epoch in epochs:
        dpath, cpath = dug_files.get(epoch), cst_files.get(epoch)
        if dpath is None:
            res.not_dumped["dugite"].append(epoch)
        if cpath is None:
            res.not_dumped["cstreamer"].append(epoch)
        if dpath is None or cpath is None:
            continue
        if args.progress:
            print(f"  comparing epoch {epoch} …", file=sys.stderr, flush=True)
        d = load_summary(dpath)
        c = load_summary(cpath)
        compare_epoch(res, epoch, d, c,
                      lambda e=epoch: follows_byron(e, dug_files, cst_files))
        del d, c

    paired = [e for e in epochs if e in dug_files and e in cst_files]
    outside = len(dumped - set(epochs))
    print("=" * 74)
    print("dugite vs cardano-streamer — per-epoch ledger-state comparison")
    print("=" * 74)
    print(f"dugite epochs         : {len(dug_files)}")
    print(f"cstreamer epochs      : {len(cst_files)}")
    print(f"paired and compared   : {len(paired)}"
          + (f"  (epochs {paired[0]}..{paired[-1]})" if paired else ""))
    print(f"range                 : {first}..{last}"
          + (f"  ({outside} dumped epochs outside it, as requested)" if outside else ""))
    print(f"LEAF COMPARISONS MADE : {res.comparisons}")
    print()

    missing_epochs = {side: es for side, es in res.not_dumped.items() if es}
    for side, es in missing_epochs.items():
        print(f"UNMEASURED — {len(es)} epochs of the range {side} did not dump: "
              f"{es[:10]}{' …' if len(es) > 10 else ''}")
    if missing_epochs:
        print("  (ask for a shorter range with --from-epoch / --to-epoch if that is right)")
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

    # A standing gap (2) must not look like a new one (4).
    new_unmeasured = sorted(set(res.unmeasured) - set(ORACLE_REQUIRED))
    rc = 4 if missing_epochs or new_unmeasured else 0

    real_gaps = {p: v for p, v in res.absent_one.items() if v}
    if real_gaps:
        rc = 4
        print("SCHEMA GAPS — a key expected in its era was absent on one side:")
        for p, entries in sorted(real_gaps.items()):
            eps = sorted({e for e, _ in entries})
            sides = sorted({s for _, s in entries})
            print(f"  {p}: missing from {'/'.join(sides)}, "
                  f"{len(eps)} epochs, first={eps[0]}")
        print()

    if res.unmeasured:
        print("UNMEASURED — absent, null or of the wrong type in the epochs counted, "
              "so no match says anything about them:")
        for p, epochs in sorted(res.unmeasured.items()):
            print(f"  {ORACLE_REQUIRED.get(p, p)}: unmeasured "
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
        rc = 4 if rc == 4 else 3
    elif rc == 0:
        counts = ", ".join(f"{name} {n}" for name, n in res.entries.items())
        print(f"PASS — {res.comparisons} leaf comparisons across {len(paired)} epochs, "
              "0 divergent, 0 schema gaps."
              + (f" Conway entries over all epochs: {counts}." if counts else ""))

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
                "from_epoch": first,
                "to_epoch": last,
                "leaf_comparisons": res.comparisons,
                "match": dict(res.match),
                "diff": {p: [{"epoch": e, "dugite": a, "cstreamer": b}
                             for e, a, b in v] for p, v in real_diffs.items()},
                "vacuous": dict(res.vacuous),
                "absent_one_side": {p: v for p, v in real_gaps.items()},
                "unmeasured": dict(res.unmeasured),
                "unmeasured_epochs": res.not_dumped,
                "conway_entries": res.entries,
                "exit_code": rc,
            }, fh, indent=2, default=str)
        print(f"\nreport written to {args.json}")

    return rc


def remove_old_report(argv: list[str]) -> None:
    """Delete the `--json` file, so that a run that fails leaves no earlier verdict."""
    if {"-h", "--help"} & set(argv):
        return
    ap = argparse.ArgumentParser(allow_abbrev=False, add_help=False)
    ap.add_argument("--json")
    report = ap.parse_known_args(argv)[0].json
    if report and os.path.lexists(report):
        os.remove(report)


def run() -> int:
    """`main`, with a failure of the comparer itself kept apart from its verdicts.

    Python exits 1 on an exception and argparse 2 on a usage error, which here would
    read as "diverged" and "only the standing sections are unmeasured".
    """
    try:
        remove_old_report(sys.argv[1:])
        return main()
    except SystemExit as e:
        return 5 if e.code else 0
    except InputError as e:
        print(f"ERROR {e}", file=sys.stderr)
        return 5
    except Exception:  # noqa: BLE001
        traceback.print_exc()
        return 5


if __name__ == "__main__":
    sys.exit(run())
