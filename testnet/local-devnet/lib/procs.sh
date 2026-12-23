# shellcheck shell=bash
# Finding this devnet's own node processes. Another worktree can run a devnet
# at the same time, with the same node names.

# devnet_node_pids <name> prints the pids of the `dugite-node run` processes of
# the devnet in $LD_ROOT whose command line names <name> (dugite-bp,
# dugite-relay.config.json, ...). Exit 1 when there is none. A caffeinate that
# started a node repeats the node's command line; it is left out.
devnet_node_pids() {
    local root pid found=1
    root=$(printf '%s' "${LD_ROOT:?}" | sed 's/[][\.*^$+?(){}|]/\\&/g')
    for pid in $(pgrep -f "dugite-node run .*$root/.*$1"); do
        case "$(ps -o command= -p "$pid" 2>/dev/null)" in
            "" | caffeinate* | */caffeinate\ *) ;;
            *) echo "$pid"; found=0 ;;
        esac
    done
    return "$found"
}
