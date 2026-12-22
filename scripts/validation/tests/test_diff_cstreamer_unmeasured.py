"""`diff-cstreamer-dumps.py` on the Conway sections the oracle does not write yet.

The input is `fixtures/conway-gov-unmeasured.json`, which `dugite-node`'s test
`the_unmeasured_sections_match_the_comparators_fixture` requires the real dump to equal.

Run with:
    python3 -m pytest scripts/validation/tests/test_diff_cstreamer_unmeasured.py
"""

from __future__ import annotations

import copy
import importlib.util
import io
import json
import subprocess
import sys
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

import pytest

VALIDATION = Path(__file__).resolve().parents[1]
DIFF = VALIDATION / "diff-cstreamer-dumps.py"
SECTIONS = json.loads((VALIDATION / "fixtures" / "conway-gov-unmeasured.json").read_text())


def load(name: str):
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), VALIDATION / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


COMPARER = load("diff-cstreamer-dumps")

# What the oracle's dump has always written beside the three sections.
CONSTITUTION = {"anchor": {"url": "https://example.invalid/c", "dataHash": "00"}}
BASE = {
    "drepDistr": {"drep-alwaysAbstain": 20},
    "committee": None,
    "constitution": CONSTITUTION,
    "committeeState": {"csCommitteeCreds": {}},
    "nextEnactState": {
        "committee": None, "constitution": CONSTITUTION, "curPParams": {"minFeeA": 44},
        "prevPParams": {"minFeeA": 44}, "prevGovActionIds": {"Committee": None}},
}

HALF = {"numerator": 1, "denominator": 2}
UNITS = {"memory": 1, "steps": 2}

# The keys outside `conwayGov`, as both writers spell them.
BYRON = {
    "utxo": {"count": 1, "balance": 2},
    "byronDelegation": {"count": 7},
    "byronProtocolParams": {
        "scriptVersion": 0, "maxBlockSize": 1, "maxTxSize": 2, "txFeePolicy": {"summand": 3}},
    "byronUpdateEpoch": 0,
    "lastSlot": 21599,
}
SHELLEY = {
    "epochNonce": "ab" * 32,
    "protocolParams": {
        "rho": HALF, "tau": HALF, "d": HALF, "a0": HALF, "nOpt": 500, "minPoolCost": 1,
        "protocolVersion": {"major": 9, "minor": 0}},
    "commonProtocolParams": {
        "minFeeA": 1, "minFeeB": 2, "maxBlockBodySize": 3, "maxTxSize": 4,
        "maxBlockHeaderSize": 5, "keyDeposit": 6, "poolDeposit": 7, "eMax": 8},
    "totalStake": 100,
    "activeStake": 90,
    "eta": HALF,
    "expectedBlocks": 21600,
    "rupdNext": {"totalDistributed": 5},
    "rupdApplied": {"totalDistributed": 4},
    "treasury": 10,
    "reserves": 20,
    "totalPools": 1,
    "poolDistribution": [{"poolId": "aa", "stake": HALF, "stakeLovelace": 90}],
    "epochFees": 3,
    "deposits": {"stakeKey": 1, "pool": 2, "dRep": 3, "proposal": 4, "total": 10},
    "snapshots": {
        name: {"name": name, "stake": {"keyHash-00": 90}, "delegations": {"keyHash-00": "aa"},
               "poolParams": {"aa": {"cost": 1}},
               **({} if name == "set" else {"blocks": {"aa": 1}})}
        for name in ("mark", "set", "go")},
}
MIR = {"iRReserves": {}, "iRTreasury": {}, "deltaReserves": 0, "deltaTreasury": 0}
ALONZO = {
    "costModels": {"PlutusV1": [1]}, "executionUnitPrices": {"priceMemory": HALF},
    "maxTxExUnits": UNITS, "maxBlockExUnits": UNITS, "maxValueSize": 1,
    "collateralPercentage": 150, "maxCollateralInputs": 3}
