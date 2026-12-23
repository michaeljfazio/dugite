#!/usr/bin/env bash
# Self-test + RED proofs for lib/expect-log-errors.sh (#1041).
#
# Pins, in order:
#   1. expect_log_errors finds a declared fault diagnostic after the mark.
#   2. RED: expect_log_errors for a pattern that never fired FAILS.
#   3. assert_no_other_errors passes when every error-class line in the window
#      is allowlisted.
#   4. RED: a seeded un-allowlisted ERROR line makes assert_no_other_errors FAIL.
#   5. Marks bound the window: a pre-mark error is invisible to both assertions.
#   6. Agreement (#916 shape): the lib classifies exactly the lines
#      count_log_errors counts — same fixture, same number, by construction
#      from the shared LOG_ERROR_PATTERN, pinned here so a fork of the pattern
#      fails this test.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
. "$SCRIPT_DIR/expect-log-errors.sh"

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

LOG="$TMP/dugite-bp.log"
ALLOW="$TMP/allow.errors"

FAIL=0
check() { # check <label> <got> <want>
    if [ "$2" != "$3" ]; then echo "FAIL: $1 — got $2, want $3"; FAIL=1; else echo "ok:   $1"; fi
}

# Pre-mark content: one real ERROR that must be OUTSIDE every window below.
cat > "$LOG" <<'EOF'
2026-01-01T00:00:00Z ERROR dugite_node: pre-mark error that no assertion may see
2026-01-01T00:00:01Z INFO dugite_node: boot complete error_count=0
EOF
MARK=$(log_mark "$LOG")
check "log_mark counts existing lines" "$MARK" "2"
check "log_mark of absent file is 0" "$(log_mark "$TMP/nope.log")" "0"

# Post-mark content: the declared fault diagnostic + an allowlisted teardown
# error + INFO decoys carrying the substring "error" (must not count, #916).
cat >> "$LOG" <<'EOF'
2026-01-01T00:10:00Z INFO dugite_node: forge loop tick error=none
2026-01-01T00:10:01Z ERROR dugite_consensus::forge: KES period exhausted, cannot evolve key
2026-01-01T00:10:02Z ERROR dugite_network: connection reset by peer during teardown
2026-01-01T00:10:03Z INFO dugite_node: peer mentioned an error in passing
EOF

# 1. Declared diagnostic is found.
if expect_log_errors "$LOG" "$MARK" 'KES period exhausted'; then
    echo "ok:   expect_log_errors finds the declared diagnostic"
else
    echo "FAIL: expect_log_errors missed a present pattern"; FAIL=1
fi

# 2. RED: a pattern that never fired must FAIL.
if expect_log_errors "$LOG" "$MARK" 'pattern that never fired' 2>/dev/null; then
    echo "FAIL: expect_log_errors passed for an absent pattern"; FAIL=1
else
    echo "ok:   RED — absent pattern fails expect_log_errors"
fi

# 2b. The same two answers with much log after the match, as in a real round: the
#     rounds run under pipefail, and a reader that leaves at the first match must
#     not turn "found" into "not found".
LONG="$TMP/long.log"
{ cat "$LOG"; awk 'BEGIN { for (i = 0; i < 20000; i++) print "2026-01-01T00:11:00Z INFO dugite_node: line " i }'; } > "$LONG"
if expect_log_errors "$LONG" "$MARK" 'KES period exhausted'; then
    echo "ok:   the diagnostic is found with 20000 lines after it"
else
    echo "FAIL: expect_log_errors missed a pattern that much log follows"; FAIL=1
fi
if expect_log_errors "$LONG" "$MARK" 'pattern that never fired' 2>/dev/null; then
    echo "FAIL: expect_log_errors passed for an absent pattern in a long log"; FAIL=1
else
    echo "ok:   RED — an absent pattern fails in a long log too"
fi

# 3. Fully-allowlisted window passes.
cat > "$ALLOW" <<'EOF'
# teardown noise expected while the peer is being killed
reset by peer
# the fault this round injects on purpose
KES period exhausted
EOF
if assert_no_other_errors "$LOG" "$MARK" "$ALLOW"; then
    echo "ok:   assert_no_other_errors passes on a fully-allowlisted window"
