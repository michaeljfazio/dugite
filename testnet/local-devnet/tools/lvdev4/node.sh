#!/usr/bin/env bash
# node.sh <start|stop|restart> <dugite-bp|dugite-relay|cardano-bp|cardano-arbiter|dugite-relay2> [reason...]
# Planned single-node restart: SIGTERM only; logs APPENDED; every start hash-checked + logged to lvdev4.md.
S=${LV_SCRATCH:?set LV_SCRATCH}
. "$(dirname "${BASH_SOURCE[0]}")/lib4.sh"
ACT=$1; NAME=$2; shift 2; REASON="$*"
if [ "$ACT" = stop ] || [ "$ACT" = restart ]; then
  T0=$(ts); out=$(stop_node "$NAME"); rc=$?; echo "$out"
  mile "RESTART-LOG $NAME STOP at $T0 rc=$rc: $out ($REASON)"
  # A refused or timed-out stop leaves the node running: starting another on the same database and ports would
  # run two nodes on one ChainDB. Stop here instead.
  [ "$rc" -eq 0 ] || { echo "stop of $NAME failed (rc=$rc); not starting a second node" >&2; exit 1; }
  [ "$ACT" = stop ] && exit 0
fi
# Never start a second node on a database that a live node already holds, whatever its pidfile says.
live=$(live_devnet_nodes "$NAME" | tr '\n' ' ')
if [ -n "$live" ]; then
  echo "$NAME is already running on its database (pid ${live% }); not starting another" >&2
  mile "RESTART-LOG $NAME START refused: already running (pid ${live% }) ($REASON)"
  exit 1
fi
. $DEV/lib/common.sh; set +e +u +o pipefail
export DUGITE_POST_APPLY_TIMING=1
cd $DEV
case "$NAME" in
 dugite-relay)  caffeinate_if_macos "$DUGITE_BIN" run --config $LD_CONFIG/dugite-relay.config.json --topology $LD_CONFIG/dugite-relay.topology.json --database-path $LD_STATE/dugite-relay.db --socket-path $LD_RELAY_SOCK --host-addr 127.0.0.1 --port $LD_RELAY_PORT --metrics-port $LD_DUGITE_RELAY_METRICS_PORT --rpc-host 127.0.0.1 --rpc-port $LD_DUGITE_RELAY_RPC_PORT >> $LD_LOGS/dugite-relay.log 2>&1 &
   write_devnet_pidfile dugite-relay;;
 dugite-bp) caffeinate_if_macos "$DUGITE_BIN" run --config $LD_CONFIG/dugite-bp.config.json --topology $LD_CONFIG/dugite-bp.topology.json --database-path $LD_STATE/dugite-bp.db --socket-path $LD_DUGITE_BP_SOCK --host-addr 127.0.0.1 --port $LD_DUGITE_BP_PORT --metrics-port $LD_DUGITE_BP_METRICS_PORT --rpc-host 127.0.0.1 --rpc-port $LD_DUGITE_BP_RPC_PORT --shelley-kes-key $LD_KEYS/pool1/kes.skey --shelley-vrf-key $LD_KEYS/pool1/vrf.skey --shelley-operational-certificate $LD_KEYS/pool1/opcert.cert >> $LD_LOGS/dugite-bp.log 2>&1 &
   write_devnet_pidfile dugite-bp;;
 dugite-relay2) caffeinate_if_macos "$DUGITE_BIN" run --config $LD_CONFIG/dugite-relay.config.json --topology $LD_CONFIG/dugite-relay2.topology.json --database-path $LD_STATE/dugite-relay2.db --socket-path $LD_SOCK_DIR/relay2.sock --host-addr 127.0.0.1 --port 14005 --metrics-port 14797 --rpc-host 127.0.0.1 --rpc-port 14092 >> $LD_LOGS/dugite-relay2.log 2>&1 &
   write_devnet_pidfile dugite-relay2;;
 cardano-bp)
   FA=(); [ -f $LD_GENESIS/.two-forgers ] && FA=(--shelley-kes-key $LD_KEYS/pool2/kes.skey --shelley-vrf-key $LD_KEYS/pool2/vrf.skey --shelley-operational-certificate $LD_KEYS/pool2/opcert.cert)
   caffeinate_if_macos cardano-node run --config $LD_CONFIG/cardano-bp.config.json --topology $LD_CONFIG/cardano-bp.topology.json --database-path $LD_STATE/cardano-bp.db --socket-path $LD_CARDANO_BP_SOCK --host-addr 127.0.0.1 --port $LD_CARDANO_BP_PORT "${FA[@]}" >> $LD_LOGS/cardano-bp.log 2>&1 &
   write_devnet_pidfile cardano-bp;;
 cardano-arbiter) caffeinate_if_macos cardano-node run --config $LD_CONFIG/cardano-arbiter.config.json --topology $LD_CONFIG/cardano-arbiter.topology.json --database-path $LD_STATE/cardano-arbiter.db --socket-path $LD_CARDANO_ARBITER_SOCK --host-addr 127.0.0.1 --port $LD_CARDANO_ARBITER_PORT >> $LD_LOGS/cardano-arbiter.log 2>&1 &
   write_devnet_pidfile cardano-arbiter;;
 *) echo "unknown node $NAME"; exit 2;;
esac
sleep 1
rows=$(hashrows "restart:$NAME" | grep "| $NAME |"); echo "$rows" | tee -a $L/sha-rows.md
mile "RESTART-LOG $NAME START ($REASON): $rows"
