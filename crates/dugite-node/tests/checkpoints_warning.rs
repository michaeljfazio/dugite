//! Loading a checkpoints file logs that checkpoints are loaded but not enforced.
//!
//! The capture is a subscriber scoped to this thread. tracing caches whether a call site is
//! enabled for the whole process, so a test sharing a process with others that reach the same
//! `warn!` with no subscriber installed can see nothing (plain `cargo test` runs a binary's
//! tests as threads of one process; a unit test here failed that way in CI). This file holds
//! ONE test, which gets a process of its own under both `cargo test` and nextest, and it
//! rebuilds the interest cache after installing its subscriber.

use dugite_node::checkpoints::{load_checkpoints, NOT_ENFORCED_WARNING};
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct Buf(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Buf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buf {
    type Writer = Buf;
    fn make_writer(&'a self) -> Buf {
        self.clone()
    }
}

#[test]
fn loading_a_checkpoints_file_warns_that_they_are_not_enforced() {
    let buf = Buf::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buf.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .finish();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cp.json");
    std::fs::write(
        &path,
        format!(
            r#"{{"checkpoints":[{{"blockNo":1000,"hash":"{}"}}]}}"#,
            "00".repeat(32)
        ),
    )
    .unwrap();

    let map = tracing::subscriber::with_default(subscriber, || {
        tracing::callsite::rebuild_interest_cache();
        load_checkpoints(&path, None).unwrap()
    });

    assert_eq!(map.len(), 1);
    let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    assert!(out.contains("WARN"), "{out}");
    assert!(out.contains(NOT_ENFORCED_WARNING), "{out}");
    assert!(out.contains("checkpoints=1"), "{out}");
    assert!(!out.contains('#'), "no issue number in the log text: {out}");
}
