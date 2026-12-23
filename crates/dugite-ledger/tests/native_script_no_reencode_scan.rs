//! No consensus path may re-encode a decoded native script.
//!
//! Haskell takes the size and hash of a native script from its memoised original bytes
//! (`originalBytesSize`, `hashScript` over `originalBytes`; cardano-ledger 95b369053fd3
//! `Conway/UTxO.hs:157-170`, `Core.hs:615-620`), and a re-encode is not byte-identical for
//! every valid encoding (negative `m`, long-form heads, indefinite arrays). A call to
//! `encode_native_script` in production code is therefore either the definition, a writer of
//! a locally built value, or the fallback for a script that carries no original bytes. This
//! scan pins every such call site, so a new one fails the build until it is justified here.
//!
//! Counted per file: non-comment occurrences of `encode_native_script` and
//! `rules::native_script` outside `#[cfg(test)]` items.

use std::fs;
use std::path::{Path, PathBuf};

/// `(file relative to crates/, expected count, why it cannot re-encode a decoded script)`.
const ALLOWED: &[(&str, usize, &str)] = &[
    (
        "dugite-serialization/src/encode/script.rs",
        2,
        "the definition, and encode_script_ref's fallback for a ScriptRef with raw_cbor None",
    ),
    (
        "dugite-serialization/src/encode/transaction.rs",
        4,
        "the import, and witness-set / auxiliary-data writers for locally built values (the \
         Alonzo tag(259) aux map, and the Allegra/Mary [metadata, [* script]] aux record); a \
         decoded transaction keeps its wire bytes (raw_cbor, raw_witness_cbor), and a decoded \
         aux keeps its own (AuxiliaryData::raw_cbor), which the block aux segment writes \
         verbatim",
    ),
    (
        "dugite-serialization/src/encode/rules.rs",
        1,
        "the rules-table wrapper around the definition",
    ),
    ("dugite-serialization/src/encode/mod.rs", 1, "the re-export"),
    (
        "dugite-ledger/src/validation/scripts.rs",
        2,
        "native_script_hash and script_ref_byte_size, each only when raw_cbor is None",
    ),
    (
        "dugite-uplc/src/tx_info_populate.rs",
        1,
        "script_ref_hash, only when raw_cbor is None",
    ),
    (
        "dugite-cli/src/commands/utxo_reply.rs",
        1,
        "the CLI's size display, only when raw_cbor is None",
    ),
    (
        "dugite-cli/src/commands/utxo_output.rs",
        1,
        "the `cborHex` that `query utxo` prints, not a size or a hash: cardano-cli 11.7.0.0 \
         writes the script anew there, also if the reply has other bytes (the last two cases of \
         dugite-cli's n2c_utxo_queries.json)",
    ),
    (
        "dugite-cli/src/commands/script_file.rs",
        3,
        "the import; the writer of a script that the CLI parsed from JSON; and the check that a \
         SimpleScript envelope is encoded as the ledger encodes it, whose re-encode is only \
         compared with the file's bytes: the file's bytes are what is kept and hashed",
    ),
];

fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs")
            && path.file_name().is_some_and(|n| n != "tests.rs")
        {
            out.push(path);
        }
    }
}

/// Production text of `text`: comment lines and every `#[cfg(test)]` item removed. An item
/// is skipped by matching braces from its first `{`, or to its `;` when it has no body, so
/// code AFTER a test module still counts.
fn production_lines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let t = line.trim_start();
        if t.starts_with("#[cfg(test)]") {
            let mut depth = 0i64;
            let mut opened = false;
            for item in lines.by_ref() {
                let code = item.split("//").next().unwrap_or("");
                for c in code.chars() {
                    match c {
                        '{' => {
                            depth += 1;
                            opened = true;
                        }
                        '}' => depth -= 1,
                        _ => {}
                    }
                }
                if (opened && depth <= 0) || (!opened && code.trim_end().ends_with(';')) {
                    break;
                }
            }
            continue;
        }
        if !t.starts_with("//") {
            out.push(line);
        }
    }
    out
}

fn count_in(text: &str) -> usize {
    production_lines(text)
        .iter()
        .map(|l| {
            l.matches("encode_native_script").count() + l.matches("rules::native_script").count()
        })
        .sum()
}

#[test]
fn no_production_code_reencodes_a_native_script_unaccounted_for() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for krate in fs::read_dir(&crates).unwrap() {
        let src = krate.unwrap().path().join("src");
        if src.is_dir() {
            rust_sources(&src, &mut files);
        }
    }
    assert!(
        files.len() > 100,
        "the scan found only {} files",
        files.len()
    );

    let mut found: Vec<(String, usize)> = files
        .iter()
        .filter_map(|f| {
            let n = count_in(&fs::read_to_string(f).unwrap());
            (n > 0).then(|| {
                let rel = f
                    .canonicalize()
                    .unwrap()
                    .strip_prefix(crates.canonicalize().unwrap())
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                (rel, n)
            })
        })
        .collect();
    found.sort();

    let mut expected: Vec<(String, usize)> = ALLOWED
        .iter()
        .map(|(f, n, _)| (f.to_string(), *n))
        .collect();
    expected.sort();
    assert_eq!(
        found, expected,
        "a call to encode_native_script in production code changed; it may only write a locally \
         built script or serve as the fallback when ScriptRef::NativeScript has no original \
         bytes. Justify it in ALLOWED."
    );
}

/// The scan counts what it claims to: a source with a call counts, a comment and a test
/// module do not.
#[test]
fn the_scan_counts_calls_not_comments_or_tests() {
    assert_eq!(count_in("let a = encode_native_script(&s);\n"), 1);
    assert_eq!(
        count_in("// encode_native_script(&s)\n/// encode_native_script\n"),
        0
    );
    assert_eq!(
        count_in("fn f() {}\n#[cfg(test)]\nmod t {\n fn g() { encode_native_script(&s); }\n}\n"),
        0
    );
    // Code AFTER a test module counts.
    assert_eq!(
        count_in("#[cfg(test)]\nmod t {\n fn g() {}\n}\nfn h() { encode_native_script(&s); }\n"),
        1
    );
}
