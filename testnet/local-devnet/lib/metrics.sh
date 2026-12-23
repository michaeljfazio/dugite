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