BABBAGE = {**ALONZO, "coinsPerUTxOByte": 4310}
CONWAY = {
    **BABBAGE, "poolVotingThresholds": {"committeeNormal": HALF},
    "dRepVotingThresholds": {"committeeNormal": HALF}, "committeeMinSize": 7,
    "committeeMaxTermLength": 146, "govActionLifetime": 6, "govActionDeposit": 1,
    "dRepDeposit": 2, "dRepActivity": 20, "minFeeRefScriptCostPerByte": HALF}


def era_dump(era: str) -> dict:
    """A whole dump of `era`, without the three sections."""
    top = {"epoch": 1300, "snapshotEraName": era, "conwayGov": None}
    if era == "Byron":
        return copy.deepcopy({**top, **BYRON})
    top |= SHELLEY
    top["eraProtocolParams"] = {
        "Alonzo": ALONZO, "Babbage": BABBAGE, "Conway": CONWAY}.get(era)
    if era == "Conway":
        top["conwayGov"] = BASE
    else:
        top["instantaneousRewards"] = MIR
    return copy.deepcopy(top)


def dump(sections: dict) -> dict:
    out = era_dump("Conway")
    out["conwayGov"] |= copy.deepcopy(sections)
    return out


def compare(tmp_path: Path, dugite: dict, oracle: dict) -> tuple[int, str, dict]:
    return compare_epochs(tmp_path, {1300: dugite}, {1300: oracle})


def compare_epochs(tmp_path: Path, dugite: dict, oracle: dict, *args) -> tuple[int, str, dict]:
    for side, suffix, epochs in (("d", "", dugite), ("c", "-1", oracle)):
        (tmp_path / side).mkdir(parents=True, exist_ok=True)
        for epoch, content in epochs.items():
            (tmp_path / side / f"{epoch}{suffix}.json").write_text(json.dumps(content))
    report = tmp_path / "report.json"
    out, err = io.StringIO(), io.StringIO()
    argv = [str(DIFF), "--dugite", str(tmp_path / "d"), "--cstreamer", str(tmp_path / "c"),
            "--json", str(report), *args]
    # In this process: a new interpreter for each of these tests takes minutes.
    with mock.patch.object(sys, "argv", argv), redirect_stdout(out), redirect_stderr(err):
        rc = COMPARER.run()
    assert report.exists(), err.getvalue()
    return rc, out.getvalue(), json.loads(report.read_text())


def leaves(node, at=()):
    """Every scalar, by its path into the fixture."""
    if isinstance(node, (dict, list)):
        for key, child in node.items() if isinstance(node, dict) else enumerate(node):
            yield from leaves(child, (*at, key))
    else:
        yield at, node


def members(node, at=()):
    """Every map entry and list element, by its path into the fixture."""
    if isinstance(node, (dict, list)):
        for key, child in node.items() if isinstance(node, dict) else enumerate(node):
            yield (*at, key)
            yield from members(child, (*at, key))


def parent_of(node, path):
    for key in path[:-1]:
        node = node[key]
    return node


def ids(path) -> str:
    return ".".join(map(str, path))


LEAVES = list(leaves(SECTIONS))


def test_two_equal_dumps_pass(tmp_path):
    rc, out, report = compare(tmp_path, dump(SECTIONS), dump(SECTIONS))
    assert rc == 0, out
    assert "PASS" in out and "UNMEASURED" not in out
    assert report["unmeasured"] == {}


@pytest.mark.parametrize("path,value", LEAVES, ids=[ids(p) for p, _ in LEAVES])
@pytest.mark.parametrize("side", ["dugite", "oracle"])
def test_altering_any_leaf_is_a_divergence(tmp_path, side, path, value):
    altered = copy.deepcopy(SECTIONS)
    parent_of(altered, path)[path[-1]] = (
        not value if isinstance(value, bool)
        else value + 1 if isinstance(value, int)
        else value + "0")
    pair = (altered, SECTIONS) if side == "dugite" else (SECTIONS, altered)
    rc, out, report = compare(tmp_path, *map(dump, pair))
    assert rc == 1, out
    assert len(report["diff"]) == 1, report["diff"]
    assert next(iter(report["diff"])).startswith("conwayGov." + ".".join(path[:2]))


