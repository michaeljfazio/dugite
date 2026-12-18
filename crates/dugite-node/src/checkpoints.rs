//! Lightweight checkpoints loader (cardano-node `CheckpointsFile`).
//!
//! Parses the JSON
//! `{"checkpoints":[{"blockNo":N,"hash":hex},...]}` into a
//! `block_number → header-hash` map, optionally pinned by a Blake2b-256
//! hash of the raw file bytes (`CheckpointsFileHash`). Duplicate block
//! numbers are a parse error (cardano-node `Cardano.Node.Protocol.Checkpoints`).
//!
//! The resulting map is installed on `OuroborosPraos` with `set_checkpoints`.
//!
//! cardano-node REJECTS a header whose block number is checkpointed and whose hash differs
//! (`validateIfCheckpoint`, called from `validateEnvelope`, ouroboros-consensus 5.5.0.0
//! `Ouroboros.Consensus.HeaderValidation`). dugite does NOT do that on the sync path:
//! `Praos::validate_header`, the one function that reads the map, has no production caller,
//! and the `validate_header_full*` family the sync path runs never consults it. The file is
//! loaded, its hash pinned, and the map installed, but nothing is enforced; startup says so
//! ([`NOT_ENFORCED_WARNING`]).

use std::collections::HashMap;
use std::path::Path;

use dugite_primitives::hash::Hash32;

/// What the node logs at startup when a checkpoints file is configured.
pub const NOT_ENFORCED_WARNING: &str =
    "checkpoints file loaded but checkpoints are not enforced: a chain whose block at a \
     checkpointed height has a different hash is not rejected";

/// Load and validate a checkpoints file.
///
/// `expected_file_hash` (if any) is the hex Blake2b-256 of the raw bytes.
pub fn load_checkpoints(
    path: &Path,
    expected_file_hash: Option<&str>,
) -> Result<HashMap<u64, Hash32>, String> {
    let bytes = std::fs::read(path)
        .map_err(|e| format!("failed to read checkpoints file {}: {e}", path.display()))?;

    if let Some(expected) = expected_file_hash {
        let actual = dugite_primitives::hash::blake2b_256(&bytes);
        let actual_hex = actual.to_hex();
        let expected = expected.trim().to_lowercase();
        if actual_hex != expected {
            return Err(format!(
                "checkpoints file hash mismatch for {}: expected {expected}, got {actual_hex}",
                path.display()
            ));
        }
    }

    let value: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("failed to parse checkpoints JSON: {e}"))?;
    let arr = value
        .get("checkpoints")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "checkpoints file missing `checkpoints` array".to_string())?;

    let mut map = HashMap::new();
    for entry in arr {
        let block_no = entry
            .get("blockNo")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| "checkpoint entry missing integer `blockNo`".to_string())?;
        let hash_hex = entry
            .get("hash")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "checkpoint entry missing string `hash`".to_string())?;
        let hash_bytes = hex::decode(hash_hex.trim())
            .map_err(|e| format!("checkpoint hash `{hash_hex}` is not valid hex: {e}"))?;
        if hash_bytes.len() != 32 {
            return Err(format!(
                "checkpoint hash `{hash_hex}` must be 32 bytes, got {}",
                hash_bytes.len()
            ));
        }
        let mut h = [0u8; 32];
        h.copy_from_slice(&hash_bytes);
        if map.insert(block_no, Hash32::from_bytes(h)).is_some() {
            return Err(format!("duplicate checkpoint for block number {block_no}"));
        }
    }
    tracing::warn!(
        path = %path.display(),
        checkpoints = map.len(),
        "{NOT_ENFORCED_WARNING}"
    );
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, content: &str) -> std::path::PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, content).unwrap();
        p
    }

    /// A configured checkpoints file is loaded but not enforced; the node says so at startup.
    #[test]
    fn loading_a_checkpoints_file_warns_that_they_are_not_enforced() {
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
        let buf = Buf::default();
        let sub = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish();
        let dir = tempfile::tempdir().unwrap();
        let hash = "00".repeat(32);
        let p = write(
            dir.path(),
            "cp.json",
            &format!(r#"{{"checkpoints":[{{"blockNo":1000,"hash":"{hash}"}}]}}"#),
        );
        let map = tracing::subscriber::with_default(sub, || load_checkpoints(&p, None).unwrap());
        assert_eq!(map.len(), 1);
        let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert!(out.contains("WARN"), "{out}");
        assert!(out.contains(NOT_ENFORCED_WARNING), "{out}");
        assert!(out.contains("checkpoints=1"), "{out}");
        assert!(!out.contains('#'), "no issue number in the log text: {out}");
    }

    #[test]
    fn loads_valid_checkpoints() {
        let dir = tempfile::tempdir().unwrap();
        let hash = "00".repeat(32);
        let p = write(
            dir.path(),
            "cp.json",
            &format!(r#"{{"checkpoints":[{{"blockNo":1000,"hash":"{hash}"}}]}}"#),
        );
        let map = load_checkpoints(&p, None).unwrap();
        assert_eq!(map.len(), 1);
        assert!(map.contains_key(&1000));
    }

    #[test]
    fn duplicate_block_number_is_error() {
        let dir = tempfile::tempdir().unwrap();
        let hash = "11".repeat(32);
        let p = write(
            dir.path(),
            "dup.json",
            &format!(
                r#"{{"checkpoints":[{{"blockNo":5,"hash":"{hash}"}},{{"blockNo":5,"hash":"{hash}"}}]}}"#
            ),
        );
        assert!(load_checkpoints(&p, None)
            .unwrap_err()
            .contains("duplicate"));
    }

    #[test]
    fn file_hash_pin_mismatch_is_error() {
        let dir = tempfile::tempdir().unwrap();
        let hash = "22".repeat(32);
        let p = write(
            dir.path(),
            "pin.json",
            &format!(r#"{{"checkpoints":[{{"blockNo":1,"hash":"{hash}"}}]}}"#),
        );
        // Correct pin passes.
        let bytes = std::fs::read(&p).unwrap();
        let real = dugite_primitives::hash::blake2b_256(&bytes).to_hex();
        assert!(load_checkpoints(&p, Some(&real)).is_ok());
        // Wrong pin fails.
        let err = load_checkpoints(&p, Some(&"ab".repeat(32))).unwrap_err();
        assert!(err.contains("hash mismatch"), "{err}");
    }

    #[test]
    fn missing_array_is_error() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(dir.path(), "bad.json", r#"{"NetworkMagic":764824073}"#);
        assert!(load_checkpoints(&p, None)
            .unwrap_err()
            .contains("missing `checkpoints`"));
    }

    #[test]
    fn bad_hash_length_is_error() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(
            dir.path(),
            "short.json",
            r#"{"checkpoints":[{"blockNo":1,"hash":"abcd"}]}"#,
        );
        assert!(load_checkpoints(&p, None)
            .unwrap_err()
            .contains("must be 32 bytes"));
    }
}
