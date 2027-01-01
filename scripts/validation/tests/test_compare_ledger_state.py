"""Test compare-ledger-state.py and testnet/local-devnet/lib/ledger-state-parity.sh
on made-up replies: no node, chain or cardano-cli.

    python3 -m pytest scripts/validation/tests/test_compare_ledger_state.py
"""

from __future__ import annotations

import copy
import importlib.util
import json
import os
import subprocess
from pathlib import Path

import pytest

REPO = Path(__file__).resolve().parents[3]
SCRIPT = REPO / "scripts/validation/compare-ledger-state.py"
LIB = REPO / "testnet/local-devnet/lib/ledger-state-parity.sh"

spec = importlib.util.spec_from_file_location("compare_ledger_state", SCRIPT)
assert spec and spec.loader
cls = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cls)


def cbor(x) -> bytes:
    def head(major: int, n: int) -> bytes:
        if n < 24:
            return bytes([major << 5 | n])
        for info, size in ((24, 1), (25, 2), (26, 4), (27, 8)):
            if n < 1 << 8 * size:
                return bytes([major << 5 | info]) + n.to_bytes(size, "big")
        raise ValueError(n)

    if isinstance(x, bool):
        return b"\xf5" if x else b"\xf4"
    if isinstance(x, int):
        return head(0, x)
    if isinstance(x, bytes):
        return head(2, len(x)) + x
    if isinstance(x, list):
        return head(4, len(x)) + b"".join(map(cbor, x))
    if isinstance(x, dict):
        return head(5, len(x)) + b"".join(cbor(k) + cbor(v) for k, v in x.items())
    raise TypeError(x)


def state(full: bool = True) -> list:
    """A NewEpochState with the shape of the real one; not full: a young chain."""
    drep = [30, [[b"url", b"h" * 32]], 500, [b"d" * 28]]
    dreps = {b"\x01" * 28: drep} if full else {}
    enact = [[], [b"c"], [1], [1], 7, {}, [[], [], [], []]]
    ratify = [enact, [[b"a", 0]] if full else [], [[b"e", 0]] if full else [], False]
    snapshot = [[b"p"], {b"\x01" * 28: 9}, copy.deepcopy(dreps), {b"\x02" * 28: 8}]
    gov = [[[[], []], [b"p"]], [], [b"c"], [1], [1], [0], [snapshot, ratify]]
    vstate = [dreps, {}, 2 if full else 0]
    dstate = [{b"\x03" * 28: [1, 2]}, {}, {b"g": b"h"}, [{}, {}, 0, 0]]
    ledger = [
        [vstate, [{}, {}], dstate],
        [{}, 3, 4, gov, [{}], 0],
        [[b"e", 9]] if full else [],
    ]
    nonmyopic = [{b"\x02" * 28: [1, 2]}, 5]
    epoch_state = [[1_000_000, 2_000_000], ledger, [1, 2, 3, 4], nonmyopic]
    return [2100, 5, {b"\x02" * 28: 3}, {}, epoch_state, [[1]] if full else [], []]


def get(s: list, path: tuple[int, ...]):
    """The parent of the item at the path, and its key there."""
    for i in path[:-1]:
        s = s[i] if isinstance(s, list) else list(s.values())[i]
    return s, path[-1]


def verdicts(rows) -> dict[str, str]:
    return {r[1]: r[0] for r in rows}


def run(*args) -> subprocess.CompletedProcess:
    return subprocess.run(
        ["python3", str(SCRIPT), *map(str, args)], capture_output=True, text=True
    )


def write(path: Path, s, as_hex: bool = False) -> Path:
    b = s if isinstance(s, bytes) else cbor(s)
    path.write_bytes(b.hex().encode() + b"\n" if as_hex else b)
    return path


def test_equal_replies(tmp_path: Path) -> None:
    a, b = write(tmp_path / "a", state()), write(tmp_path / "b", state(), as_hex=True)
    r = run("sample", a, b)
    assert r.returncode == 0, r.stdout
    v = verdicts([line.split("\t") for line in r.stdout.splitlines()])
    assert v["whole-reply"] == "PASS"
    assert v["dormant-epochs"] == v["ratify.enacted"] == v["reward-update"] == "PASS"
    assert v["UTxO"] == "EMPTY"


def test_empty_on_both_sides_is_never_a_pass() -> None:
    b = cbor(state(full=False))
    v = verdicts(cls.compare(b, b))
    empty = (
        "dormant-epochs ratify.enacted ratify.expired DReps DReps.anchor reward-update"
    )
    assert {v[n] for n in empty.split()} == {"EMPTY"}
    assert v["whole-reply"] == "PASS"


