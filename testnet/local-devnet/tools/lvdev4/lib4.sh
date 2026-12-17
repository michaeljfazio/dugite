# lvdev4 helper library (sourced). No SIGKILL anywhere.
S=${LV_SCRATCH:?set LV_SCRATCH (scratch dir holding lvdev4/, lvdev4-wt/, final/)}
N=${LV_NOTES:?set LV_NOTES (dir for the report file)}
L=$S/lvdev4; WT=$S/lvdev4-wt; DEV=$WT/testnet/local-devnet
REPORT="$N/lvdev4.md"
export CARDANO_NODE_BIN=$S/final/cardano-node-11.2.4/x/bin/cardano-node
export CARDANO_CLI_BIN=$S/final/cardano-node-11.2.4/x/bin/cardano-cli
EXP_NODE_BATCH=04796cd3818738ccedb9ffa66b7ef99e5ca82db3a43245f9746cfe5f013906dc
EXP_NODE_MAIN=f5ef128c9736584bb79d3e8e339bcfc21c3d72b8da1e216acf2d41c38e87805d
EXP_CARDANO=75cf2d77361b45e842400686bedd3187e86d97f32eb74da0c3448b618e962f30
ts() { date -u +%Y-%m-%dT%H:%M:%SZ; }
mile() { printf '%s %s\n' "$(ts)" "$*" >> "$REPORT"; }
# install a dugite build (batch|main) into the worktree's target/release; refuses while nodes run
install_build() {
  local which="$1"
  pgrep -f "$WT/target/release/dugite-node" >/dev/null 2>&1 && { echo "nodes running; refusing install" >&2; return 1; }
  mkdir -p $WT/target/release
  cp $L/bin/$which/dugite-node $L/bin/$which/dugite-cli $WT/target/release/
  echo "$which" > $L/current-build
}
# hash rows for every live node pid of the devnet (state/*.pid), vs expected
hashrows() {
  local label="$1" exp_d; [ "$(cat $L/current-build 2>/dev/null)" = main ] && exp_d=$EXP_NODE_MAIN || exp_d=$EXP_NODE_BATCH
  for pf in $DEV/state/*.pid; do
    [ -f "$pf" ] || continue
    local name=$(basename $pf .pid) pid=$(cat $pf)
    kill -0 $pid 2>/dev/null || { echo "| $(ts) | $label | $name | $pid | DEAD | - | - |"; continue; }
    local exe=$(lsof -p $pid 2>/dev/null | awk '$4=="txt"{print $9; exit}')
    local h=$(shasum -a 256 "$exe" | awk '{print $1}') exp
    case "$name" in cardano-*) exp=$EXP_CARDANO;; *) exp=$exp_d;; esac
    local v=MISMATCH; [ "$h" = "$exp" ] && v=MATCH
    echo "| $(ts) | $label | $name | $pid | $exe | ${h:0:16}.. | $v |"
  done
}
# SIGTERM one node by pidfile name, wait for death (no SIGKILL). prints rc 0 when dead.
# Signals only the node this devnet started: the pidfile's PID must still be a node process whose command line
# names this node's own database path. A stale pidfile (the node died and the PID was reused) is refused.
stop_node() {
  local name="$1" pf="$DEV/state/$1.pid"; [ -f "$pf" ] || { echo "no pidfile $name"; return 0; }
  local pid=$(cat $pf)
  case "$pid" in ''|*[!0-9]*) echo "bad pidfile $name: '$pid' (NOT signalled)"; return 1;; esac
  kill -0 $pid 2>/dev/null || { echo "$name pid $pid already dead"; return 0; }
  local cmd=$(ps -o command= -p $pid 2>/dev/null)
  case "$cmd" in
    *dugite-node*" --database-path $DEV/state/$name.db"*|*cardano-node*" --database-path $DEV/state/$name.db"*) ;;
    *) echo "pid $pid is not $name of this devnet (command: ${cmd:0:120}); NOT signalled"; return 1;;
  esac
  local tree="$pid $(pgrep -P $pid | tr '\n' ' ')"
  for p in $tree; do kill -TERM $p 2>/dev/null; done
  for i in $(seq 1 120); do kill -0 $pid 2>/dev/null || break; sleep 1; done
  if kill -0 $pid 2>/dev/null; then echo "STILL ALIVE after 120s: $name $pid (NOT killed)"; return 1; fi
  echo "$name pid $pid dead after ${i}s"; rm -f $pf
}
stop_all() { for n in dugite-bp dugite-relay dugite-relay2 cardano-bp cardano-arbiter; do stop_node $n; done; rm -f "${LV_SOCKDIR:?set LV_SOCKDIR}"/*.sock; }
