// The build script of each binary that prints its git commit in `--version`,
// as cardano-node does. `DUGITE_GIT_REV` overrides it for a build without a
// `.git` directory (the container image, a source archive).

use std::path::Path;
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    out.status.success().then(|| text.trim().to_string())
}

fn main() {
    println!("cargo:rerun-if-env-changed=DUGITE_GIT_REV");
    // What can change the commit or the dirty mark. A path that does not exist
    // would rerun this script on every build.
    let mut watched = vec![
        "../../crates".to_string(),
        "../../Cargo.toml".to_string(),
        "../../Cargo.lock".to_string(),
        "../../build-support".to_string(),
    ];
    for name in ["HEAD", "logs/HEAD", "index", "packed-refs"] {
        watched.extend(git(&["rev-parse", "--git-path", name]));
    }
    for path in watched.iter().filter(|p| Path::new(p).exists()) {
        println!("cargo:rerun-if-changed={path}");
    }

    let given = std::env::var("DUGITE_GIT_REV").ok();
    let rev = given
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty())
        .or_else(|| {
            let head = git(&["rev-parse", "HEAD"])?;
            // A plain `status` may rewrite the index, which is watched above.
            let changes = git(&[
                "--no-optional-locks",
                "status",
                "--porcelain",
                "--untracked-files=no",
            ])?;
            let dirty = if changes.is_empty() { "" } else { "-dirty" };
            Some(format!("{head}{dirty}"))
        })
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=DUGITE_GIT_REV={rev}");
}
