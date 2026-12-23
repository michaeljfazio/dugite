"""The verdict of n2c-compat-test.sh, with a stand-in for cardano-cli."""

from __future__ import annotations

import os
import socket
import subprocess
import tempfile
from collections.abc import Iterator
from pathlib import Path

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / "n2c-compat-test.sh"

# Replies `{}` to every query. A query named in $EMPTY gets an empty reply with exit
# code 0, from the nodes whose socket is named in $EMPTY_FROM.
FAKE_CLI = """#!/usr/bin/env bash
if [ "$1" = --version ]; then echo "cardano-cli 0"; exit 0; fi
node=$(basename "$CARDANO_NODE_SOCKET_PATH")
if [[ -n "$EMPTY" && " $* " == *" $EMPTY "* && " $EMPTY_FROM " == *" $node "* ]]; then
    echo; exit 0
fi
echo '{}'
"""


@pytest.fixture
def work() -> Iterator[Path]:
    # A short path: that of a Unix socket has a limit of about 100 characters.
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
        yield Path(tmp)


def run(work: Path, *args: str, **env: str) -> tuple[int, str]:
    cli = work / "cardano-cli"
    cli.write_text(FAKE_CLI)
    cli.chmod(0o755)
    sockets = [socket.socket(socket.AF_UNIX) for _ in range(2)]
    try:
        for s, name in zip(sockets, ("dugite", "haskell")):
            s.bind(str(work / name))
        result = subprocess.run(
            [
                "bash",
                str(SCRIPT),
                "--dugite-socket",
                work / "dugite",
                "--haskell-socket",
                work / "haskell",
                "--out-dir",
                work / "out",
                *args,
            ],
            capture_output=True,
            text=True,
            env={
                "PATH": os.environ["PATH"],
                "CARDANO_CLI_BIN": str(cli),
                "EMPTY": "",
                "EMPTY_FROM": "",
                **env,
            },
        )
    finally:
        for s in sockets:
            s.close()
    return result.returncode, result.stdout.splitlines()[-1]


def test_the_last_line_counts_the_skipped_queries(work: Path) -> None:
    code, last = run(work, "--skip", "tip")
    assert code == 0, last
    # tip, and the queries whose parameters are not given.
    assert "RESULT: PASS: 19 passed, 0 failed, 8 of 27 skipped" in last


def test_require_all_turns_a_skip_into_a_failure(work: Path) -> None:
    code, last = run(work, "--require-all")
    assert code == 1, last
    assert "RESULT: FAIL:" in last and "7 of 27 skipped" in last


@pytest.mark.parametrize("nodes", ["dugite haskell", "dugite", "haskell"])
def test_an_empty_reply_fails(work: Path, nodes: str) -> None:
    code, last = run(
        work, "--only", "gov-drep-state", EMPTY="drep-state", EMPTY_FROM=nodes
    )
    assert code == 1, last
    assert "0 passed, 1 failed" in last


def test_a_run_that_compares_nothing_fails(work: Path) -> None:
    code, last = run(work, "--only", "no-such-query")
    assert code == 1, last
    assert "nothing was compared" in last
