//! Regression: a snapshot payload whose collection length prefix is far larger
//! than the bytes that follow must be refused with a decode error, never turned
//! into a multi-petabyte allocation (which aborts the process).
//!
//! The inputs are the `fuzz_ledger_snapshot` crashes from the nightly fuzz job;
//! they are also the committed seeds in `fuzz/seeds/ledger_snapshot/`.

use dugite_ledger::state::snapshot_format::decode_snapshot_payload;
use std::path::Path;

fn seeds() -> Vec<(String, Vec<u8>)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/seeds/ledger_snapshot");
    let mut out = Vec::new();
    for e in std::fs::read_dir(&dir).expect("seed dir") {
        let p = e.unwrap().path();
        out.push((
            p.file_name().unwrap().to_string_lossy().into_owned(),
            std::fs::read(&p).unwrap(),
        ));
    }
    assert!(!out.is_empty(), "no seeds in {dir:?}");
    out
}

#[test]
fn crash_inputs_decode_to_an_error_not_an_abort() {
    for (name, data) in seeds() {
        // The production decode function (what `load_snapshot` calls).
        let r = decode_snapshot_payload(&data);
        assert!(r.is_err(), "{name}: garbage must not decode");
    }
}
