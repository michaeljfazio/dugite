//! `node issue-op-cert` against certificates that cardano-cli 11.7 issued from the same keys and
//! counters, with KES period 5.

use std::path::Path;
use std::process::{Command, Output};

/// Throw-away keys. Here and not in files, because `.gitignore` leaves key files out.
const COLD_SKEY: &str = "58200912c35fa952b7113acf6930df18771bfbf3d0e0325c5d27a2609a05226fcb5e";
const KES_VKEY: &str = "5820324c76c4ce60d54080aa1d8b7d2d4da15374699a4b012b6bb16df5029352915a";
const COLD_VKEY: &str = "52707842306c858510a9290c20b750382040bdb00f159e05872b0652b98872b8";
const COUNTER_TYPE: &str = "NodeOperationalCertificateIssueCounter";

/// (counter before, cborHex of cardano-cli's certificate, cborHex and number of its next counter)
const ISSUED: [(&str, &str, &str, u64); 2] = [
    (
        "8207",
        "82845820324c76c4ce60d54080aa1d8b7d2d4da15374699a4b012b6bb16df5029352915a070558406a661b7aa9bd343bc928f9ae2e4fd72ed6dc5e179abaf4d5f8ccbde36eb7c9146c398f9e4096e43ef8ea281e8a8bd3618c47840c5141161819d4c588db1c4700582052707842306c858510a9290c20b750382040bdb00f159e05872b0652b98872b8",
        "8208",
        8,
    ),
    (
        "821bfffffffffffffffe",
        "82845820324c76c4ce60d54080aa1d8b7d2d4da15374699a4b012b6bb16df5029352915a1bfffffffffffffffe055840c246d229ad88900c464265bcb2538e97eb508fd491e609b58689239076e5f120498b7b27a979a3a860771a43ed29d83e4678923de79b4c4dadcd79c24d3ac502582052707842306c858510a9290c20b750382040bdb00f159e05872b0652b98872b8",
        "821bffffffffffffffff",
        u64::MAX,
    ),
];

fn envelope(kind: &str, cbor_hex: &str) -> String {
    serde_json::json!({"type": kind, "description": "", "cborHex": cbor_hex}).to_string()
}

fn issue(dir: &Path, counter: &str, out_file: &str) -> Output {
    std::fs::write(dir.join("counter"), counter).unwrap();
    issue_with_counter_in_place(dir, out_file)
}

fn issue_with_counter_in_place(dir: &Path, out_file: &str) -> Output {
    issue_command(dir, out_file).output().unwrap()
}

fn issue_command(dir: &Path, out_file: &str) -> Command {
    for (name, kind, key) in [
        ("kes.vkey", "KesVerificationKey_ed25519_kes_2^6", KES_VKEY),
        ("cold.skey", "StakePoolSigningKey_ed25519", COLD_SKEY),
    ] {
        std::fs::write(dir.join(name), envelope(kind, key)).unwrap();
    }
    let mut command = Command::new(env!("CARGO_BIN_EXE_dugite-cli"));
    command
        .args(["node", "issue-op-cert", "--kes-period", "5"])
        .args(["--kes-verification-key-file", "kes.vkey"])
        .args(["--cold-signing-key-file", "cold.skey"])
        .args(["--operational-certificate-issue-counter-file", "counter"])
        .args(["--out-file", out_file])
        .current_dir(dir);
    command
}

fn json(path: &Path) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn the_certificate_and_the_next_counter_are_those_of_cardano_cli() {
    for (before, certificate, after, number) in ISSUED {
        // cardano-cli's counter, and the form that dugite-cli wrote before
        for key in [format!("5820{COLD_VKEY}"), format!("58225820{COLD_VKEY}")] {
            let dir = tempfile::tempdir().unwrap();
            let counter = envelope(COUNTER_TYPE, &format!("{before}{key}"));
            let out = issue(dir.path(), &counter, "op.cert");
            assert!(out.status.success(), "{out:?}");
            let issued = json(&dir.path().join("op.cert"));
            assert_eq!(issued["type"], "NodeOperationalCertificate");
            assert_eq!(issued["cborHex"], certificate);
            let next = json(&dir.path().join("counter"));
            assert_eq!(next["type"], COUNTER_TYPE);
            assert_eq!(next["cborHex"], format!("{after}5820{COLD_VKEY}"));
            assert_eq!(
                next["description"],
                format!("Next certificate issue number: {number}")
            );
        }
    }
}