# An entry of a map or list that one side lacks. The sections and their own keys are the
# schema, so those are not here.
ENTRIES = [p for p in members(SECTIONS)
           if isinstance(parent_of(SECTIONS, p), list) or p[-1] == "anchor"
           or (len(p) == 3 and isinstance(p[-1], str))]


@pytest.mark.parametrize("path", ENTRIES, ids=[ids(p) for p in ENTRIES])
@pytest.mark.parametrize("side", ["dugite", "oracle"])
def test_removing_any_entry_is_a_divergence(tmp_path, side, path):
    altered = copy.deepcopy(SECTIONS)
    del parent_of(altered, path)[path[-1]]
    pair = (altered, SECTIONS) if side == "dugite" else (SECTIONS, altered)
    rc, out, _ = compare(tmp_path, *map(dump, pair))
    assert rc == 1, out


def test_enactment_order_is_compared(tmp_path):
    altered = copy.deepcopy(SECTIONS)
    altered["ratifyState"]["enactedGovActions"].reverse()
    rc, out, _ = compare(tmp_path, dump(altered), dump(SECTIONS))
    assert rc == 1, out


@pytest.mark.parametrize("missing", list(SECTIONS))
@pytest.mark.parametrize("dugite_has_it", [True, False])
@pytest.mark.parametrize("null", [True, False])
def test_a_section_the_oracle_lacks_is_unmeasured(tmp_path, missing, dugite_has_it, null):
    without = {k: v for k, v in SECTIONS.items() if k != missing}
    if null:
        without[missing] = None
    rc, out, report = compare(
        tmp_path, dump(SECTIONS if dugite_has_it else without), dump(without))
    assert rc == 2, out
    assert "PASS" not in out
    assert report["unmeasured"] == {f"conwayGov.{missing}": [1300]}
    assert not any(missing in p for p in report["match"])


def test_the_oracle_as_it_is_today_leaves_the_ratify_state_unmeasured(tmp_path):
    rc, out, _ = compare(tmp_path, dump(SECTIONS), dump({}))
    assert rc == 2
    assert "completed RatifyState: unmeasured" in out


def test_a_divergence_is_not_hidden_behind_an_unmeasured_section(tmp_path):
    oracle = dump({})
    oracle["conwayGov"]["drepDistr"]["drep-alwaysAbstain"] = 21
    rc, out, _ = compare(tmp_path, dump(SECTIONS), oracle)
    assert rc == 1, out
    assert "UNMEASURED" in out and "DIVERGENCES" in out


@pytest.mark.parametrize("missing", list(SECTIONS))
def test_a_section_dugite_lacks_is_a_schema_gap(tmp_path, missing):
    without = {k: v for k, v in SECTIONS.items() if k != missing}
    rc, out, report = compare(tmp_path, dump(without), dump(SECTIONS))
    assert rc == 4, out
    assert "SCHEMA GAPS" in out and report["unmeasured"] == {}


# Every key the comparison needs inside the three sections, by its path in the fixture.
# A DRep's `anchor` is not one: it is absent for `SNothing`.
REQUIRED = [p for p in members(SECTIONS)
            if p[-1] != "anchor"
            and (len(p) == 2 or (len(p) == 4 and p[1] in ("dreps", "psDRepState")))]


def test_the_required_leaves_are_the_ones_the_dump_writes():
    assert {(*p[:2], *p[3:]) for p in REQUIRED} == {
        ("vState", "dreps"), ("vState", "numDormantEpochs"),
        *(("vState", "dreps", k) for k in ("expiry", "deposit", "delegators")),
        ("pulsingSnapshot", "psProposals"), ("pulsingSnapshot", "psDRepState"),
        *(("pulsingSnapshot", "psDRepState", k) for k in ("expiry", "deposit", "delegators")),
        ("pulsingSnapshot", "psPoolDistr"),
        ("ratifyState", "enactedGovActions"), ("ratifyState", "expiredGovActions"),
        ("ratifyState", "ratificationDelayed"), ("ratifyState", "ensWithdrawals"),
    }


