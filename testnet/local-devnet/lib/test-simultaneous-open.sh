#!/usr/bin/env bash
# Self test of lib/simultaneous-open.sh and, on macOS, of tools/hold_syns.py.
set -uo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
. "$HERE/simultaneous-open.sh"

failures=0
note() { # <ok?> <text>
    if [ "$1" = 0 ]; then echo "ok   $2"; else echo "FAIL $2"; failures=$((failures + 1)); fi
}
check() { # <want-exit> <verdict arguments>
    local want="$1" got out
    shift
    out=$(simultaneous_open_verdict "$@")
    got=$?
    [ "$got" = "$want" ]
    note $? "verdict '$*' -> $got, want $want: $out"
}
same() { [ "$1" = "$2" ]; note $? "read '$1', want '$2'"; }

BOTH="15 InitiatorAndResponderDiffusionMode"
UP=ESTABLISHED
check 0 "0 0" yes 1 15 "$BOTH" $UP 5
# hold_syns.py samples, dugite's log is not.
check 0 "0 0" no 1 15 "$BOTH" $UP 5
check 3 "" yes 1 15 "$BOTH" $UP 5
check 3 "1 0" yes 1 15 "$BOTH" $UP 5
check 3 "0 1" yes 1 15 "$BOTH" $UP 5
check 3 "0 0" no 0 "" "" "" 0
check 1 "0 0" yes 0 "" "" gone 0
check 1 "0 0" yes 1 "" "$BOTH" $UP 0
check 1 "0 0" yes 1 15 "" gone 0
check 3 "0 0" yes 1 15 "" $UP 5
check 1 "0 0" yes 1 14 "$BOTH" $UP 5
check 1 "0 0" yes 1 15 "15 InitiatorOnlyDiffusionMode" $UP 5
check 1 "0 0" yes 1 15 "$BOTH" gone 5
check 1 "0 0" yes 2 15 "$BOTH" $UP 5
check 1 "0 0" yes 1 15 "$BOTH" $UP 4
check 3 "0 0" yes 1 15 "$BOTH" $UP "?"

TMP=$(mktemp -d) || exit 1
trap 'rm -f "$TMP/hold" "$TMP/dugite" "$TMP/cardano"; rmdir "$TMP"' EXIT
cat >"$TMP/hold" <<'L'
15:37:12Z HOLDING 3111 3112
15:37:13Z PAIR 3111 3112 SYN_SENT
15:37:16Z PAIR 3111 3112 ESTABLISHED
15:37:16Z PAIR 3112 3111 ESTABLISHED
15:37:18Z PAIR 3111 3112 gone
15:37:21Z RESULT leaks=0 foreign=2
L
same "$(hold_result "$TMP/hold")" "0 2"
same "$(hold_pair_last "$TMP/hold" 3111 3112)" gone
same "$(hold_pair_last "$TMP/hold" 3112 3111)" ESTABLISHED
hold_pair_seen "$TMP/hold" 3111 3112; note $? "the pair was seen"
! hold_pair_seen "$TMP/hold" 3111 3113; note $? "another pair was not"

# The lines of a devnet run, with this round's ports.
cat >"$TMP/dugite" <<'L'
2026-12-10T12:49:06.903031Z  INFO dugite_node::node::peer_connection: TCP connected, starting mux + handshake addr=127.0.0.1:3112 local_addr=127.0.0.1:3111
2026-12-10T12:49:06.903032Z  INFO dugite_node::node::peer_connection: TCP connected, starting mux + handshake addr=127.0.0.1:3112 local_addr=127.0.0.1:61748
2026-12-10T12:49:08.476692Z  INFO dugite_node::node::peer_connection: N2N handshake complete (inbound) addr=127.0.0.1:3112 version=14 negotiated_duplex=true
2026-12-10T12:49:08.903450Z  INFO dugite_node::node::peer_connection: N2N handshake complete addr=127.0.0.1:3112 version=15
L
same "$(dugite_dials "$TMP/dugite" 3111 3112)" 1
same "$(dugite_agreed "$TMP/dugite" 3112)" 15
same "$(dugite_agreed "$TMP/dugite" 3113)" ""
cat >"$TMP/cardano" <<'L'
Node configuration: not JSON
{"at":"2026-12-10T12:49:04.013411Z","ns":"Net.ConnectionManager.Remote.ConnectionHandler.HandshakeSuccess","data":{"connectionHandler":{"agreedOptions":{"diffusionMode":"InitiatorAndResponderDiffusionMode","networkMagic":42,"peerSharing":"PeerSharingDisabled","perasSupport":"PerasUnsupported","query":false},"kind":"HandshakeSuccess","versionNumber":15},"connectionId":{"localAddress":{"address":"127.0.0.1","port":"3112"},"remoteAddress":{"address":"127.0.0.1","port":"3111"}},"kind":"ConnectionHandler"},"sev":"Info","thread":"63","host":"h"}
L
same "$(cardano_agreed "$TMP/cardano" 3112 3111)" "$BOTH"
same "$(cardano_agreed "$TMP/cardano" 3112 3002)" ""

if [ "$(uname)" = Darwin ]; then
    python3 "$HERE/../tools/hold_syns.py" --self-test >/dev/null; note $? "tools/hold_syns.py --self-test"
else
    echo "skip tools/hold_syns.py: macOS only"
fi

[ "$failures" = 0 ] || exit 1
echo "ALL PASS"
