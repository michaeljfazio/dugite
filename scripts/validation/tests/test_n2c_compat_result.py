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

# Replies $REPLY to every query. A query named in $EMPTY gets an empty reply with exit
# code 0, from the nodes whose socket is named in $EMPTY_FROM.
FAKE_CLI = """#!/usr/bin/env bash
if [ "$1" = --version ]; then echo "cardano-cli 0"; exit 0; fi
node=$(basename "$CARDANO_NODE_SOCKET_PATH")
if [[ -n "$EMPTY" && " $* " == *" $EMPTY "* && " $EMPTY_FROM " == *" $node "* ]]; then
    echo; exit 0
fi
echo "$REPLY"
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
            (work / name).unlink(missing_ok=True)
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
                "REPLY": '{"a": 1}',
                "EMPTY": "",
                "EMPTY_FROM": "",
                **env,
            },
        )
    finally:
        for s in sockets:
            s.close()
    # An error before the first query is on stderr only.
    return result.returncode, (result.stderr + result.stdout).splitlines()[-1]


def test_the_last_line_counts_the_skipped_queries(work: Path) -> None:
    code, last = run(work, "--skip", "tip")
    assert code == 0, last
    # tip, and the queries whose parameters are not given.
    assert "RESULT: PASS: 19 passed (0 of them with an empty result), 0 failed, 8 of 27 skipped" in last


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
    assert "0 passed (0 of them with an empty result), 1 failed" in last


def test_a_run_that_compares_nothing_fails(work: Path) -> None:
    code, last = run(work, "--only", "no-such-query")
    assert code == 1, last
    assert "nothing was compared" in last


# What each query needs besides the sockets, so that none is skipped.
EVERY_PARAMETER = {
    name: "x"
    for name in (
        "STAKE_ADDR",
        "TX_IN",
        "ADDRESS",
        "OPCERT",
        "VRF_SKEY",
        "POOL_VRF_VKEY",
        "GENESIS_FILE",
    )
}


def test_require_all_passes_when_every_query_compares_something(work: Path) -> None:
    code, last = run(work, "--require-all", **EVERY_PARAMETER)
    assert code == 0, last
    assert "27 passed (0 of them" in last


@pytest.mark.parametrize("reply", ["{}", "[]", "null"])
def test_a_result_without_content_is_counted(work: Path, reply: str) -> None:
    code, last = run(work, REPLY=reply, **EVERY_PARAMETER)
    assert code == 0, last
    assert "27 passed (27 of them with an empty result), 0 failed" in last

    code, last = run(work, "--require-all", REPLY=reply, **EVERY_PARAMETER)
    assert code == 1, last
    assert "allows no empty result" in last


def test_the_preview_pool_is_asked_for_on_preview_only(work: Path) -> None:
    _, preview = run(work)
    assert "7 of 27 skipped" in preview
    _, devnet = run(work, "--network-magic", "42")
    assert "10 of 27 skipped" in devnet
    _, with_pool = run(work, "--network-magic", "42", "--pool-id", "00" * 28)
    assert "7 of 27 skipped" in with_pool


def test_a_copy_that_cannot_be_written_is_no_match(work: Path) -> None:
    # A directory in the place of the copy: jq and sed both fail to write there.
    (work / "out/diffs/tip.dugite.norm").mkdir(parents=True)
    (work / "out/diffs/tip.haskell.norm").mkdir()
    code, last = run(work, "--only", "tip")
    assert code == 1, last
    assert "0 passed" in last and "1 failed" in last


def test_one_socket_under_two_names_is_refused(work: Path) -> None:
    (work / "other").symlink_to(work / "haskell")
    code, last = run(work, "--dugite-socket", str(work / "other"))
    assert code == 2, last
    assert "both sockets are the same" in last