@pytest.mark.parametrize("path", REQUIRED, ids=[ids(p) for p in REQUIRED])
@pytest.mark.parametrize("dugite_has_it", [True, False])
@pytest.mark.parametrize("null", [True, False])
def test_a_leaf_the_oracle_lacks_is_unmeasured(tmp_path, path, dugite_has_it, null):
    without = copy.deepcopy(SECTIONS)
    if null:
        parent_of(without, path)[path[-1]] = None
    else:
        del parent_of(without, path)[path[-1]]
    rc, out, report = compare(
        tmp_path, dump(SECTIONS if dugite_has_it else without), dump(without))
    assert rc == 4, out
    assert "PASS" not in out
    shape = ".".join(path) if len(path) == 2 else f"{path[0]}.{path[1]}[].{path[3]}"
    assert report["unmeasured"] == {f"conwayGov.{shape}": [1300]}


@pytest.mark.parametrize("section", list(SECTIONS))
def test_an_empty_section_on_both_sides_is_unmeasured(tmp_path, section):
    empty = {**SECTIONS, section: {}}
    rc, out, report = compare(tmp_path, dump(empty), dump(empty))
    assert rc == 4, out
    assert "PASS" not in out
    assert set(report["unmeasured"]) == {f"conwayGov.{section}.{k}" for k in SECTIONS[section]}


@pytest.mark.parametrize("key", list(BASE))
def test_a_governance_key_missing_on_both_sides_is_unmeasured(tmp_path, key):
    without = dump(SECTIONS)
    del without["conwayGov"][key]
    rc, out, report = compare(tmp_path, without, without)
    assert rc == 4, out
    assert report["unmeasured"] == {f"conwayGov.{key}": [1300]}


@pytest.mark.parametrize("era", ["<absent>", None, "", "Shelly"])
def test_an_unknown_era_is_unmeasured(tmp_path, era):
    content = dump({})
    if era == "<absent>":
        del content["snapshotEraName"]
    else:
        content["snapshotEraName"] = era
    rc, out, report = compare(tmp_path, content, content)
    assert rc == 4, out
    assert "PASS" not in out
    assert report["unmeasured"] == {"snapshotEraName": [1300]}


@pytest.mark.parametrize("era", ["Byron", "Shelley", "Conway"])
@pytest.mark.parametrize("lacking", ["dugite", "oracle"])
def test_an_epoch_only_one_side_dumped_is_unmeasured(tmp_path, lacking, era):
    both, one = {1300: dump(SECTIONS)}, {1300: dump(SECTIONS), 1301: dump(SECTIONS)}
    one[1301]["snapshotEraName"] = era
    pair = (both, one) if lacking == "dugite" else (one, both)
    rc, out, report = compare_epochs(tmp_path, *pair)
    assert rc == 4, out
    assert "PASS" not in out
    assert report["unmeasured_epochs"] == {
        "dugite": [1301] if lacking == "dugite" else [],
        "cstreamer": [1301] if lacking == "oracle" else [],
    }


def test_an_epoch_neither_side_dumped_is_unmeasured(tmp_path):
    epochs = {1300: dump(SECTIONS), 1302: dump(SECTIONS)}
    rc, out, report = compare_epochs(tmp_path, epochs, epochs)
    assert rc == 4, out
    assert report["unmeasured_epochs"] == {"dugite": [1301], "cstreamer": [1301]}


def test_a_shorter_range_has_to_be_asked_for(tmp_path):
    longer = {e: dump(SECTIONS) for e in range(1299, 1303)}
    shorter = {e: longer[e] for e in (1300, 1301)}
    rc, out, _ = compare_epochs(tmp_path, longer, shorter, "--from-epoch", "1300", "--to-epoch", "1301")
    assert rc == 0, out
    assert "1300..1301" in out
    # A bound that nothing reaches is not a shorter range.
    rc, out, report = compare_epochs(
        tmp_path, longer, shorter, "--from-epoch", "1300", "--to-epoch", "1302")
    assert rc == 4, out
    assert report["unmeasured_epochs"] == {"dugite": [], "cstreamer": [1302]}
    rc, out, report = compare_epochs(
        tmp_path, longer, shorter, "--from-epoch", "1300", "--to-epoch", "1303")
    assert rc == 4, out
    assert report["unmeasured_epochs"] == {"dugite": [1303], "cstreamer": [1302, 1303]}


