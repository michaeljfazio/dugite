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