@pytest.mark.parametrize("name", cls.FIELDS)
def test_a_change_in_each_field_is_reported_there_and_only_there(name: str) -> None:
    path = cls.FIELDS[name][0]
    changed = state()
    parent, i = get(changed, path)
    old = parent[i]
    if isinstance(old, dict):
        entry = next(iter(old.values()), [1])  # one more, shaped like the others
        parent[i] = {**old, b"new": entry}
    elif isinstance(old, list):
        parent[i] = [*old, 1]
    else:
        parent[i] = not old if isinstance(old, bool) else old + 1
    rows = cls.compare(cbor(changed), cbor(state()))
    failed = {r[1] for r in rows if r[0] == "FAIL"}
    assert failed - set(cls.PARTS) == {name, "whole-reply"}
    note = next(r[3] for r in rows if r[1] == name)
    assert "offset" in note and "dugite" in note and "cardano-node" in note


def test_a_difference_outside_the_named_fields_fails(tmp_path: Path) -> None:
    changed = state()
    changed[4][1][0][0].append(1)  # a fourth item of VState has no name
    a, b = write(tmp_path / "a", changed), write(tmp_path / "b", state())
    r = run("sample", a, b)
    assert r.returncode == 1
    failed = [x.split("\t")[1] for x in r.stdout.splitlines() if x.startswith("FAIL")]
    assert failed == ["whole-reply"]


def test_the_note_has_the_offsets_and_the_bytes_of_both_sides() -> None:
    changed = state()
    list(changed[4][1][0][0][0].values())[0][2] = 501  # the DRep's deposit
    a, b = cbor(changed), cbor(state())
    offset = next(i for i, (x, y) in enumerate(zip(a, b)) if x != y)
    note = next(r[3] for r in cls.compare(a, b) if r[1] == "DReps")
    assert f"offset {offset} in dugite's reply, {offset} in cardano-node's" in note
    assert "1901f5" in note and "1901f4" in note
    assert (b"\x01" * 28).hex() in note


@pytest.mark.parametrize("bad", [b"", b"\x87\x01", b"\x80", cbor(state()) + b"\x00"])
def test_a_reply_that_cannot_be_read(tmp_path: Path, bad: bytes) -> None:
    good, broken = write(tmp_path / "good", state()), write(tmp_path / "bad", bad)
    assert run("sample", broken, good).returncode == 1  # dugite's fault
    assert run("sample", good, broken).returncode == 3  # nothing to compare with
    assert run("sample", broken, broken).returncode == 3
    assert run("red", broken).returncode == 3


def test_a_crash_is_not_a_difference(tmp_path: Path, monkeypatch) -> None:
    a = str(write(tmp_path / "a", state()))
    monkeypatch.setattr(cls, "sample", lambda a, b: {}[a])
    assert cls.main(["sample", a, a]) == 4


def test_red_control(tmp_path: Path, monkeypatch, capsys) -> None:
    full, young = (
        write(tmp_path / "full", state()),
        write(tmp_path / "young", state(False)),
    )
    assert [x.split("\t")[:2] for x in run("red", full).stdout.splitlines()] == [
        ["PASS", n]
        for n in "DReps|pulser.DReps|treasury,reserves|ratify.delayed|dormant-epochs".split(
            "|"
        )
    ]
    r = run("red", young)
    assert r.returncode == 0 and r.stdout.count("PASS") == 3
    # A comparison that sees nothing, and one that points at the wrong field.
    monkeypatch.setattr(cls, "compare", lambda a, b: [("PASS", "whole-reply", "", "")])
    assert cls.red(str(full)) == 1
    everything = [("FAIL", n, "", "") for n in (*cls.FIELDS, "whole-reply")]
    monkeypatch.setattr(cls, "compare", lambda a, b: everything)
    assert cls.red(str(full)) == 1
    assert "FAIL\tDReps" in capsys.readouterr().out


# ---- The sampler, with a stub cardano-cli ------------------------------------

# The stub reads its world from $WORLD/tips.json: a list of tips. Every call of the
# sampler's pause (`sleep`) moves to the next tip; the last one stays.
CLI = """#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
w = Path(os.environ["WORLD"]); a = sys.argv[1:]
side = "cardano" if a[a.index("--socket-path") + 1] == "C" else "dugite"
tips = json.loads((w / "tips.json").read_text())
now = tips[min(len(list(w.glob("tick.*"))), len(tips) - 1)]
tip = {**now, **now.get(side, {})}
if "tip" in a:
    if tip.get("down"): sys.exit(1)
    print(json.dumps(tip))
else:
    if tip.get("fails"): print("DecoderFailure", file=sys.stderr); sys.exit(1)
    Path(a[a.index("--out-file") + 1]).write_bytes((w / tip["reply"]).read_bytes())
"""
SLEEP = """#!/bin/sh
: > "$(mktemp "$WORLD/tick.XXXXXXXX")"
exec /bin/sleep 0.02
"""


