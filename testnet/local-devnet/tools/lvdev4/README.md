# lvdev4 tools

Helpers used to validate a dugite build on the local devnet next to cardano-node. They only READ logs and sockets
unless stated. None of them uses SIGKILL. Environment: `LV_LOGS` = the devnet `logs/` dir, `LV_SOCKDIR` = directory of the
N2C sockets (dbp, relay, relay2, cbp, carb, `.sock`), `LV_OUT` = where outputs go, `LV_SCRATCH`/`LV_NOTES` = scratch and
report dirs for the node-restart helpers. All Python is run as `python3 -I`.

- `lsq.py`, `cb.py` - minimal N2C LocalStateQuery / LocalChainSync client and CBOR codec (no build needed). `lsq.py tip SOCK`
  prints the LEDGER tip (slot hash).
- `chain.py SOCK OUT.json` - LocalChainSync from origin: the node's current best chain as
  `[blockNo, slot, hash, issuerHash, vrfOutputHex]`. Compare the ledger tip (`lsq.py tip`) with this chain's tip to check
  ledger tip == ChainDB tip; compare chains across nodes to check agreement.
- `battles.py` - same-slot battles (both producers forged one slot): who won on each node, and whether the lower VRF
  won. Needs chains from `chain.py` for dbp, relay, relay2, cbp, carb in `$LV_OUT/chains/`.
- `catch.py N` - waits for a live same-slot battle, records tips, and immediately SIGTERM-restarts dugite-bp via
  `node.sh` (restart at an equal-height fork). Writes `catch-N.json`.
- `clock.py LOG SYSTEMSTART S1 S2` - forge clock: one leadership check per slot, misses, duplicates, check delay vs the exact
  slot start.
- `winrep.py LOGDIR T1 T2 LOAD.tsv|-` - per-window report: hot-churn demotions, late blocks (>1 s forge to cardano-bp),
  load statistics.
- `d1.py LOGDIR T1 T2` - propagation latencies forge -> relay -> cardano-bp by block.
- `f1758.py LOGDIR T1 T2` - double leadership evaluations / double forges / own slot battles / stall opportunities.
- `loadsamp2.sh OUT` - every ~5 s: loadavg, host CPU, cargo/rustc count, test-process count, top-3 CPU users. Run it
  through a whole measurement window, so a late slot can be matched to what the host was doing.
- `node.sh <start|stop|restart> <node> [reason]` + `lib4.sh` - SIGTERM-only single-node restart for dugite-bp / relay /
  relay2 / cardano-bp / cardano-arbiter, appends logs, logs the running binary's sha256. A stop signals only the PID in that node's
  pidfile, and only if that PID is still a dugite-node or cardano-node whose command line names this devnet's database
  path for that node; a stale or reused PID is refused, never signalled. Harness-specific (build
  installation and expected hashes live in `lib4.sh`); adapt before reuse.
- `restart-dugite-bp.sh` - drop-in for the operator-local restart helper that `two-forger-round.sh` step 8 calls.
