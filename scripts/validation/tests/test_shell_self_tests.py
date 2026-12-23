"""Run the shell self-tests that need neither a node nor cardano-cli."""

from __future__ import annotations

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
