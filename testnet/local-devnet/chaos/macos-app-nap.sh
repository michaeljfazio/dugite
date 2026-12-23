#!/usr/bin/env bash
# chaos/macos-app-nap.sh — verify that the harness wraps dugite-node in
# `caffeinate -dimsu` on macOS to prevent App Nap.
#
# Memory: project_macos_appnap_freeze_2026_05_08.md — 16.5-min freeze covered
# a leader slot. This test:
#   1. Verifies caffeinate is present and fails fast if not (on macOS)
#   2. Verifies the running dugite-bp is held awake by a caffeinate; without one
#      the scenario fails
#   3. On non-macOS, records a SKIP with a note
set -euo pipefail

SCENARIO="macos-app-nap"
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib.sh"

if [ "$CHAOS_OS" != "Darwin" ]; then
    chaos_record "$SCENARIO" "skip" "0" "SKIP" "not-macos (os=$CHAOS_OS)"
    log_info "$SCENARIO: SKIP — not macOS"
    exit 0
fi

# Check 1: caffeinate binary must exist
if ! command -v caffeinate >/dev/null 2>&1; then
    chaos_record "$SCENARIO" "caffeinate-check" "0" "FAIL" "caffeinate-not-found"
    log_error "$SCENARIO: FAIL — caffeinate not found; install via Xcode CLI tools"
    exit 1
fi

# Check 2: verify the running dugite-bp process is under caffeinate
BP_PID=$(cat "$LD_STATE/dugite-bp.pid" 2>/dev/null || echo "")
if [ -z "$BP_PID" ] || ! kill -0 "$BP_PID" 2>/dev/null; then
    chaos_record "$SCENARIO" "caffeinate-check" "0" "SKIP" "dugite-bp-not-running"
    exit 0
fi

if held_by_caffeinate "$BP_PID" "$(ps -axo pid=,ppid=,command=)"; then
    chaos_record "$SCENARIO" "caffeinate-check" "0" "PASS" "dugite-bp-running-under-caffeinate pid=$BP_PID"
    log_info "$SCENARIO: PASS — dugite-bp PID $BP_PID is running under caffeinate"
else
    chaos_record "$SCENARIO" "caffeinate-check" "0" "FAIL" "dugite-bp-runs-without-caffeinate pid=$BP_PID"
    log_error "$SCENARIO: FAIL — no caffeinate keeps the machine awake for dugite-bp PID $BP_PID"
    exit 1
fi
