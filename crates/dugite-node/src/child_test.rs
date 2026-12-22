//! Tests that lower the process's limit on open files. The limit counts for
//! the whole process, and under `cargo test` all tests of a binary share one, so
//! such a test runs its body in a child process of the test binary.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

const CHILD: &str = "DUGITE_TEST_CHILD_DIR";

/// In the child: the directory the parent passed. `None` in the parent.
pub(crate) fn child_dir() -> Option<PathBuf> {
    std::env::var_os(CHILD).map(PathBuf::from)
}

/// Start the test `name` (its full path) in a child process.
pub(crate) fn start(name: &str, dir: &Path) -> Child {
    Command::new(std::env::current_exe().expect("test binary"))
        .args([name, "--exact", "--test-threads=1", "--nocapture"])
        .env(CHILD, dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start the child test process")
}

/// Wait for the child and require that its one test ran and passed.
pub(crate) fn finish(child: Child) {
    let out = child.wait_with_output().expect("the child's output");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains("test result: ok. 1 passed;"),
        "the test must run and pass in the child ({}):\n{stdout}\n{stderr}",
        out.status
    );
}

/// The process's soft and hard limit on open files.
pub(crate) fn limit() -> (libc::rlim_t, libc::rlim_t) {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit(2) fills the struct it is given.
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
        0
    );
    (limit.rlim_cur, limit.rlim_max)
}

pub(crate) fn set_limit(soft: libc::rlim_t, hard: libc::rlim_t) {
    let limit = libc::rlimit {
        rlim_cur: soft,
        rlim_max: hard,
    };
    // SAFETY: setrlimit(2) reads the struct it is given.
    let result = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
}
