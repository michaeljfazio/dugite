//! Lightweight checkpoints loader (cardano-node `CheckpointsFile`).
//!
//! Parses the JSON
//! `{"checkpoints":[{"blockNo":N,"hash":hex},...]}` into a
//! `block_number → header-hash` map, optionally pinned by a Blake2b-256
//! hash of the raw file bytes (`CheckpointsFileHash`). Like cardano-node
//! 11.2.4 (`Cardano.Node.Protocol.Checkpoints`), an unreadable file, a hash
//! mismatch, a malformed file and a duplicate block number all stop startup.
//!
//! The map is installed on `OuroborosPraos` with `set_checkpoints` and enforced
//! by `OuroborosPraos::validate_if_checkpoint`: a header whose block number is
//! checkpointed and whose hash differs is refused.

use std::collections::HashMap;
use std::path::Path;

use dugite_primitives::hash::Hash32;

/// The checkpoints a node config names: `file` (`CheckpointsFile`, relative to
/// `config_dir`) pinned by `file_hash` (`CheckpointsFileHash`). No file, no
/// checkpoints. A `file_hash` that is not a hash is an error even without a file,
/// because cardano-node fails to parse such a config (`POM.hs` `parseCheckpoints`).
pub fn load_configured(
    config_dir: &Path,
    file: Option<&str>,
    file_hash: Option<&str>,
) -> Result<HashMap<u64, Hash32>, String> {
    if let Some(h) = file_hash {
        parse_hash(h).map_err(|e| format!("CheckpointsFileHash: {e}"))?;
    }
    let Some(file) = file else {
        return Ok(HashMap::new());
    };
    let path = config_dir.join(file);
    let checkpoints = load_checkpoints(&path, file_hash)?;
    tracing::info!(
        path = %path.display(),
        count = checkpoints.len(),
        "Loaded lightweight checkpoints"
    );
    Ok(checkpoints)
}

/// Exactly 64 hex digits, in either case, nothing around them.
fn parse_hash(text: &str) -> Result<Hash32, String> {
    let bytes = hex::decode(text).map_err(|e| format!("hash `{text}` is not valid hex: {e}"))?;
    let bytes: [u8; 32] = bytes
        .try_into()
        .map_err(|b: Vec<u8>| format!("hash `{text}` must be 32 bytes, got {}", b.len()))?;
    Ok(Hash32::from_bytes(bytes))
}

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
        let expected = parse_hash(expected).map_err(|e| format!("CheckpointsFileHash: {e}"))?;
        let actual = dugite_primitives::hash::blake2b_256(&bytes);
        if actual != expected {
            return Err(format!(
                "checkpoints file hash mismatch for {}: expected {}, got {}",
                path.display(),
                expected.to_hex(),
                actual.to_hex()
            ));
        }
    }

    let value: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("failed to parse checkpoints JSON: {e}"))?;
    let arr = value
        .get("checkpoints")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "checkpoints file missing `checkpoints` array".to_string())?;

    let mut map = HashMap::with_capacity(arr.len());
    for entry in arr {
        let block_no = entry
            .get("blockNo")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| "checkpoint entry missing integer `blockNo`".to_string())?;
        let hash_hex = entry
            .get("hash")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "checkpoint entry missing string `hash`".to_string())?;
        let hash = parse_hash(hash_hex).map_err(|e| format!("checkpoint {block_no}: {e}"))?;
        if map.insert(block_no, hash).is_some() {
            return Err(format!("duplicate checkpoint for block number {block_no}"));
        }
    }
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

    /// The cases in which cardano-node refuses to start, through the entry point
    /// startup uses.
    #[test]
    fn a_configured_file_is_resolved_and_pinned_as_cardano_node_does() {
        let dir = tempfile::tempdir().unwrap();
        let hash = "Ab".repeat(32);
        let p = write(
            dir.path(),
            "cp.json",
            &format!(r#"{{"checkpoints":[{{"blockNo":7,"hash":"{hash}"}}]}}"#),
        );
        let pin = dugite_primitives::hash::blake2b_256(&std::fs::read(&p).unwrap()).to_hex();
        let load = |file: Option<&str>, pin: Option<&str>| load_configured(dir.path(), file, pin);

        assert!(load(None, None).unwrap().is_empty());
        let map = load(Some("cp.json"), Some(&pin)).unwrap();
        assert_eq!(map[&7], Hash32::from_bytes([0xab; 32]));
        assert!(load(Some("cp.json"), Some(&pin.to_uppercase())).is_ok());

        let refused = |file: Option<&str>, pin: Option<&str>, why: &str| {
            let e = load(file, pin).unwrap_err();
            assert!(e.contains(why), "expected `{why}`, got: {e}");
        };
        refused(Some("absent.json"), None, "failed to read");
        refused(Some("cp.json"), Some(&"ab".repeat(32)), "hash mismatch");
        refused(Some("cp.json"), Some("abcd"), "must be 32 bytes");
        refused(Some("cp.json"), Some(&format!(" {pin}")), "not valid hex");
        refused(None, Some("zz"), "not valid hex");
    }
}
