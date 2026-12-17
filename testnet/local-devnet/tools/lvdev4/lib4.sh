# lvdev4 helper library. Source it from bash only (it uses bash arrays). No SIGKILL anywhere.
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
    local name=$(basename "$pf" .pid) pid=$(cat "$pf")
    is_pid "$pid" || { echo "| $(ts) | $label | $name | BAD PIDFILE | - | - | - |"; continue; }
    kill -0 "$pid" 2>/dev/null || { echo "| $(ts) | $label | $name | $pid | DEAD | - | - |"; continue; }
    local exe=$(lsof -p $pid 2>/dev/null | awk '$4=="txt"{print $9; exit}')
    local h=$(shasum -a 256 "$exe" | awk '{print $1}') exp
    case "$name" in cardano-*) exp=$EXP_CARDANO;; *) exp=$exp_d;; esac
    local v=MISMATCH; [ "$h" = "$exp" ] && v=MATCH
    echo "| $(ts) | $label | $name | $pid | $exe | ${h:0:16}.. | $v |"
  done
}
# is_pid S: S is a plain positive decimal PID (so it can never be read as an option of kill).
is_pid() { case "$1" in ''|*[!0-9]*|0*) return 1;; esac; return 0; }
# is_devnet_node PID NAME: the process's argument list is a dugite-node or cardano-node `run` with
# `--database-path $DEV/state/NAME.db` as one exact argument pair. Token-exact: a shell that merely mentions that
# command line, a different database path, or a wrapper such as caffeinate does not match. (On macOS,
# `caffeinate -i NODE ...` runs the node under the launched PID and caffeinate as its child, so a pidfile holds
# the node itself; accepting the wrapper would let a stop end caffeinate and leave the node running.)
is_devnet_node() {
  local pid="$1" name="$2" want="$DEV/state/$2.db" bin
  local -a argv
  read -r -a argv <<< "$(ps -o command= -p "$pid" 2>/dev/null)"
  [ "${#argv[@]}" -gt 0 ] || return 1
  bin=$(basename -- "${argv[0]}")
  case "$bin" in dugite-node|cardano-node) ;; *) return 1;; esac
  [ "${argv[1]:-}" = run ] || return 1
  local j=2
  while [ "$j" -lt "${#argv[@]}" ]; do
    [ "${argv[$j]}" = --database-path ] && [ "${argv[$((j+1))]:-}" = "$want" ] && return 0
    j=$((j+1))
  done
  return 1
}
# SIGTERM one node by pidfile name, wait for death (no SIGKILL). prints rc 0 when dead.
# Signals only the node this devnet started: the pidfile's PID must still be a node process whose command line
# names this node's own database path. A stale pidfile (the node died and the PID was reused) is refused.
stop_node() {
  local name="$1" pf="$DEV/state/$1.pid"; [ -f "$pf" ] || { echo "no pidfile $name"; return 0; }
  local pid=$(cat $pf)
  is_pid "$pid" || { echo "bad pidfile $name: '$pid' (NOT signalled)"; return 1; }
  kill -0 "$pid" 2>/dev/null || { echo "$name pid $pid already dead"; return 0; }
  if ! is_devnet_node "$pid" "$name"; then
    local cmd=$(ps -o command= -p "$pid" 2>/dev/null)
    echo "pid $pid is not $name of this devnet (command: ${cmd:0:120}); NOT signalled"; return 1
  fi
  local tree="$pid $(pgrep -P "$pid" | tr '\n' ' ')"
  for p in $tree; do kill -TERM $p 2>/dev/null; done
  for i in $(seq 1 120); do kill -0 $pid 2>/dev/null || break; sleep 1; done
  if kill -0 $pid 2>/dev/null; then echo "STILL ALIVE after 120s: $name $pid (NOT killed)"; return 1; fi
  echo "$name pid $pid dead after ${i}s"; rm -f $pf
}
# live_devnet_nodes NAME: print the PID of every live process that is this devnet's NAME node, whatever its
# pidfile says. Used before a start, so a lost, stale, overwritten or corrupt pidfile can never lead to a second
# node on the same database.
live_devnet_nodes() {
  local name="$1" p
  for p in $(pgrep -f -- "--database-path $DEV/state/$name.db"); do
    is_devnet_node "$p" "$name" && echo "$p"
  done
  return 0
}
# write_devnet_pidfile NAME: wait up to 10 s for this devnet's NAME node and record its PID (the node process
# itself). Works for dugite-node and cardano-node alike.
write_devnet_pidfile() {
  local name="$1" tries=0 p
  while [ "$tries" -lt 50 ]; do
    for p in $(pgrep -f -- "--database-path $DEV/state/$name.db"); do
      is_devnet_node "$p" "$name" || continue
      echo "$p" > "$DEV/state/$name.pid"; return 0
    done
    tries=$((tries+1)); sleep 0.2
  done
  echo "could not resolve the $name node pid; no pidfile written" >&2; return 1
}
# Sockets are removed only when every node stopped; a node left running keeps its socket.
stop_all() {
  local n bad=0
  for n in dugite-bp dugite-relay dugite-relay2 cardano-bp cardano-arbiter; do stop_node "$n" || bad=1; done
  [ "$bad" -eq 0 ] || { echo "a node did not stop; sockets left in place" >&2; return 1; }
  rm -f "${LV_SOCKDIR:?set LV_SOCKDIR}"/*.sock
}
