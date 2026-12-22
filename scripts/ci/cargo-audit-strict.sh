#!/usr/bin/env bash
# cargo audit of one lockfile, closing what `--deny warnings` leaves open in
# cargo-audit 0.23.0 (#1872):
#   - a failed crates.io index update or lookup only warns, so the yanked
#     check is skipped and the exit code is still 0;
#   - `--deny warnings` covers unmaintained, unsound and yanked, not `notice`.
# Ignored advisory IDs (.cargo/audit.toml) apply to both runs.
#
# Usage: scripts/ci/cargo-audit-strict.sh <Cargo.lock>
set -euo pipefail

lock=${1:?usage: cargo-audit-strict.sh <Cargo.lock>}
log=$(mktemp)
trap 'rm -f "$log"' EXIT

rc=0
cargo audit --deny warnings -f "$lock" 2>&1 | tee "$log" || rc=$?
if grep -Eq "couldn't (update|open) crates\.io index|couldn't check if the package is yanked" "$log"; then
    echo "::error::the yanked-crate check did not run for $lock" >&2
    exit 1
fi
[ "$rc" -eq 0 ] || exit "$rc"

# `--no-fetch`: the advisory database was fetched by the run above.
report=$(cargo audit --no-fetch --json -f "$lock")
# Fails on a report without the expected shape, rather than reading it as clean.
jq -e '.warnings | type == "object"' >/dev/null <<<"$report" || {
    echo "::error::unreadable cargo audit report for $lock" >&2
    exit 1
}
notices=$(jq -r '.warnings.notice // [] | .[] | "\(.advisory.id) \(.package.name) \(.package.version)"' <<<"$report")
if [ -n "$notices" ]; then
    printf '::error::notice advisories in %s:\n%s\n' "$lock" "$notices" >&2
    exit 1
fi