def test_a_new_gap_is_not_hidden_behind_the_standing_unmeasured_sections(tmp_path):
    oracle = dump({})
    del oracle["conwayGov"]["committeeState"]
    rc, out, _ = compare(tmp_path, dump(SECTIONS), oracle)
    assert rc == 4, out
    dugite = dump(SECTIONS)
    del dugite["conwayGov"]["committeeState"]
    rc, out, _ = compare(tmp_path, dugite, dump({}))
    assert rc == 4, out


ERAS = ["Byron", "Shelley", "Allegra", "Mary", "Alonzo", "Babbage", "Conway"]


@pytest.mark.parametrize("era", ERAS[:-1])
def test_nothing_of_conway_is_required_before_conway(tmp_path, era):
    rc, out, report = compare(tmp_path, era_dump(era), era_dump(era))
    assert rc == 0, out
    assert report["unmeasured"] == {}


# Maps whose keys are data, so that an entry of theirs is not a required key.
DATA_MAPS = {"drepDistr", "costModels", "stake", "delegations", "poolParams", "blocks",
             "iRReserves", "iRTreasury", "csCommitteeCreds"}
# Objects compared leaf by leaf, whose own keys the comparer does not name.
OPAQUE = {"constitution", "curPParams", "prevPParams", "prevGovActionIds", "eta",
          "poolDistribution", "rho", "tau", "d", "a0", "txFeePolicy", "executionUnitPrices",
          "maxTxExUnits", "maxBlockExUnits", "poolVotingThresholds", "dRepVotingThresholds",
          "minFeeRefScriptCostPerByte", "rupdApplied"}
# The keys that both writers may leave null at any epoch.
NULLABLE = {("epochNonce",), ("conwayGov", "committee"),
            ("conwayGov", "nextEnactState", "committee")}


def named(node, at=()):
    """Every key the comparer must require, by its path."""
    for key, child in node.items():
        if at or key not in ("epoch", "snapshotEraName"):
            yield (*at, key)
        if isinstance(child, dict) and key not in DATA_MAPS | OPAQUE:
            yield from named(child, (*at, key))


NAMED = [(era, p) for era in ERAS for p in named(era_dump(era))
         if parent_of(era_dump(era), p)[p[-1]] is not None or p in NULLABLE]


@pytest.mark.parametrize("era,path", NAMED, ids=[f"{e}-{ids(p)}" for e, p in NAMED])
@pytest.mark.parametrize("how", ["absent", "null", "wrong type"])
def test_a_key_of_the_era_missing_on_both_sides_is_unmeasured(tmp_path, era, path, how):
    without = era_dump(era)
    if era == "Conway":
        without["conwayGov"] |= copy.deepcopy(SECTIONS)
    parent = parent_of(without, path)
    if how == "absent":
        del parent[path[-1]]
    elif how == "null":
        parent[path[-1]] = None
    else:
        parent[path[-1]] = {} if isinstance(parent[path[-1]], (int, str, list)) else []
    rc, out, report = compare(tmp_path, without, without)
    if how == "null" and path in NULLABLE:
        assert rc == 0, out
        return
    assert rc == 4, out
    assert "PASS" not in out
    assert report["unmeasured"][ids(path)] == [1300]


def without_rupd(era: str) -> dict:
    return {**era_dump(era), "rupdApplied": None}


@pytest.mark.parametrize("era", ["Shelley", "Alonzo"])
def test_no_reward_update_is_applied_in_the_first_shelley_based_epoch(tmp_path, era):
    after_byron = {207: era_dump("Byron"), 208: without_rupd(era)}
    rc, out, _ = compare_epochs(tmp_path / "a", after_byron, after_byron)
    assert rc == 0, out
    # The Byron epoch may lie outside the range, and only one side may have dumped it.
    rc, out, _ = compare_epochs(
        tmp_path / "b", after_byron, {208: without_rupd(era)}, "--from-epoch", "208")
    assert rc == 0, out
    from_genesis = {0: without_rupd(era), 1: era_dump(era)}
    rc, out, _ = compare_epochs(tmp_path / "c", from_genesis, from_genesis)
    assert rc == 0, out


