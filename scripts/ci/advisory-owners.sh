#!/usr/bin/env bash
# Every advisory ignored in .cargo/audit.toml names an owner issue, and that
# issue is still open (#1872).
#
# Usage: scripts/ci/advisory-owners.sh [--offline] [audit.toml]
#
# `--offline` checks the file only. Without it, each owner issue is read with
# `gh`. An answer that the issue is closed, missing or a pull request fails. No
# answer (GitHub unreachable, rate limit, no token) only warns, so that a check
# that runs on a pull request never depends on GitHub being reachable. With
# ADVISORY_OWNERS_REQUIRE_ANSWER=1 (the weekly run) no answer fails too.
set -euo pipefail

offline=0
if [ "${1:-}" = --offline ]; then
    offline=1
    shift
fi
file=${1:-.cargo/audit.toml}
repo=michaeljfazio/dugite

# Prints "<advisory> <issue number>" per ignored entry. The list is read line by
# line, so any line this cannot read is an error, never an entry skipped.
entries=$(awk -v url="https://github.com/$repo/issues/" '
    function die(msg) { print "::error::" FILENAME ":" FNR ": " msg > "/dev/stderr"; bad = 1; exit 1 }
    !inside && /ignore["\047]?[ \t]*=/ {
        if (seen++) die("a second ignore list")
        if ($0 == "ignore = []") next
        if ($0 != "ignore = [") die("write the list as `ignore = [`, one entry per line")
        inside = 1
        owner = ""
        next
    }
    !inside { next }
    /^\]$/ { inside = 0; next }
    /^[ \t]*$/ { owner = ""; next }
    /^[ \t]*#/ {
        line = $0
        sub(/^[ \t]*# Owner: /, "", line)
        if (line != $0 && index(line, url) == 1) {
            line = substr(line, length(url) + 1)
            if (match(line, /^[0-9]+/)) owner = substr(line, 1, RLENGTH)
        }
        next
    }
    /^[ \t]*"(RUSTSEC-[0-9][0-9][0-9][0-9]-[0-9]+|GHSA-[0-9a-z-]+|CVE-[0-9]+-[0-9]+)",[ \t]*$/ {
        split($0, part, "\"")
        if (owner == "") die(part[2] " has no `# Owner: " url "<n>` comment above it")
        print part[2], owner
        owner = ""
        next
    }
    { die("unrecognised line in the ignore list") }
    END {
        if (bad) exit 1
        if (!seen) die("no ignore list found")
        if (inside) die("the ignore list is not closed")
    }
' "$file")

[ "$offline" -eq 0 ] || exit 0
[ -n "$entries" ] || exit 0

failed=0
err=$(mktemp)
trap 'rm -f "$err"' EXIT
for issue in $(printf '%s\n' "$entries" | awk '{ print $2 }' | sort -un); do
    ids=$(printf '%s\n' "$entries" | awk -v i="$issue" '$2 == i { printf "%s ", $1 }')
    if answer=$(gh api "repos/$repo/issues/$issue" \
        --jq '.state + (if .pull_request then " pull-request" else " issue" end)' 2>"$err"); then
        :
    elif grep -qE 'HTTP (404|410)' "$err"; then
        answer=missing
    else
        answer=
    fi
    case "$answer" in
    "open issue") echo "#$issue is open: $ids" ;;
    "closed issue" | "open pull-request" | "closed pull-request" | missing)
        echo "::error::${ids}ignored for #$issue, which is $answer; name an open issue or remove the entry"
        failed=1
        ;;
    *)
        if [ "${ADVISORY_OWNERS_REQUIRE_ANSWER:-0}" = 1 ]; then
            echo "::error::could not read #$issue (owner of ${ids% }): $(head -n 1 "$err")"
            failed=1
        else
            echo "::warning::not checked: could not read #$issue (owner of ${ids% }): $(head -n 1 "$err")"
        fi
        ;;
    esac
done
exit "$failed"
