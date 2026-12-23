# shellcheck shell=bash
# Verdicts of the chaos scenarios that need no node (chaos/*.sh, test-chaos-checks.sh).

# held_by_caffeinate <pid> <process table> succeeds when a caffeinate keeps the machine
# awake for process <pid>. The table is the output of `ps -axo pid=,ppid=,command=`.
#
# `caffeinate <command>` forks, and it is the PARENT that becomes the command: the
# caffeinate process is the command's child, so looking among a node's ancestors never
# finds it. `caffeinate -w <pid>` is a process of its own and names the pid.
held_by_caffeinate() {
    awk -v pid="$1" '
        $3 !~ /^(.*\/)?caffeinate$/ { next }
        $2 == pid { found = 1 }
        {
            for (i = 4; i < NF && $i ~ /^-/; i++)
                if ($i ~ /^-[a-z]*w$/ && $(i + 1) == pid) found = 1
        }
        END { exit !found }
    ' <<<"$2"
}

# tip_advanced <block before the kill> <first block after the restart> <block now>
# succeeds when the node has a block it did not have before the kill and did not read
# back from its disk either: one forged or fetched after the restart. A block number that
# could not be read is no advance.
tip_advanced() {
    local n
    for n in "$1" "$2" "$3"; do
        [[ "$n" =~ ^[0-9]+$ ]] || return 1
    done
    [ "$3" -gt "$1" ] && [ "$3" -gt "$2" ]
}