else
    echo "FAIL: allowlisted window was rejected"; FAIL=1
fi

# 4. RED: seed an un-allowlisted ERROR → must FAIL.
echo '2026-01-01T00:20:00Z ERROR dugite_ledger: seeded bogus error for the RED proof' >> "$LOG"
if assert_no_other_errors "$LOG" "$MARK" "$ALLOW" 2>/dev/null; then
    echo "FAIL: seeded un-allowlisted ERROR was not detected"; FAIL=1
else
    echo "ok:   RED — seeded un-allowlisted ERROR fails assert_no_other_errors"
fi

# 5. The pre-mark ERROR is invisible: an empty allowlist over a mark taken NOW
#    (end of file) sees nothing, even though the file contains two un-allowlisted
#    ERRORs before it.
: > "$ALLOW.empty"
if assert_no_other_errors "$LOG" "$(log_mark "$LOG")" "$ALLOW.empty"; then
    echo "ok:   marks bound the window (pre-mark errors invisible)"
else
    echo "FAIL: pre-mark error leaked into a later window"; FAIL=1
fi

# 6. Agreement with the shared counter: with mark=0 the lib's window is the
#    whole file, so its error-class line count must equal count_log_errors.
LIB_COUNT=$(tail -n +1 "$LOG" | grep -cE "$LOG_ERROR_PATTERN" || true)
check "lib window count == count_log_errors" "$LIB_COUNT" "$(count_log_errors "$LOG")"

# 7. Loud failure on a missing allowlist path (fail, not fail-open).
if assert_no_other_errors "$LOG" 0 "$TMP/typo.errors" 2>/dev/null; then
    echo "FAIL: missing allowlist file passed silently"; FAIL=1
else
    echo "ok:   missing allowlist path fails loudly"
fi

# 8. Every file the devnet scripts source is in git: a clean checkout has nothing
#    else (.claude/ is ignored, and two rounds died at their first line there).
#    A source statement is one at the start of a line or after ; && || then else
#    do or {. It is resolved by the part after its last variable or $(...),
#    against the directories the scripts use as bases; and no variable it uses,
#    as assigned in the same file, may lead under .claude/.
LD_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
cat > "$TMP/sources.py" <<'PY'
import os, re, subprocess, sys
ld = sys.argv[1]
git = subprocess.run(['git', '-C', ld, 'ls-files', '--full-name', ':/'], capture_output=True, text=True, check=True)
top = subprocess.run(['git', '-C', ld, 'rev-parse', '--show-toplevel'], capture_output=True, text=True, check=True).stdout.strip()
tracked = {os.path.join(top, p) for p in git.stdout.splitlines()}
START = re.compile(r'(?:^|;|&&|\|\||\bthen\b|\belse\b|\bdo\b|\{)\s*(?:\.|source)\s+')
VAR = re.compile(r'\$\{?([A-Za-z_][A-Za-z0-9_]*)')

def word(text):
    """The shell word at the start of text: quotes and $( ) may hold spaces."""
    out, quote, depth = '', [False], 0
    i = 0
    while i < len(text):
        c = text[i]
        if text.startswith('$(', i):
            depth += 1; quote.append(False); out += '$('; i += 2; continue
        if c == '"':
            quote[-1] = not quote[-1]
        elif c == ')' and depth and not quote[-1]:
            depth -= 1; quote.pop()
        elif not quote[-1] and not depth and c in ' \t;&|)':
            break
        out += c; i += 1
    return out.replace('"', '').replace("'", '')

def assigned(name, lines):
    pat = re.compile(r'(?:^|[;&|{]|\b(?:then|do|local|export|readonly)\s)\s*%s=(.*)' % name)
    return [word(m.group(1)) for l in lines for m in [pat.search(l)] if m]

def claude(text, lines, seen):
    if '.claude' in text:
        return True
    return any(claude(v, lines, seen | {n}) for n in VAR.findall(text) if n not in seen
               for v in assigned(n, lines))