def tip(epoch: int, left: int, reply: str = "full", **more) -> dict:
    block = epoch * 400 + 400 - left
    more = {"block": block, "hash": f"{block:064x}", "reply": reply, **more}
    return {"epoch": epoch, "slotsToEpochEnd": left, **more}


def sampler(tmp_path: Path, tips: list[dict], last: int, need: str, compare=SCRIPT):
    world = tmp_path / "world"
    world.mkdir()
    write(world / "full", state())
    write(world / "young", state(full=False))
    changed = state()
    changed[4][1][0][0][2] = 3  # dormant epochs
    write(world / "changed", changed)
    (world / "tips.json").write_text(json.dumps(tips))
    for name, text in (("cardano-cli", CLI), ("sleep", SLEEP)):
        (world / name).write_text(text)
        (world / name).chmod(0o755)
    out = tmp_path / "out"
    ticks = len(tips)
    script = f"""
set -uo pipefail
. "{LIB}"
LSP_COMPARE="{compare}"
lsp_start D C "{out}"
for i in $(seq 600); do
    [ "$(ls "$WORLD" | grep -c tick)" -ge {ticks + 2} ] && break; /bin/sleep 0.05
done
lsp_finish {last} "{need}"; echo "code $?"
"""
    env = {
        **os.environ,
        "WORLD": str(world),
        "PATH": f"{world}:{os.environ['PATH']}",
        "LD_REPO_ROOT": str(REPO),
        "LD_MAGIC": "42",
        "LSP_TRIES": "4",
    }
    r = subprocess.run(
        ["bash", "-c", script], capture_output=True, text=True, env=env, timeout=120
    )
    rows = [x.split("\t") for x in (out / "verdict.tsv").read_text().splitlines()]
    assert r.stdout.startswith("code "), r.stdout + r.stderr
    return int(r.stdout.split()[1]), {x[1]: (x[0], x[2]) for x in rows}, out


def test_round_with_everything_measured(tmp_path: Path) -> None:
    tips = [tip(1, 300, "young"), tip(1, 50), tip(2, 300), tip(2, 50), tip(3, 390)]
    code, v, out = sampler(tmp_path, tips, 3, "dormant-epochs,ratify.enacted")
    assert code == 0, v
    assert v["e1-early"][0] == v["e1-late"][0] == v["e2-late"][0] == v["e3-early"][0]
    assert v["dormant-epochs"][1].endswith("e1-late e2-early e2-late e3-early")
    assert v["red-control"] == ("PASS", "every changed bit was reported, in 5 samples")
    assert (out / "e1-early/dugite").read_bytes() == cbor(state(full=False))
    assert (out / "e1-early/cardano-node").exists()


def test_a_field_that_was_always_empty_is_not_measured(tmp_path: Path) -> None:
    tips = [tip(1, 300, "young"), tip(1, 50, "young")]
    code, v, _ = sampler(tmp_path, tips, 1, "dormant-epochs,pools")
    assert code == 3
    assert v["dormant-epochs"][0] == "NOTMEASURED" and v["pools"][0] == "PASS"


def test_a_difference_fails_and_the_red_control_still_runs(tmp_path: Path) -> None:
    tips = [tip(1, 300, dugite={"reply": "changed"}), tip(1, 50)]
    code, v, out = sampler(tmp_path, tips, 1, "dormant-epochs")
    assert code == 1
    verdict, detail = v["e1-early"]
    assert verdict == "FAIL" and "dormant-epochs 3/2" in detail and "offset" in detail
    assert v["e1-late"][0] == "PASS" and v["red-control"][0] == "PASS"
    assert (out / "e1-early/dugite").exists() and (
        out / "e1-early/cardano-node"
    ).exists()


def test_different_tips_are_not_measured(tmp_path: Path) -> None:
    code, v, _ = sampler(tmp_path, [tip(1, 300, dugite={"hash": "x"})], 1, "pools")
    assert code == 3
    assert v["e1-early"][0] == v["epoch-1"][0] == v["red-control"][0] == "NOTMEASURED"


def test_the_slots_left_may_differ_at_one_block(tmp_path: Path) -> None:
    tips = [tip(1, 300, dugite={"slotsToEpochEnd": 299})]
    code, v, _ = sampler(tmp_path, tips, 1, "pools")
    assert code == 0, v


def test_an_epoch_without_a_sample_is_not_measured(tmp_path: Path) -> None:
    code, v, _ = sampler(tmp_path, [tip(1, 300), tip(3, 300)], 4, "pools")
    assert code == 3
    assert v["epoch-2"][0] == v["epoch-4"][0] == "NOTMEASURED" and "epoch-3" not in v


