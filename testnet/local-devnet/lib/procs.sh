# shellcheck shell=bash
# Finding this devnet's own node processes. Another worktree can run a devnet
# at the same time, with the same node names.

# devnet_node_pids <name> prints the pids of the `dugite-node run` processes of
# the devnet in $LD_ROOT whose command line names <name> (dugite-bp,
# dugite-relay.config.json, ...). Exit 1 when there is none.
devnet_node_pids() {
    local root
    root=$(printf '%s' "${LD_ROOT:?}" | sed 's/[][\.*^$+?(){}|]/\\&/g')
    pgrep -f "dugite-node run .*$root/.*$1"
}
