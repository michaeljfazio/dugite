//! The soak's cardano-node block observer must keep up with a log that is
//! almost all other events, and write the rows `verify.sh` reads.

use std::path::Path;
use std::process::Command;

#[test]
fn the_cardano_observer_keeps_up_with_a_flood_of_other_events() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits in the repository root");
    let script = r#"
set -u
. testnet/local-devnet/lib/observers.sh
dir="${OBSERVER_DIR:?}"
: > "$dir/node.log"
record_cardano cardano-bp "$dir/node.log" "$dir/blocks.csv" &
observer=$!
trap 'pkill -P $observer; kill $observer 2>/dev/null' EXIT
sleep 1
awk 'BEGIN { for (i = 0; i < 100000; i++)
    print "{\"at\":\"t0\",\"ns\":\"Net.InboundGovernor.Local.InboundGovernorCounters\",\"data\":{}}" }' >> "$dir/node.log"
cat >> "$dir/node.log" <<'LOG'
not JSON, but it names Forge.Loop.AdoptedBlock
{"at":"t1","ns":"Forge.Loop.AdoptedBlock","data":{"slot":2,"blockHash":"aa"}}
{"at":"t2","ns":"Forge.Loop.ForgedBlock","data":{"slot":3,"block":"bb"}}
{"at":"t3","ns":"ChainDB.AddBlockEvent.AddedToCurrentChain","data":{"newtip":"cc@4","newSuffixSelectView":{"slotNo":4}}}
LOG
for _ in $(seq 300); do
    [ "$(grep -c . "$dir/blocks.csv" 2>/dev/null)" = 3 ] && break
    sleep 0.1
done
diff - "$dir/blocks.csv" <<'ROWS' || exit 11
t1,cardano-bp,forge,2,aa,,,
t2,cardano-bp,forge,3,bb,,,
t3,cardano-bp,recv,4,cc,,,
ROWS
exit 0
"#;
    let dir = tempfile::tempdir().expect("temp dir");
    let status = Command::new("bash")
        .args(["-c", script])
        .env("OBSERVER_DIR", dir.path())
        .current_dir(root)
        .status()
        .expect("run bash");
    assert_eq!(status.code(), Some(0), "exit code names the failed check");
}