count = 0
for script in sys.argv[2:]:
    lines = [l for l in open(script, encoding='utf-8').read().splitlines() if not l.lstrip().startswith('#')]
    here = os.path.dirname(script)
    for line in lines:
        for m in START.finditer(line):
            arg = word(line[m.end():])
            if not ('/' in arg or '$' in arg or arg.endswith('.sh')):
                continue  # a jq or find operand, not a file
            count += 1
            if arg.startswith('$TMP/'):
                continue  # written by a self-test itself
            if claude(arg, lines, set()):
                print('%s: under .claude/: %s' % (script, line.strip()))
                continue
            whole = re.fullmatch(r'\$\{?(\w+)\}?', arg)
            if whole and assigned(whole.group(1), lines):
                arg = assigned(whole.group(1), lines)[-1]
            tail = re.sub(r'.*(\)|\$\{?\w+\}?)/', '', arg)
            bases = [here, here + '/..', ld, ld + '/tx-zoo', ld + '/tx-zoo/lib']
            if not any(os.path.normpath(os.path.join(b, tail)) in tracked for b in bases):
                print('%s: not in git: %s' % (script, line.strip()))
print('count %d' % count)
PY
SCRIPTS=()
while IFS= read -r f; do SCRIPTS+=("$LD_DIR/$f"); done < <(git -C "$LD_DIR" ls-files -- '*.sh')
# The reader takes its paths from git, which names the real directory.
LD_REAL="$(cd "$LD_DIR" && pwd -P)"
REPORT=$(python3 -I "$TMP/sources.py" "$LD_REAL" "${SCRIPTS[@]}")
SOURCES=$(printf '%s\n' "$REPORT" | sed -n 's/^count //p')
BAD=$(printf '%s\n' "$REPORT" | grep -v '^count ' || true)
check "source statements were found to check" "$([ "${SOURCES:-0}" -gt 100 ] && echo yes || echo "${SOURCES:-none}")" "yes"
if [ -z "$BAD" ]; then
    echo "ok:   all $SOURCES source statements of ${#SCRIPTS[@]} devnet scripts name tracked files"
else
    echo "FAIL: sourced files that git does not have:"; printf '%s\n' "$BAD"; FAIL=1
fi

# RED: each form of a source git cannot satisfy is reported, one line each.
D_=. # keeps the probe's statements out of this file's own scan
{
    printf '%s "$SCRIPT_DIR/../../../.claude/skills/x.sh"\n' "$D_"
    printf 'source "$SCRIPT_DIR/no-such-file.sh"\n'
    printf '%s "$SOMEWHERE"\n' "$D_"
    printf 'SKILL_DIR="$ROOT/.claude/skills"\n%s "$SKILL_DIR/lib/log-level-counts.sh"\n' "$D_"
    printf 'A="$ROOT/.claude"\nB="${A}/skills"\n%s "$B/common.sh"\n' "$D_"
    printf '[ -f x ] && %s "$SCRIPT_DIR/no-such-1.sh"\n' "$D_"
    printf 'if true; then %s "$SCRIPT_DIR/no-such-2.sh"; fi\n' "$D_"
} > "$TMP/probe.sh"
check "RED — seven unsatisfiable source statements are reported" \
    "$(python3 -I "$TMP/sources.py" "$LD_REAL" "$TMP/probe.sh" | grep -vc '^count ')" "7"
# 9. The skill's copy of the patterns (not in git) agrees, where there is one.
SKILL_COPY="$LD_DIR/../../.claude/skills/devnet-validate/scripts/lib/log-level-counts.sh"
if [ -f "$SKILL_COPY" ]; then
    check "the skill's error and warn patterns agree" \
        "$(grep -E '^LOG_(ERROR|WARN)_PATTERN=' "$SKILL_COPY")" \
        "$(grep -E '^LOG_(ERROR|WARN)_PATTERN=' "$SCRIPT_DIR/log-level-counts.sh")"
else
    echo "note: no devnet-validate skill here; its patterns were not compared"
fi

[ "$FAIL" -eq 0 ] && echo "PASS: expect-log-errors contract holds" || echo "FAILURES present"
exit "$FAIL"
