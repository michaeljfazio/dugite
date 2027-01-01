"""Run the shell self-tests that need neither a node nor cardano-cli."""

from __future__ import annotations

import re
import subprocess
from pathlib import Path

REPO = Path(__file__).resolve().parents[3]


def test_rewards_round_checks() -> None:
    script = REPO / "testnet/local-devnet/lib/test-rewards-checks.sh"
    result = subprocess.run(["bash", str(script)], capture_output=True, text=True)
    assert result.returncode == 0, result.stdout + result.stderr
    assert result.stdout.count("ok:") == 25


def run_self_test(name: str) -> str:
    script = REPO / "testnet/local-devnet/lib" / name
    result = subprocess.run(["bash", str(script)], capture_output=True, text=True)
    assert result.returncode == 0, result.stdout + result.stderr
    return result.stdout


def test_genesis_gsm_check() -> None:
    assert run_self_test("test-gsm-check.sh").count("ALL PASS") == 1


def test_genesis_oracle_pin() -> None:
    assert run_self_test("test-oracle-pin.sh").count("ALL PASS") == 1


def test_tip_parity_rule() -> None:
    assert run_self_test("test-tip-parity.sh").count("ALL PASS") == 1


def test_chaos_verdicts() -> None:
    assert run_self_test("test-chaos-checks.sh").count("ALL PASS") == 1


def test_fork_depth_verdict() -> None:
    assert run_self_test("test-fork-depth.sh").count("ALL PASS") == 1


def test_tx_load_verdict() -> None:
    assert run_self_test("test-tx-load.sh").count("ALL PASS") == 1


def test_expect_log_errors_and_sourced_files() -> None:
    assert run_self_test("test-expect-log-errors.sh").count("PASS: expect-log-errors") == 1


def test_simultaneous_open_verdict() -> None:
    assert run_self_test("test-simultaneous-open.sh").count("ALL PASS") == 1


def test_gsm_alone_verdict() -> None:
    assert run_self_test("test-gsm-alone.sh").count("ALL PASS") == 1


def test_kes_window() -> None:
    assert run_self_test("test-kes-window.sh").count("ALL PASS") == 1


def test_zoo_refusals() -> None:
    assert run_self_test("test-zoo-refusal.sh").count("ALL PASS") == 1


def test_zoo_rows() -> None:
    assert run_self_test("test-zoo-rows.sh").count("ALL PASS") == 1


# A pipe into `grep -q`. grep -q leaves at the first match; a producer with more to
# write dies of the closed pipe, and under pipefail, which lib/common.sh sets, the
# pipeline then says "not found". A check that something must NOT appear goes green.
PIPE_INTO_GREP_Q = re.compile(
    r"(?<!\|)\|&?\s*(?:\\\n\s*)?(?:command\s+)?[ef]?grep\s+(?:-\S+\s+)*(?:-[a-zA-Z]*q|--quiet|--silent)"
)


def pipes_into_grep_q(text: str) -> list[str]:
    code = "\n".join(
        "" if line.lstrip().startswith("#") else line for line in text.split("\n")
    )
    return [
        f"{code.count(chr(10), 0, m.start()) + 1}: {code[m.start() :].splitlines()[0]}"
        for m in PIPE_INTO_GREP_Q.finditer(code)
    ]


def test_no_devnet_script_pipes_into_grep_q() -> None:
    for old in (
        'tail "$l" | grep -qE "$p"',
        "awk 1 f |\\\n  grep -i -q x",
        "a | grep --quiet x",
    ):
        assert len(pipes_into_grep_q(old)) == 1, old
    for good in (
        'grep -qE "$p" <(tail "$l")',
        "[ a ] || grep -q x f",
        "# a | grep -q x",
        "a | grep -c x",
    ):
        assert pipes_into_grep_q(good) == [], good
    listed = subprocess.run(
        ["git", "-C", str(REPO), "ls-files", "--", "testnet/local-devnet/*.sh"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.split()
    assert len(listed) > 100
    found = [
        f"{f}:{hit}"
        for f in listed
        for hit in pipes_into_grep_q((REPO / f).read_text())
    ]
    assert found == []


def test_a_panic_followed_by_much_log_is_seen(tmp_path: Path) -> None:
    lib = REPO / "testnet/local-devnet/protocols/lib.sh"
    quiet = "".join(
        f"2026-01-01T00:00:01Z INFO dugite_node: line {i}\n" for i in range(20000)
    )
    for text, verdict in (
        (quiet, "none"),
        ("thread 'main' panicked at x\n" + quiet, "seen"),
    ):
        log = tmp_path / "relay.log"
        log.write_text(text)
        script = f'. "{lib}"; ADV_LOG="{log}"; adv_check_no_panic 0 && echo none || echo seen'
        result = subprocess.run(["bash", "-c", script], capture_output=True, text=True)
        assert result.stdout.split() == [verdict], result.stdout + result.stderr