@pytest.mark.parametrize("epochs", [
    {207: era_dump("Byron"), 208: era_dump("Shelley"), 209: without_rupd("Shelley")},
    {0: era_dump("Alonzo"), 1: without_rupd("Alonzo")},
    {235: era_dump("Shelley"), 236: without_rupd("Allegra")},
    {300: without_rupd("Alonzo")},
], ids=["second Shelley epoch", "epoch 1 of a chain without Byron", "first Allegra epoch",
        "nothing says what came before"])
def test_a_later_epoch_without_an_applied_reward_update_is_unmeasured(tmp_path, epochs):
    rc, out, report = compare_epochs(tmp_path, epochs, epochs)
    assert rc == 4, out
    assert report["unmeasured"] == {"rupdApplied": [max(epochs)]}


def test_a_byron_epoch_on_one_side_only_does_not_excuse_the_other(tmp_path):
    dugite = {207: era_dump("Byron"), 208: without_rupd("Shelley")}
    oracle = {207: era_dump("Shelley"), 208: without_rupd("Shelley")}
    _, _, report = compare_epochs(tmp_path, dugite, oracle)
    assert report["unmeasured"]["rupdApplied"] == [208]


@pytest.mark.parametrize("era", ERAS)
def test_an_era_label_alone_is_not_a_comparison(tmp_path, era):
    rc, out, _ = compare(tmp_path, {"snapshotEraName": era}, {"snapshotEraName": era})
    assert rc == 4, out


@pytest.mark.parametrize("path", [p for p in REQUIRED if len(p) == 2], ids=ids)
def test_a_section_key_of_the_wrong_type_on_both_sides_is_unmeasured(tmp_path, path):
    wrong = copy.deepcopy(SECTIONS)
    old = parent_of(wrong, path)[path[-1]]
    parent_of(wrong, path)[path[-1]] = [] if isinstance(old, dict) else {}
    rc, out, report = compare(tmp_path, dump(wrong), dump(wrong))
    assert rc == 4, out
    assert report["unmeasured"] == {f"conwayGov.{ids(path)}": [1300]}


@pytest.mark.parametrize("leaf", ["expiry", "deposit", "delegators"])
def test_a_drep_leaf_of_the_wrong_type_on_both_sides_is_unmeasured(tmp_path, leaf):
    wrong = copy.deepcopy(SECTIONS)
    next(iter(wrong["vState"]["dreps"].values()))[leaf] = {}
    rc, out, report = compare(tmp_path, dump(wrong), dump(wrong))
    assert rc == 4, out
    assert report["unmeasured"] == {f"conwayGov.vState.dreps[].{leaf}": [1300]}


@pytest.mark.parametrize("side", ["dugite", "oracle"])
def test_the_wrong_type_on_one_side_never_passes(tmp_path, side):
    wrong = dump(SECTIONS)
    wrong["snapshots"]["mark"]["stake"] = []
    pair = (wrong, dump(SECTIONS)) if side == "dugite" else (dump(SECTIONS), wrong)
    rc, out, _ = compare(tmp_path, *pair)
    assert rc == 1, out


def test_the_verdict_counts_the_entries_of_the_conway_sections(tmp_path):
    def verdict(out: str) -> str:
        return next(line for line in out.splitlines() if line.startswith("PASS"))

    empty = {
        "vState": {"dreps": {}, "numDormantEpochs": 0},
        "pulsingSnapshot": {"psProposals": [], "psDRepState": {}, "psPoolDistr": {}},
        "ratifyState": {"enactedGovActions": [], "expiredGovActions": [],
                        "ratificationDelayed": False, "ensWithdrawals": {}}}
    rc, out, report = compare(tmp_path, dump(empty), dump(empty))
    assert rc == 0, out
    assert "dreps 0, psProposals 0, psDRepState 0, psPoolDistr 0, enactedGovActions 0, " \
           "expiredGovActions 0, ensWithdrawals 0" in verdict(out)
    assert set(report["conway_entries"].values()) == {0}

    rc, out, report = compare(tmp_path, dump(SECTIONS), dump(SECTIONS))
    assert rc == 0, out
    dreps = len(SECTIONS["vState"]["dreps"])
    assert f"dreps {dreps}, " in verdict(out)
    assert report["conway_entries"]["dreps"] == dreps


