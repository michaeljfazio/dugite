//! A devnet script must find the nodes of its own devnet only: two devnets of
//! two worktrees can run at once, and some scripts signal what they find.

use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits in the repository root")
        .to_path_buf()
}

/// Two stand-in processes carry the command lines of two devnets.
#[test]
fn a_devnet_finds_only_its_own_node() {
    let script = r#"
set -u
. testnet/local-devnet/lib/procs.sh
base="/nonexistent/dn-$$"
( exec -a "dugite-node run --config $base/a+1/config/dugite-bp.config.json" sleep 30 ) &
a=$!
( exec -a "dugite-node run --config $base/b/config/dugite-bp.config.json" sleep 30 ) &
b=$!
trap 'kill $a $b 2>/dev/null' EXIT
sleep 1
LD_ROOT="$base/a+1"
[ "$(devnet_node_pids dugite-bp)" = "$a" ] || exit 11
LD_ROOT="$base/b"
[ "$(devnet_node_pids dugite-bp)" = "$b" ] || exit 12
LD_ROOT="$base/c"
devnet_node_pids dugite-bp && exit 13
exit 0
"#;
    let status = Command::new("bash")
        .args(["-c", script])
        .current_dir(repo_root())
        .status()
        .expect("run bash");
    assert_eq!(status.code(), Some(0), "exit code names the failed check");
}

#[test]
fn no_devnet_script_searches_the_whole_machine_for_a_node() {
    let root = repo_root();
    let listed = Command::new("git")
        .args(["ls-files", "-z", "--", "testnet/local-devnet/*.sh"])
        .current_dir(&root)
        .output()
        .expect("git ls-files");
    assert!(listed.status.success(), "git ls-files failed");
    let mut scanned = 0;
    let mut wide = Vec::new();
    for name in listed.stdout.split(|b| *b == 0).filter(|n| !n.is_empty()) {
        let name = std::str::from_utf8(name).expect("UTF-8 path");
        let text = std::fs::read_to_string(root.join(name)).expect("readable script");
        scanned += 1;
        for (index, line) in text.lines().enumerate() {
            // A search must be bounded by the database path or the devnet root.
            if line.contains("pgrep")
                && line.contains("dugite-node run")
                && !line.contains("$db_path")
                && !line.contains("$root/")
            {
                wide.push(format!("{name}:{}", index + 1));
            }
        }
    }
    assert!(scanned > 10, "only {scanned} scripts scanned");
    assert!(
        wide.is_empty(),
        "these can pick another devnet's node: {wide:?}"
    );
}
