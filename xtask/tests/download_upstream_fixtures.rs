//! `cargo xtask download-upstream-fixtures`, which is what CI and the justfile run, takes an asset
//! only with the digest that the manifest pins.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

const ASSET: &str = "plutus.tar.gz";

fn tar_gz() -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gz);
    let mut header = tar::Header::new_gnu();
    header.set_size(3);
    header.set_mode(0o644);
    tar.append_data(&mut header, "vector", &b"new"[..]).unwrap();
    tar.into_inner().unwrap().finish().unwrap()
}

fn digest(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// A server that answers every request with `body`: its address, and the heads of the requests.
fn serve(body: Vec<u8>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    let heads = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&heads);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let lines = BufReader::new(stream.try_clone().unwrap()).lines();
            let lines = lines.map(|line| line.unwrap());
            let head = Vec::from_iter(lines.take_while(|line| !line.is_empty()));
            seen.lock().unwrap().push(head.join("\n"));
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(&body).unwrap();
        }
    });
    (host, heads)
}

/// The command, with a manifest whose area has this line for the digest.
fn download(dir: &Path, host: &str, sha256: &str) -> Output {
    let manifest = dir.join("manifest.toml");
    let text = format!(
        "[release]\nrepo = \"owner/repo\"\ntag = \"v1\"\n\
         [area.plutus]\nasset = \"{ASSET}\"\ntarget = \"plutus\"\n{sha256}\n"
    );
    fs::write(&manifest, text).unwrap();
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["download-upstream-fixtures", "--host", host, "--manifest"])
        .arg(manifest)
        .env("DUGITE_UPSTREAM_FIXTURES_DIR", dir.join("fixtures"))
        .env("TMPDIR", dir)
        .env("NO_PROXY", "*")
        .env("GITHUB_TOKEN", "for-github-only")
        .output()
        .unwrap()
}

#[test]
fn only_an_asset_with_the_pinned_digest_is_unpacked() {
    let asset = tar_gz();
    let pinned = format!("sha256 = \"{}\"", digest(&asset));
    let other = format!("sha256 = \"{}\"", digest(b"something else"));
    let short = pinned.replace("sha256 = \"", "sha256 = \"0");
    // Neither is an archive: that it is none must not be found out first.
    let garbage = b"not an archive".to_vec();
    let cases = [
        (&asset, other.as_str(), "SHA-256 mismatch"),
        (&garbage, pinned.as_str(), "SHA-256 mismatch"),
        (&asset, "", "missing field `sha256`"),
        (&asset, short.as_str(), "64 lowercase hex digits"),
    ];
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("fixtures/plutus");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("old"), "kept").unwrap();
    let names = |dir: &Path| {
        let names = fs::read_dir(dir).unwrap();
        let mut names = Vec::from_iter(names.map(|e| e.unwrap().file_name()));
        names.sort();
        names
    };
    for (body, line, why) in cases {
        let output = download(dir.path(), &serve(body.clone()).0, line);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{why}: {stderr}");
        assert!(stderr.contains(why), "{why}: {stderr}");
        assert_eq!(names(&target), ["old"], "{why}");
        assert_eq!(fs::read(target.join("old")).unwrap(), b"kept");
        assert_eq!(names(&dir.path().join("fixtures")), ["plutus"], "{why}");
        // No download is left behind either.
        assert_eq!(names(dir.path()), ["fixtures", "manifest.toml"], "{why}");
    }

    let (host, heads) = serve(asset);
    let output = download(dir.path(), &host, &pinned);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(names(&target), ["vector"]);
    assert_eq!(fs::read(target.join("vector")).unwrap(), b"new");

    // One request, and nothing in it of the token, which is for GitHub.
    let heads = heads.lock().unwrap();
    let [head] = &heads[..] else {
        panic!("{heads:?}");
    };
    let path = "GET /owner/repo/releases/download/v1/plutus.tar.gz ";
    assert!(head.starts_with(path), "{head}");
    let head = head.to_lowercase();
    assert!(!head.contains("authorization"), "{head}");
    assert!(!head.contains("for-github-only"), "{head}");
}
