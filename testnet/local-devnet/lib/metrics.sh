# shellcheck shell=bash
# Reading one counter of a node's Prometheus endpoint.

# metric_counter <port> <name> prints the counter's value. A metric that the
# node does not serve, and an endpoint that does not answer, are errors and
# print nothing on stdout. A script that reads them as 0 measures nothing.
metric_counter() {
    local body v
    body=$(curl -sf --max-time 5 "http://localhost:$1/metrics") || {
        echo "metric_counter: no metrics on port $1" >&2
        return 1
    }
    v=$(awk -v n="$2" '$1==n {print $2}' <<<"$body")
    [[ "$v" =~ ^[0-9]+$ ]] || {
        echo "metric_counter: port $1 serves no counter $2" >&2
        return 1
    }
    echo "$v"
}

# forge_checks_on_time <port> — the delay of the leadership checks since the node started. Each
# slot had its check, and none began later than a second (one slot) after its slot.
forge_checks_on_time() {
    local m all late missed
    m=$(curl -s --max-time 10 "http://127.0.0.1:$1/metrics" | grep -E '^dugite_(forge_(check_delay|slots_missed)|query_state_build)')
    printf '%s\n' "$m" | grep -v '_bucket'
    all=$(awk '$1 == "dugite_forge_check_delay_ms_count" { print $2 }' <<< "$m")
    late=$(awk -v n="${all:-0}" '$1 == "dugite_forge_check_delay_ms_bucket{le=\"1000\"}" { print n - $2 }' <<< "$m")
    missed=$(awk '$1 == "dugite_forge_slots_missed_total" { print $2 }' <<< "$m")
    echo "leadership checks: ${all:-unread}, more than 1 s late: ${late:-unread}, slots without one: ${missed:-unread}"
    [ "${all:-0}" -gt 0 ] && [ "$late" = 0 ] && [ "$missed" = 0 ]
}
