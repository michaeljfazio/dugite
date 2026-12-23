# shellcheck shell=bash
# The readers and the verdict of simultaneous-open-round.sh.

# hold_result <log of tools/hold_syns.py> — "<leaks> <foreign>", empty without a result.
hold_result() { sed -n 's/.* RESULT leaks=\([0-9]*\) foreign=\([0-9]*\)$/\1 \2/p' "$1" | tail -n 1; }

# hold_pair_seen <log> <port> <port> — whether the two ports were ever connected.
hold_pair_seen() {
    grep -qE " PAIR ($2 $3|$3 $2) ESTABLISHED$" "$1"
}

# hold_pair_last <log> <port> <port> — the last state of the socket <port> -> <port>.
hold_pair_last() { sed -n "s/.* PAIR $2 $3 \([A-Za-z_0-9]*\)$/\1/p" "$1" | tail -n 1; }

# dugite_dials <plain log> <own port> <peer port> — connections that dugite dialled
# from its listen port and that were established.
dugite_dials() {
    grep 'TCP connected, starting mux' "$1" \
        | grep -cE "[^_]addr=127\.0\.0\.1:$3 local_addr=127\.0\.0\.1:$2( |$)"
}

# dugite_agreed <plain log> <peer port> — the version of the first handshake that
# dugite completed as the side that dialled.
dugite_agreed() {
    sed -n "s/.*N2N handshake complete addr=127\.0\.0\.1:$2 version=\([0-9]*\).*/\1/p" "$1" | head -n 1
}

# cardano_agreed <log> <own port> <peer port> — "<version> <diffusion mode>".
cardano_agreed() {
    jq -rR --arg own "$2" --arg peer "$3" 'fromjson?
        | select(.ns == "Net.ConnectionManager.Remote.ConnectionHandler.HandshakeSuccess")
        | select(.data.connectionId.localAddress.port == $own
                 and .data.connectionId.remoteAddress.port == $peer)
        | .data.connectionHandler
        | "\(.versionNumber) \(.agreedOptions.diffusionMode)"' "$1" | head -n 1
}

# simultaneous_open_verdict <held> <seen> <dials> <dugite> <cardano> <last> <blocks>
#   held     "<leaks> <foreign>" of the holder, empty if it gave no result
#   seen     yes if the two ports were connected while they were held
#   dials    connections that dugite logged between the two ports
#   dugite   version that dugite agreed on, empty for no handshake
#   cardano  "<version> <diffusion mode>" of cardano-node, empty for none
#   last     state of the connection when the hold ended
#   blocks   blocks that cardano-node took over from dugite, "?" if not read
# Prints one line, returns 0 (pass), 1 (fail) or 3 (not measured).
simultaneous_open_verdict() {
    local held="$1" seen="$2" dials="$3" dugite="$4" cardano="$5" last="$6" blocks="$7"
    if [ "$held" != "0 0" ]; then
        echo "INCONCLUSIVE: the ports were not held (leaks and foreign connections: '$held'), so a connection may have been an ordinary one"
        return 3
    fi
    if [ "$seen" != yes ] && [ "$dials" = 0 ]; then
        echo "INCONCLUSIVE: the two dials never crossed, there was no simultaneous open"
        return 3
    fi
    if [ -z "$dugite" ]; then
        echo "FAIL: a simultaneous open, but dugite completed no handshake on it (cardano-node: '${cardano:-none}')"
        return 1
    fi
    if [ -z "$cardano" ]; then
        if [ "$last" = ESTABLISHED ] && [[ "$blocks" =~ ^[1-9] ]]; then
            echo "INCONCLUSIVE: blocks flow, but cardano-node's log has no handshake that can be read"
            return 3
        fi
        echo "FAIL: a simultaneous open, but cardano-node completed no handshake on it"
        return 1
    fi
    if [ "$cardano" != "$dugite InitiatorAndResponderDiffusionMode" ]; then
        echo "FAIL: dugite agreed on version $dugite, cardano-node on '$cardano'"
        return 1
    fi
    if [ "$last" != ESTABLISHED ] || [ "$dials" != 1 ]; then
        echo "FAIL: the connection did not last (last state '$last', $dials connections)"
        return 1
    fi
    if [ "$blocks" = "?" ]; then
        echo "INCONCLUSIVE: a tip could not be read"
        return 3
    fi
    if [ "$blocks" -lt 5 ]; then
        echo "FAIL: cardano-node took over $blocks blocks from dugite over the connection, want 5"
        return 1
    fi
    echo "PASS: one simultaneous open, version $dugite and both directions agreed by both nodes, $blocks blocks over it"
}