@pytest.mark.parametrize("side,names", [
    ("d", ("1300.json", "01300.json")), ("c", ("1300-1.json", "1300-2.json"))])
def test_two_files_for_one_epoch_are_refused(tmp_path, side, names):
    compare(tmp_path, dump(SECTIONS), dump(SECTIONS))
    stale = dump(SECTIONS)
    stale["treasury"] += 1
    # The stale file sorts first, so keeping the last one would hide it.
    for name, content in zip(sorted(names), (stale, dump(SECTIONS))):
        (tmp_path / side / name).write_text(json.dumps(content))
    run = subprocess.run(
        [sys.executable, str(DIFF), "--dugite", str(tmp_path / "d"),
         "--cstreamer", str(tmp_path / "c")], capture_output=True, text=True, check=False)
    assert run.returncode == 5, run.stdout
    assert "PASS" not in run.stdout
    assert all(name in run.stderr for name in names)


@pytest.mark.parametrize("break_it", ["usage", "input", "exception"])
def test_a_failed_comparer_leaves_no_earlier_report(tmp_path, break_it):
    rc, _, report = compare(tmp_path, dump(SECTIONS), dump(SECTIONS))
    assert (rc, report["exit_code"]) == (0, 0)
    extra = ["--no-such-option"] if break_it == "usage" else []
    if break_it == "input":
        (tmp_path / "c" / "1300-2.json").write_text("{}")
    if break_it == "exception":
        (tmp_path / "c" / "1300-1.json").write_text("{")
    run = subprocess.run(
        [sys.executable, str(DIFF), "--dugite", str(tmp_path / "d"), "--cstreamer",
         str(tmp_path / "c"), "--json", str(tmp_path / "report.json"), *extra],
        capture_output=True, check=False)
    assert run.returncode == 5
    assert not (tmp_path / "report.json").exists()


def test_a_digested_delegator_set_compares_with_the_raw_one(tmp_path):
    reduced = dump(SECTIONS)
    assert load("reduce-cstreamer-dumps").reduce_obj(reduced)
    drep = next(iter(reduced["conwayGov"]["vState"]["dreps"].values()))
    assert drep["delegators"]["__count__"] == 2
    rc, out, _ = compare(tmp_path, dump(SECTIONS), reduced)
    assert rc == 0, out

    drep["delegators"] = load("diff-cstreamer-dumps").digest_of_set(["keyHash-" + "71" * 28])
    rc, out, _ = compare(tmp_path, dump(SECTIONS), reduced)
    assert rc == 1, out


def test_a_large_drep_map_is_compared_entry_by_entry(tmp_path):
    many = copy.deepcopy(SECTIONS)
    dreps = many["vState"]["dreps"]
    template = next(iter(dreps.values()))
    for i in range(600):
        dreps[f"keyHash-{i:056x}"] = copy.deepcopy(template)
    altered = copy.deepcopy(many)
    altered["vState"]["dreps"][f"keyHash-{7:056x}"]["expiry"] += 1
    rc, out, report = compare(tmp_path, dump(altered), dump(many))
    assert rc == 1, out
    assert list(report["diff"]) == ["conwayGov.vState.dreps[].expiry"]


def test_a_comparer_that_fails_has_a_code_of_its_own(tmp_path):
    def code(*args) -> int:
        return subprocess.run([sys.executable, str(DIFF), *args],
                              capture_output=True, check=False).returncode

    assert code("--no-such-option") == 5
    assert code("--dugite", str(tmp_path / "none"), "--cstreamer", str(tmp_path / "none")) == 5
    assert code("--help") == 0
