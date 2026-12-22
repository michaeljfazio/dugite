#!/usr/bin/env bash
# The workspace is lint-clean, so its SARIF normally holds no results, which is
# also what a broken pipeline produces. Run the same conversion on a throwaway
# crate with one known lint and require that the lint arrives (#1872).
#
# Usage: scripts/ci/clippy-sarif-canary.sh <empty work dir>
set -euo pipefail

dir=${1:?usage: clippy-sarif-canary.sh <work dir>}
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$dir/src"
printf '[package]\nname = "clippy-canary"\nversion = "0.0.0"\nedition = "2021"\n\n[workspace]\n' >"$dir/Cargo.toml"
printf 'fn main() {\n    let v: Vec<u8> = Vec::new();\n    if v.len() == 0 {}\n}\n' >"$dir/src/main.rs"

"$here/clippy-sarif.sh" "$dir/canary.sarif" \
    --manifest-path "$dir/Cargo.toml" --target-dir "$dir/target"

jq -e '[.runs[].results[] | select(.ruleId == "clippy::len_zero")] | length > 0' \
    "$dir/canary.sarif" >/dev/null || {
    echo "::error::the canary lint clippy::len_zero is not in the SARIF output" >&2
    cat "$dir/canary.sarif" >&2
    exit 1
}
echo "canary: clippy::len_zero reached the SARIF output"