def test_a_skipped_phase_is_not_measured(tmp_path: Path) -> None:
    # Joined in the last slots of epoch 1, no late phase in 2, no early one in 3.
    tips = [tip(1, 50), tip(2, 300), tip(3, 50), tip(4, 300)]
    code, v, _ = sampler(tmp_path, tips, 4, "pools")
    assert code == 3
    missing = {n for n, (verdict, _) in v.items() if verdict == "NOTMEASURED"}
    assert missing == {"e2-late", "e3-early"}


@pytest.mark.parametrize("first, last", [(0, 0), (1, 0), (1, 2)])
def test_a_last_epoch_below_a_sampled_one_is_refused(
    tmp_path: Path, first: int, last: int
) -> None:
    # `cur_epoch` of the round prints 0 if the reply has no epoch. Without the check
    # nothing is due after epoch 0 and the round passes; the gap must show as well.
    tips = [tip(first, 300), tip(first, 50), tip(first + 2, 300)]
    code, v, _ = sampler(tmp_path, tips, last, "pools")
    assert code == 3, v
    said = f"the caller says {last}, but epoch {first + 2} was sampled"
    assert v["last-epoch"] == ("NOTMEASURED", said)
    assert v[f"epoch-{first + 1}"][0] == "NOTMEASURED"
    assert f"e{first + 2}-late" not in v


def test_a_restart_of_dugite_only_costs_tries(tmp_path: Path) -> None:
    down = tip(1, 300, dugite={"down": True})
    code, v, _ = sampler(tmp_path, [down, down, tip(1, 290)], 1, "pools")
    assert code == 0, v


def test_only_dugites_query_fails(tmp_path: Path) -> None:
    code, v, _ = sampler(tmp_path, [tip(1, 300, dugite={"fails": True})], 1, "pools")
    assert code == 1
    assert v["e1-early"][0] == "FAIL" and "DecoderFailure" in v["e1-early"][1]


def test_both_queries_fail(tmp_path: Path) -> None:
    code, v, _ = sampler(tmp_path, [tip(1, 300, fails=True)], 1, "pools")
    assert code == 3 and v["e1-early"][0] == "NOTMEASURED"


def test_no_node_answers(tmp_path: Path) -> None:
    code, v, _ = sampler(tmp_path, [tip(1, 300, down=True)], 1, "pools")
    assert code == 3
    assert v["samples"][0] == v["red-control"][0] == "NOTMEASURED"


@pytest.mark.parametrize("command", ["red", "round"])
def test_a_broken_comparer_fails_the_round(tmp_path: Path, command: str) -> None:
    broken = tmp_path / "broken.py"
    code = "2" if command == "round" else "1"
    broken.write_text(
        "import subprocess, sys\n"
        f"if sys.argv[1] == {command!r}: sys.exit({code})\n"
        f"sys.exit(subprocess.run([sys.executable, {str(SCRIPT)!r}, *sys.argv[1:]]).returncode)\n"
    )
    code_, v, _ = sampler(tmp_path, [tip(1, 300)], 1, "pools", broken)
    assert code_ == 1
    assert v["red-control-e1-early" if command == "red" else "verdict"][0] == "FAIL"


def test_the_layout_of_cardano_node_11_is_refused(tmp_path: Path) -> None:
    old = state()
    old = [*old[1:6], [{}, 1], []]  # no slot, and a pool distribution
    r = run("sample", *[write(tmp_path / n, old) for n in "ab"])
    assert r.returncode == 3
    assert "cardano-node 11" in r.stdout


def test_the_genesis_pool_deposits_are_known_in_epoch_0_only(tmp_path: Path) -> None:
    def pair(epoch: int, more: int, fees: int = 0) -> list[Path]:
        ours, theirs = state(), state()
        ours[1] = theirs[1] = epoch
        ours[4][1][1][1] += more
        ours[4][1][1][2] += fees
        return [write(tmp_path / "a", ours), write(tmp_path / "b", theirs)]

    r = run("sample", *pair(0, 1_000_000_000), "1000000000")
    assert r.returncode == 0
    assert [x.split("\t")[1] for x in r.stdout.splitlines() if x[:5] == "KNOWN"] == [
        "deposited",
        "whole-reply",
    ]
    for epoch, more, fees, amount in (
        (1, 1_000_000_000, 0, ["1000000000"]),  # after the boundary
        (0, 1_000_000_001, 0, ["1000000000"]),  # another amount
        (0, 1_000_000_000, 1, ["1000000000"]),  # and another field
        (0, 1_000_000_000, 0, []),  # not asked for
    ):
        assert run("sample", *pair(epoch, more, fees), *amount).returncode == 1
