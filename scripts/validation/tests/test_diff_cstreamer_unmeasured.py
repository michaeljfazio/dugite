"""`diff-cstreamer-dumps.py` on the Conway sections the oracle does not write yet.

The input is `fixtures/conway-gov-unmeasured.json`, which `dugite-node`'s test
`the_unmeasured_sections_match_the_comparators_fixture` requires the real dump to equal.

Run with:
    python3 -m pytest scripts/validation/tests/test_diff_cstreamer_unmeasured.py
"""

from __future__ import annotations

import copy
import importlib.util
import json
import subprocess
import sys
from pathlib import Path

import pytest

VALIDATION = Path(__file__).resolve().parents[1]
DIFF = VALIDATION / "diff-cstreamer-dumps.py"
SECTIONS = json.loads((VALIDATION / "fixtures" / "conway-gov-unmeasured.json").read_text())


def load(name: str):
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), VALIDATION / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def dump(sections: dict) -> dict:
    return {
        "epoch": 1300,
        "snapshotEraName": "Conway",
        "conwayGov": {"drepDistr": {"drep-alwaysAbstain": 20}, **copy.deepcopy(sections)},
    }


def compare(tmp_path: Path, dugite: dict, oracle: dict) -> tuple[int, str, dict]:
    for side, name, content in (("d", "1300.json", dugite), ("c", "1300-1.json", oracle)):
        (tmp_path / side).mkdir(exist_ok=True)
        (tmp_path / side / name).write_text(json.dumps(content))
    report = tmp_path / "report.json"
    run = subprocess.run(
        [sys.executable, str(DIFF), "--dugite", str(tmp_path / "d"),
         "--cstreamer", str(tmp_path / "c"), "--json", str(report)],
        capture_output=True, text=True, check=False)
    assert report.exists(), run.stderr
    return run.returncode, run.stdout, json.loads(report.read_text())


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
    assert rc == 2, out
    assert "SCHEMA GAPS" in out and report["unmeasured"] == {}


def test_nothing_is_required_before_conway(tmp_path):
    babbage = {"epoch": 1300, "snapshotEraName": "Babbage", "reserves": 1, "conwayGov": None}
    rc, out, report = compare(tmp_path, babbage, babbage)
    assert rc == 0, out
    assert report["unmeasured"] == {}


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