#[test]
fn without_a_good_counter_no_certificate_is_issued() {
    let good = format!("82075820{COLD_VKEY}");
    let other_key = format!("82075820{}", "11".repeat(32));
    let max = format!("821bffffffffffffffff5820{COLD_VKEY}");
    for (counter, message) in [
        (envelope(COUNTER_TYPE, "8200"), "not a usable issue counter"),
        (envelope(COUNTER_TYPE, &other_key), "Key mismatch"),
        (envelope(COUNTER_TYPE, &max), "highest number"),
        (
            envelope("StakePoolSigningKey_ed25519", &good),
            "expected type",
        ),
        (
            r#"{"cborHex": "8200"}"#.to_string(),
            "not a usable issue counter",
        ),
        ("{}".to_string(), "not a usable issue counter"),
        (String::new(), "not a usable issue counter"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let out = issue(dir.path(), &counter, "op.cert");
        assert_eq!(out.status.code(), Some(1), "{counter}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(message), "{counter}: {stderr}");
        assert!(!dir.path().join("op.cert").exists(), "{counter}");
        let left = std::fs::read_to_string(dir.path().join("counter")).unwrap();
        assert_eq!(left, counter, "the counter must stay as it was");
    }
}

/// Both files are tried before the first is written, so this costs no number.
#[test]
fn a_certificate_that_cannot_be_written_leaves_the_counter() {
    let dir = tempfile::tempdir().unwrap();
    let counter = envelope(COUNTER_TYPE, &format!("82075820{COLD_VKEY}"));
    let out = issue(dir.path(), &counter, "no-such-directory/op.cert");
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("nothing has been changed"), "{stderr}");
    let left = std::fs::read_to_string(dir.path().join("counter")).unwrap();
    assert_eq!(left, counter);
}

/// The counter goes first, as in cardano-cli. When the certificate then fails, the error says how
/// to set the counter back, and that works.
#[cfg(unix)]
#[test]
fn a_certificate_that_fails_after_the_counter_says_how_to_set_it_back() {
    let dir = tempfile::tempdir().unwrap();
    let counter = envelope(COUNTER_TYPE, &format!("82075820{COLD_VKEY}"));
    let path = dir.path().join("counter");
    std::fs::write(&path, &counter).unwrap();
    // A file that can be opened for writing and not be written to: Linux has /dev/full, and on
    // macOS it is a pipe that nobody reads.
    let mut command = issue_command(
        dir.path(),
        if cfg!(target_os = "linux") {
            "/dev/full"
        } else {
            "/dev/stdout"
        },
    );
    if !cfg!(target_os = "linux") {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        command.stdout(writer);
    }
    let out = command.output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(json(&path)["cborHex"], format!("82085820{COLD_VKEY}"));

    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("more than one above"), "{stderr}");
    let advice = &stderr[stderr.find("node new-counter").expect(&stderr)..];
    let vkey = dir.path().join("cold.vkey");
    let vkey_text = envelope(
        "StakePoolVerificationKey_ed25519",
        &format!("5820{COLD_VKEY}"),
    );
    std::fs::write(&vkey, vkey_text).unwrap();
    // up to the end of the line; the cause follows
    let args = advice.lines().next().unwrap().trim_end_matches(':');
    let set_back = Command::new(env!("CARGO_BIN_EXE_dugite-cli"))
        .args(args.split(' ').map(|arg| match arg {
            "COLD_VKEY" => vkey.to_str().unwrap(),
            arg => arg,
        }))
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(set_back.status.success(), "{args}: {set_back:?}");
    assert_eq!(json(&path)["cborHex"], format!("82075820{COLD_VKEY}"));
}

/// No certificate whose number the counter cannot leave behind.
#[cfg(unix)]
#[test]
fn a_read_only_counter_is_refused_before_the_certificate_is_written() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let counter = envelope(COUNTER_TYPE, &format!("82075820{COLD_VKEY}"));
    let path = dir.path().join("counter");
    std::fs::write(&path, &counter).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
    let out = issue_with_counter_in_place(dir.path(), "op.cert");
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("nothing has been changed"), "{stderr}");
    assert!(!dir.path().join("op.cert").exists());
}
