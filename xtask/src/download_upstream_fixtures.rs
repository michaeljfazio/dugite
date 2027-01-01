//! Download the dugite upstream conformance corpus from a pinned GitHub release.
//!
//! Reads `tests/conformance/upstream/manifest.toml` to discover which release
//! tag to pull from and which per-area assets to download. Each asset must
//! match the SHA-256 pinned for it there before it is extracted into
//! `tests/conformance/upstream/fixtures/<area>/`. Writes a SHA-256 sentinel at
//! `fixtures/MANIFEST_SHA256` once all areas succeed.
//!
//! Usage:
//!   cargo xtask download-upstream-fixtures              # all areas
//!   cargo xtask download-upstream-fixtures --area plutus  # single area

use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::Args;
use serde::Deserialize;
use sha2::{Digest, Sha256};

const GITHUB: &str = "https://github.com";

/// Where the corpus comes from is the repository's to say. The hidden options are for the tests.
#[derive(Args)]
pub struct Options {
    /// Download only a single area (e.g. `plutus`, `cardano-ledger`).
    /// Omit to download all areas.
    #[arg(long)]
    area: Option<String>,
    /// The manifest, if not the repository's.
    #[arg(long, hide = true)]
    manifest: Option<PathBuf>,
    /// Where the releases of all repositories are.
    #[arg(long, hide = true, default_value = GITHUB)]
    host: String,
}

// ── Manifest types ────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct Manifest {
    release: ReleasePin,
    area: std::collections::BTreeMap<String, AreaEntry>,
}

#[derive(Deserialize)]
struct ReleasePin {
    repo: String,
    tag: String,
}

#[derive(Deserialize)]
struct AreaEntry {
    asset: String,
    target: String,
    /// SHA-256 of the release asset, lowercase hex.
    sha256: String,
}

// ── Run ──────────────────────────────────────────────────────────────────────

