#!/bin/bash
# loadsamp2.sh OUT : every ~5 s: UTC, loadavg 1/5/15, host CPU user/sys/idle, n cargo|rustc, n of (nextest|chain_admission|dugite_mempool|cargo test), top-3 non-devnet CPU hogs (comm:%cpu)
OUT=$1; while [ ! -f ${OUT}.stop ]; do
 la=$(sysctl -n vm.loadavg | tr -d '{}' | awk '{print $1,$2,$3}')
 cpu=$(top -l 2 -n 0 -s 2 | grep 'CPU usage' | tail -1 | sed -E 's/.*: ([0-9.]+)% user, ([0-9.]+)% sys, ([0-9.]+)% idle.*/\1 \2 \3/')
 b=$(pgrep -f 'cargo|rustc' | wc -l | tr -d ' '); t=$(pgrep -f 'nextest|chain_admission|dugite_mempool|cargo test' | wc -l | tr -d ' ')
 hog=$(ps -axo pcpu=,comm= | sort -nr | head -3 | awk '{n=$2; sub(".*/","",n); printf "%s:%s ",n,$1}')
 echo "$(date -u +%Y-%m-%dT%H:%M:%SZ)	$la	$cpu	$b	$t	$hog" >> $OUT; done
