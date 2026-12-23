#!/usr/bin/env bash
# Clippy findings as SARIF, for the Security tab. The same script converts the
# workspace and the canary crate the workflow uses to prove that a lint reaches
# the file (#1872).
#
# Usage: scripts/ci/clippy-sarif.sh <out.sarif> [extra cargo clippy args...]
set -euo pipefail

out=${1:?usage: clippy-sarif.sh <out.sarif> [cargo clippy args...]}
shift
cargo clippy --workspace --all-targets --message-format=json "$@" | clippy-sarif >"$out"