pub fn run(options: Options) -> Result<()> {
    let workspace_root = workspace_root();
    let manifest_path = options
        .manifest
        .unwrap_or_else(|| workspace_root.join("tests/conformance/upstream/manifest.toml"));
    let fixtures_root = std::env::var("DUGITE_UPSTREAM_FIXTURES_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| workspace_root.join("tests/conformance/upstream/fixtures"));

    let manifest_text = fs::read_to_string(&manifest_path)
        .with_context(|| format!("Cannot read {}", manifest_path.display()))?;
    let manifest: Manifest = toml::from_str(&manifest_text)
        .with_context(|| format!("Cannot parse {}", manifest_path.display()))?;

    let areas: Vec<(&String, &AreaEntry)> = if let Some(ref name) = options.area {
        let entry = manifest
            .area
            .get(name)
            .with_context(|| format!("Area '{name}' not found in manifest.toml"))?;
        vec![(name, entry)]
    } else {
        manifest.area.iter().collect()
    };

    for (name, entry) in &areas {
        check_digest_format(&entry.sha256)
            .with_context(|| format!("Area '{name}' in manifest.toml"))?;
    }

    let github_token = std::env::var("GITHUB_TOKEN").ok();
    let github_token = token_for(&options.host, github_token);

    for (name, entry) in &areas {
        let url = format!(
            "{}/{}/releases/download/{}/{}",
            options.host, manifest.release.repo, manifest.release.tag, entry.asset
        );
        let target_dir = fixtures_root.join(&entry.target);

        eprintln!("==> Downloading area '{name}': {url}");
        download_and_extract(&url, &entry.sha256, &target_dir, github_token.as_deref())
            .with_context(|| format!("Failed to fetch area '{name}'"))?;
        eprintln!("    {name}: extracted to {}", target_dir.display());
    }

    // Write the MANIFEST_SHA256 sentinel once all areas succeed.
    let sentinel = fixtures_root.join("MANIFEST_SHA256");
    let hash = hex_sha256(manifest_text.as_bytes());
    fs::create_dir_all(&fixtures_root).context("Cannot create fixtures directory")?;
    fs::write(&sentinel, &hash)
        .with_context(|| format!("Cannot write sentinel {}", sentinel.display()))?;
    eprintln!("==> Wrote sentinel: {} → {hash}", sentinel.display());

    Ok(())
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// The token is for GitHub, and no other host gets it.
fn token_for(host: &str, github_token: Option<String>) -> Option<String> {
    github_token.filter(|_| host == GITHUB)
}

fn workspace_root() -> PathBuf {
    let mut dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    loop {
        let cargo = dir.join("Cargo.toml");
        if cargo.exists()
            && fs::read_to_string(&cargo)
                .map(|s| s.contains("[workspace]"))
                .unwrap_or(false)
        {
            return dir;
        }
        if !dir.pop() {
            panic!(
                "workspace root not found from {}",
                env!("CARGO_MANIFEST_DIR")
            );
        }
    }
}

fn hex_sha256(data: &[u8]) -> String {
    to_hex(&Sha256::digest(data))
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The decompressor for a release asset, by its extension: `.tar.zst` or gzip.
///
/// `.tar.zst` assets are written with `zstd --long`, so the decoder must accept a
/// window larger than its 128 MiB default (ledger-rules: 9.7 GB of near-identical
/// states, 1.6 GB as gzip, ~40 MB as long-window zstd).
fn archive_decoder<'a, R: std::io::BufRead + 'a>(
    url: &str,
    reader: R,
) -> Result<Box<dyn std::io::Read + 'a>> {
    if url.ends_with(".tar.zst") {
        let mut dec = zstd::stream::read::Decoder::with_buffer(reader)
            .context("Cannot start zstd decoder")?;
        dec.window_log_max(31)
            .context("Cannot raise zstd window limit")?;
        Ok(Box::new(dec))
    } else {
        Ok(Box::new(flate2::read::GzDecoder::new(reader)))
    }
}

fn download_and_extract(
    url: &str,
    sha256: &str,
    target_dir: &Path,
    token: Option<&str>,
) -> Result<()> {
    // Stream to a temp file (not an in-memory Vec) with HTTP-Range resume —
    // some assets are hundreds of MB and a whole-body
    // `.bytes()` read aborts on any mid-stream blip with "error decoding
    // response body". 5 attempts, resuming from the last byte written.
    let tmp = download_to_temp_with_resume(url, token, 5)?;
    let result = verify_and_extract(&tmp, url, sha256, target_dir);
    let _ = fs::remove_file(&tmp);
    result
}

fn check_digest_format(sha256: &str) -> Result<()> {
    if sha256.len() != 64
        || !sha256
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        bail!("sha256 must be 64 lowercase hex digits, got {sha256:?}");
    }
    Ok(())
}

/// Extract `archive` into `target_dir`, only if its bytes have the digest the
/// repository pins. A mismatch extracts nothing and leaves `target_dir` alone.
fn verify_and_extract(archive: &Path, url: &str, sha256: &str, target_dir: &Path) -> Result<()> {
    use std::io::{Read, Seek};

    // One handle for both reads, so what is extracted is what was hashed.
    let mut file =
        fs::File::open(archive).with_context(|| format!("open {}", archive.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf).context("hash the downloaded asset")?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = to_hex(&hasher.finalize());
    if actual != sha256 {
        bail!(
            "SHA-256 mismatch for {url}: manifest.toml pins {sha256}, downloaded {actual}. \
             Nothing was extracted."
        );
    }
    file.rewind().context("rewind the downloaded asset")?;

    // Clear target dir to ensure no stale files remain.
    if target_dir.exists() {
        fs::remove_dir_all(target_dir)
            .with_context(|| format!("Cannot wipe {}", target_dir.display()))?;
    }
    fs::create_dir_all(target_dir)
        .with_context(|| format!("Cannot create {}", target_dir.display()))?;

    let decoded = archive_decoder(url, std::io::BufReader::new(file))?;
    let mut tar = tar::Archive::new(decoded);
    tar.set_overwrite(true);
    tar.unpack(target_dir)
        .with_context(|| format!("Cannot extract to {}", target_dir.display()))?;

    let count = count_files(target_dir);
    eprintln!("    extracted {count} files");
    Ok(())
}

/// Download `url` to a temp file, retrying with an HTTP-Range resume from the
/// last durably-written byte on transient stream errors. Returns the temp file
/// path. Falls back to a fresh restart if the server ignores Range (200 vs 206).
fn download_to_temp_with_resume(
    url: &str,
    token: Option<&str>,
    max_retries: u32,
) -> Result<PathBuf> {
    use std::io::{Read, Write};

    let client = reqwest::blocking::Client::builder()
        .user_agent("dugite-xtask/1.0")
        .build()
        .context("Cannot build HTTP client")?;

    let asset = url.rsplit('/').next().unwrap_or("fixture");
    let tmp = std::env::temp_dir().join(format!(
        "dugite-xtask-{}-{asset}.download.tmp",
        std::process::id()
    ));
    let _ = fs::remove_file(&tmp);

    let mut written: u64 = 0;
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 0..=max_retries {
        if attempt > 0 {
            let delay = Duration::from_secs(1u64 << (attempt - 1).min(4));
            eprintln!(
                "    retry {attempt}/{max_retries} (resume from {written} bytes) after {}s…",
                delay.as_secs()
            );
            thread::sleep(delay);
        }
        let mut req = client.get(url);
        if let Some(tok) = token {
            req = req.header("Authorization", format!("Bearer {tok}"));
        }
        if written > 0 {
            req = req.header(reqwest::header::RANGE, format!("bytes={written}-"));
        }
        let resp = match req.send().and_then(|r| r.error_for_status()) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("    attempt {attempt} request failed: {e}");
                last_err = Some(e.into());
                continue;
            }
        };
        let resuming = written > 0 && resp.status() == reqwest::StatusCode::PARTIAL_CONTENT;
        let mut file = if resuming {
            match fs::OpenOptions::new().append(true).open(&tmp) {
                Ok(f) => f,
                Err(e) => {
                    last_err = Some(e.into());
                    written = 0;
                    continue;
                }
            }
        } else {
            written = 0;
            fs::File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?
        };

        let mut buf = vec![0u8; 1 << 20];
        let stream_result: Result<()> = (|| {
            let mut r = resp;
            loop {
                let n = r.read(&mut buf).context("error reading response body")?;
                if n == 0 {
                    break;
                }
                file.write_all(&buf[..n]).context("write to temp file")?;
                written += n as u64;
            }
            file.flush().context("flush temp file")?;
            Ok(())
        })();
        match stream_result {
            Ok(()) => return Ok(tmp),
            Err(e) => {
                eprintln!("    attempt {attempt} stream failed at {written} bytes: {e}");
                last_err = Some(e);
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    bail!(
        "Download failed after {max_retries} retries: {}",
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "unknown error".into())
    );
}

fn count_files(dir: &Path) -> usize {
    let mut count = 0;
    if let Ok(rd) = fs::read_dir(dir) {
        for entry in rd.flatten() {
            let path = entry.path();
            if path.is_file() {
                count += 1;
            } else if path.is_dir() {
                count += count_files(&path);
            }
        }
    }
    count
}

#[cfg(test)]
mod archive_decoder_tests {
    use super::archive_decoder;
    use std::io::{Read, Write};

    const PAYLOAD: &[u8] = b"conformance corpus payload";

    /// A frame that declares a 256 MiB window, as `zstd --long=28` writes one.
    fn long_window_zstd() -> Vec<u8> {
        let mut enc = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
        enc.window_log(28).unwrap();
        enc.long_distance_matching(true).unwrap();
        enc.write_all(PAYLOAD).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn a_tar_zst_asset_decodes_with_a_long_window() {
        let z = long_window_zstd();
        // The frame really exceeds a default decoder's window limit...
        let mut plain = zstd::stream::read::Decoder::new(&z[..]).unwrap();
        assert!(plain.read_to_end(&mut Vec::new()).is_err());
        // ...and the asset decoder reads it.
        let mut out = Vec::new();
        archive_decoder("https://x/ledger-rules.tar.zst", &z[..])
            .unwrap()
            .read_to_end(&mut out)
            .unwrap();
        assert_eq!(out, PAYLOAD);
    }

    #[test]
    fn any_other_asset_is_gzip() {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(PAYLOAD).unwrap();
        let gz = gz.finish().unwrap();
        let mut out = Vec::new();
        archive_decoder("https://x/plutus.tar.gz", &gz[..])
            .unwrap()
            .read_to_end(&mut out)
            .unwrap();
        assert_eq!(out, PAYLOAD);
        // a zstd body under a gzip name is not silently accepted
        let z = long_window_zstd();
        assert!(archive_decoder("https://x/plutus.tar.gz", &z[..])
            .unwrap()
            .read_to_end(&mut Vec::new())
            .is_err());
    }
}

#[cfg(test)]
mod digest_tests {
    use super::{check_digest_format, hex_sha256, verify_and_extract, workspace_root, Manifest};
    use std::fs;
    use std::io::Write;
    use std::path::Path;

    fn tar_gz(path: &Path) -> String {
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        let mut header = tar::Header::new_gnu();
        header.set_size(3);
        header.set_mode(0o644);
        tar.append_data(&mut header, "vector", &b"new"[..]).unwrap();
        let bytes = tar.into_inner().unwrap().finish().unwrap();
        fs::File::create(path).unwrap().write_all(&bytes).unwrap();
        hex_sha256(&bytes)
    }

    #[test]
    fn an_asset_with_the_wrong_digest_is_not_extracted() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("a.tar.gz");
        let good = tar_gz(&archive);
        let target = tmp.path().join("area");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("old"), "kept").unwrap();

        let wrong = hex_sha256(b"something else");
        let err = verify_and_extract(&archive, "https://x/a.tar.gz", &wrong, &target)
            .unwrap_err()
            .to_string();
        assert!(err.contains("SHA-256 mismatch"), "{err}");
        assert!(!target.join("vector").exists());
        assert!(target.join("old").exists());

        verify_and_extract(&archive, "https://x/a.tar.gz", &good, &target).unwrap();
        assert_eq!(fs::read(target.join("vector")).unwrap(), b"new");
        assert!(!target.join("old").exists());
    }

    #[test]
    fn the_repository_manifest_pins_a_digest_for_every_area() {
        let path = workspace_root().join("tests/conformance/upstream/manifest.toml");
        let manifest: Manifest = toml::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(manifest.area.len(), 7);
        for (name, area) in &manifest.area {
            check_digest_format(&area.sha256).unwrap_or_else(|e| panic!("{name}: {e}"));
        }
    }
}

#[cfg(test)]
mod token_tests {
    use super::token_for;

    #[test]
    fn only_github_gets_the_token() {
        let gets = |host| token_for(host, Some("token".into())).is_some();
        assert!(gets("https://github.com"));
        for host in [
            "http://github.com",
            "https://github.com.example.org",
            "https://github.com@example.org",
            "https://github.com:8443",
            "https://example.org",
            "",
        ] {
            assert!(!gets(host), "{host}");
        }
        assert_eq!(token_for("https://github.com", None), None);
    }
}
