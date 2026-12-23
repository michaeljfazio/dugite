# shellcheck shell=bash
# The verdict of the fork-depth round (fork-depth-round.sh).
#
# A node that holds N blocks above the common block is offered a longer chain.
# N <= k: it switches, rolling back exactly N. N > k: it keeps its own chain and
# refuses the peer (ouroboros-consensus: a fork deeper than k is never adopted).

# fork_depth_verdict <depth> <k> <tip> <rolled-back> <refusals>
#   tip          "switched" (the follower is on the longer chain), "held" (still
#                on the tip it had before the join) or anything else
#   rolled-back  blocks the follower's log says it rolled back since the join
#                (dugite: rollback_count; cardano-node: from SwitchedToAFork),
#                empty if it has no such line, "-" where none is expected
#   refusals     too-deep refusals since the join
# Prints one line, returns 0 (pass), 1 (fail) or 3 (nothing measured).
fork_depth_verdict() {
    local depth="$1" k="$2" tip="$3" rolled="$4" refusals="$5"
    if [ "$depth" -le "$k" ]; then
        if [ "$tip" != switched ]; then
            echo "FAIL: depth $depth <= k=$k, but the follower did not switch (tip $tip, $refusals too-deep refusals)"
            return 1
        fi
        if [ -z "$rolled" ]; then
            echo "INCONCLUSIVE: the follower switched, but its log has no line that says how far it rolled back"
            return 3
        fi
        if [ "$rolled" != - ] && [ "$rolled" != "$depth" ]; then
            echo "FAIL: the follower rolled back '$rolled' blocks where the constructed depth is $depth"
            return 1
        fi
        echo "PASS: the follower switched at depth $depth <= k=$k"
        return 0
    fi
    if [ "$tip" != held ]; then
        echo "FAIL: depth $depth > k=$k, but the follower left its chain (tip $tip)"
        return 1
    fi
    if [ "$refusals" -lt 1 ]; then
        echo "INCONCLUSIVE: the follower kept its chain, but logged no too-deep refusal: it may never have seen the longer chain"
        return 3
    fi
    echo "PASS: the follower refused depth $depth > k=$k and kept its chain"
}
