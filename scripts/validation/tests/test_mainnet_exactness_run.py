"""What `mainnet-exactness-run.sh` does with each exit code of the comparer.

Everything the script starts is a stub, so no node, chain or oracle is touched.

Run with:
    python3 -m pytest scripts/validation/tests/test_mainnet_exactness_run.py
"""

from __future__ import annotations

import os
import subprocess
from pathlib import Path

import pytest

RUNNER = Path(__file__).resolve().parents[1] / "mainnet-exactness-run.sh"


def run(tmp_path: Path, code: int, oracle: int = 0, dumps: bool = True, report: bool = True,
        **env) -> tuple[int, str, str]:
    scripts = tmp_path / "wt" / "scripts" / "validation"
    stubs = tmp_path / "bin"
    for d in (scripts, stubs, tmp_path / "out" / "cstreamer"):
        d.mkdir(parents=True)
    (tmp_path / "out" / "cstreamer" / "1299-1.json").write_text("an earlier run")
    (tmp_path / "out" / "report.json").write_text('{"exit_code": 0}')
    (scripts / "reduce-cstreamer-dumps.py").write_text("")
    (scripts / "diff-cstreamer-dumps.py").write_text(
        f"import sys\nopen({str(tmp_path / 'args')!r}, 'w').write(' '.join(sys.argv[1:]))\n"
        + (f"open({str(tmp_path / 'out' / 'report.json')!r}, 'w').write('new')\n" if report else "")
        + f"sys.exit({code})\n")
    write = f"echo '{{}}' > {tmp_path}/out/cstreamer/1300-1.json\n" if dumps else ""
    for name in ("caffeinate", "cstreamer", "pgrep", "stat", "shasum"):
        # `caffeinate` runs the oracle.
        (stubs / name).write_text(
            f"#!/bin/sh\n{write}exit {oracle}\n" if name == "caffeinate"
            else "#!/bin/sh\nexit 0\n")
        (stubs / name).chmod(0o755)
    if "CSTREAMER" in env:
        # `ls` finds the fallback build; a developer's machine may have one.
        (stubs / "ls").write_text("#!/bin/sh\nexit 0\n")
        (stubs / "ls").chmod(0o755)
    done = subprocess.run(
        ["bash", str(RUNNER)], capture_output=True, text=True, check=False, timeout=60,
        env={**os.environ, "PATH": f"{stubs}:{os.environ['PATH']}", "WT": str(tmp_path / "wt"),
             "DUGITE_ROOT": str(tmp_path), "OUT": str(tmp_path / "out"),
             "CSTREAMER": str(stubs / "cstreamer"), "SKIP_WAIT": "1", "SKIP_STOP": "1",
             "SKIP_CLONE": "1", "SKIP_DUGITE": "1", **env})
    args = tmp_path / "args"
    return done.returncode, done.stdout, args.read_text() if args.exists() else ""


@pytest.mark.parametrize("code,verdict", [
    (0, "PASS"), (1, "DIVERGENT"), (2, "UNMEASURED"), (3, "VACUOUS"), (4, "INCOMPLETE"),
    (5, "FAILED"), (120, "UNKNOWN"),
])
def test_each_comparer_code_has_its_own_verdict(tmp_path, code, verdict):
    rc, out, _ = run(tmp_path, code)
    assert rc == code, out
    last = out.strip().splitlines()[-1]
    assert f"diff exit={code}: {verdict}" in last
    assert ("PASS" in out) == (code == 0)


def test_a_shorter_range_is_passed_on(tmp_path):
    _, _, args = run(tmp_path, 0, FROM_EPOCH="208", TO_EPOCH="273")
    assert args.endswith("--from-epoch 208 --to-epoch 273")


def test_no_range_is_passed_by_default(tmp_path):
    _, _, args = run(tmp_path, 0)
    assert "-epoch" not in args


@pytest.mark.parametrize("how", [
    {"CSTREAMER": "/no/such/oracle"},
    {"oracle": 1}, {"oracle": 139}, {"dumps": False},
    {"SKIP_CLONE": "0"}, {"SKIP_DUGITE": "0"},
], ids=["no oracle binary", "oracle fails", "oracle crashes", "no oracle output",
        "clone fails", "dugite dump fails"])
def test_a_failure_of_the_run_itself_is_not_a_verdict(tmp_path, how):
    # The clone and dump scripts do not exist in the stub worktree, so those steps fail.
    rc, out, args = run(tmp_path, 0, **how)
    assert rc == 6, out
    assert "exit=6: FAILED" in out.strip().splitlines()[-1]
    assert "PASS" not in out and "DIVERGENT" not in out
    assert args == "", "the comparer ran"
    assert not (tmp_path / "out" / "report.json").exists()


@pytest.mark.parametrize("code", [0, 1, 2, 3, 4])
def test_a_verdict_without_a_report_is_a_failure(tmp_path, code):
    """Python exits 2 when it cannot open the comparer and 1 when it cannot parse it."""
    rc, out, _ = run(tmp_path, code, report=False)
    assert rc == 6, out
    assert "PASS" not in out


def test_the_dumps_of_an_earlier_oracle_run_are_moved_aside(tmp_path):
    rc, out, _ = run(tmp_path, 0)
    assert rc == 0, out
    assert [f.name for f in (tmp_path / "out" / "cstreamer").iterdir()] == ["1300-1.json"]
    (aside,) = (tmp_path / "out").glob("cstreamer.pre-*")
    assert (aside / "1299-1.json").read_text() == "an earlier run"


def test_a_run_that_fails_before_the_oracle_keeps_its_earlier_dumps(tmp_path):
    rc, out, _ = run(tmp_path, 0, SKIP_DUGITE="0")
    assert rc == 6, out
    assert (tmp_path / "out" / "cstreamer" / "1299-1.json").exists()
