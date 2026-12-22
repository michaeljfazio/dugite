//! Tests that lower the process's limit on open files. The limit counts for
//! the whole process, and under `cargo test` all tests of a binary share one, so
//! such a test runs its body in a child process of the test binary.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// In the child: the directory the parent passed. `None` in the parent.
pub(crate) fn child_dir() -> Option<PathBuf> {
    std::env::var_os("DUGITE_TEST_CHILD_DIR").map(PathBuf::from)
}

/// Start the test `name` (its full path) in a child process.
pub(crate) fn start(name: &str, dir: &Path) -> Child {
    Command::new(std::env::current_exe().expect("test binary"))
        .args([name, "--exact", "--test-threads=1", "--nocapture"])
        .env("DUGITE_TEST_CHILD_DIR", dir)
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

/// Set the limit so that no file can be opened. Returns the soft and hard limit
/// there were.
pub(crate) fn use_up_descriptors() -> (libc::rlim_t, libc::rlim_t) {
    let before = limit();
    // The lowest free descriptor is the one the next open would get.
    let free = {
        use std::os::fd::AsRawFd;
        let probe = std::fs::File::open("/dev/null").unwrap();
        probe.as_raw_fd() as libc::rlim_t
    };
    set_limit(free, before.1);
    let error = std::fs::File::open("/dev/null").unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EMFILE));
    before
}

/// CPU time this process has used.
pub(crate) fn cpu_time() -> Duration {
    // SAFETY: getrusage(2) fills the zeroed struct it is given.
    let usage = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        assert_eq!(libc::getrusage(libc::RUSAGE_SELF, &mut usage), 0);
        usage
    };
    let time = |t: libc::timeval| {
        Duration::from_secs(t.tv_sec as u64) + Duration::from_micros(t.tv_usec as u64)
    };
    time(usage.ru_utime) + time(usage.ru_stime)
}
