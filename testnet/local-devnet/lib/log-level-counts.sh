# Shared log-level counting: what counts as an error or a warning in a node log.
#
# This is the tracked copy, for the devnet scripts; .claude/ is not in git, so a
# clean checkout cannot source the devnet-validate skill's copy. The skill's
# analyze-evidence.sh and generate-release-report.sh source theirs;
# test-expect-log-errors.sh fails when the two patterns differ. They exist so
# that no two tools disagree on an error/warn (#916: the report generator
# used a case-insensitive substring match, so `error=` fields on INFO lines
# inflated log_errors by thousands while the analyzer said NO ANOMALIES).
#
# Case-sensitive, anchored to the log-level token position so the lowercase
# substring `error=...` in benign WARN/INFO lines doesn't match.
# cardano-node 11.0.1+ uses new-tracer namespaces — match both legacy
# `TraceForgedInvalidBlock` and new `AddBlockValidation.InvalidBlock` /
# `Forge.Loop.ForgedInvalidBlock`.

LOG_ERROR_PATTERN=' ERROR | panicked|TraceForgedInvalidBlock|AddBlockValidation\.InvalidBlock|Forge\.Loop\.ForgedInvalidBlock'
LOG_WARN_PATTERN=' WARN | stale intersection'

# count_log_errors <logfile> — echoes the number of error-class lines.
count_log_errors() {
    grep -cE "$LOG_ERROR_PATTERN" "$1" || true
}

# count_log_warns <logfile> — echoes the number of warn-class lines.
count_log_warns() {
    grep -cE "$LOG_WARN_PATTERN" "$1" || true
}
