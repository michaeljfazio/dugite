//! `transaction build-raw`, and the outputs of what it wrote.

use serde_json::Value;
use std::path::Path;
use std::process::Command;

/// Runs in `dir` and writes the file `tx` there. The input is `3333..#0` if `args` name none.
pub fn build_raw(dir: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = dir.join("tx");
    let _ = std::fs::remove_file(&out);
    let input = format!("{}#0", "33".repeat(32));
    let output = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .args(["transaction", "build-raw"])
        .args(if args.contains(&"--tx-in") {
            vec![]
        } else {
            vec!["--tx-in", &input]
        })
        .args(args)
        .args(["--out-file", "tx"])
        .current_dir(dir)
        .output()
        .unwrap();
    if !output.status.success() {
        assert!(!out.exists(), "{args:?}");
        return Err(String::from_utf8(output.stderr).unwrap());
    }
    let envelope: Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    Ok(hex::decode(envelope["cborHex"].as_str().unwrap()).unwrap())
}

/// The bytes of field 1 of the body, whether the file has a body or a whole transaction.
pub fn outputs(cbor: &[u8]) -> String {
    let mut decoder = minicbor::Decoder::new(cbor);
    if decoder.datatype().unwrap() == minicbor::data::Type::Array {
        decoder.array().unwrap();
    }
    for _ in 0..decoder.map().unwrap().unwrap() {
        let field = decoder.u8().unwrap();
        let start = decoder.position();
        decoder.skip().unwrap();
        if field == 1 {
            return hex::encode(&cbor[start..decoder.position()]);
        }
    }
    panic!("no outputs in {}", hex::encode(cbor));
}
