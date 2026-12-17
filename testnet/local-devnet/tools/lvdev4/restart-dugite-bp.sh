#!/usr/bin/env bash
# Substitute for the operator-local restart-dugite-bp.sh that two-forger-round.sh / kes-round.sh call at
# ../../.claude/skills/devnet-validate/scripts/restart-dugite-bp.sh (that path is gitignored, so it is not in the repo).
# Restarts ONLY dugite-bp through node.sh: same flags as run.sh, logs appended, running-binary sha256 checked.
# Needs LV_SCRATCH / LV_NOTES (see README).
exec bash "$(dirname "${BASH_SOURCE[0]}")/node.sh" start dugite-bp "${1:-two-forger-round restart}"
