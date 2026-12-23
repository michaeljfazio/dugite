//! The hash of a Byron genesis file, as cardano-node computes it.
//!
//! Byron does not hash the file's bytes. `readGenesisData` parses the file as
//! canonical JSON and hashes the canonical rendering (cardano-ledger 8af7a3a915,
//! `eras/byron/ledger/impl/src/Cardano/Chain/Genesis/Data.hs` L175-179), which
//! is why `cardano-cli` has `byron genesis print-genesis-hash` of its own.

use dugite_primitives::hash::{blake2b_256, Hash32};
use serde_json::Value;

/// Blake2b-256 of the canonical rendering of a Byron genesis file.
///
/// The file is read with `serde_json`. Where canonical JSON and `serde_json`
/// differ, one side refuses the file, so there is no pair of hashes to differ:
/// cardano-node refuses floats, escapes other than `\"` and `\\`, and integers
/// over 15 digits, and `serde_json` refuses a raw control character in a string.
pub fn byron_genesis_hash(bytes: &[u8]) -> Result<Hash32, serde_json::Error> {
    let value: Value = serde_json::from_slice(bytes)?;
    let mut canonical = String::new();
    write_value(&value, &mut canonical);
    Ok(blake2b_256(canonical.as_bytes()))
}

/// Object keys sorted, no whitespace.
///
/// Keys are sorted here rather than leaning on `serde_json::Map` being a
/// `BTreeMap`: that holds only while no crate in the build enables the
/// `preserve_order` feature.
fn write_value(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String((*key).clone()).to_string());
                out.push(':');
                write_value(&map[*key], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(item, out);
            }
            out.push(']');
        }
        // Strings and scalars: serde_json's compact rendering.
        other => out.push_str(&other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NETWORKS: [(&str, &str); 3] = [
        (
            "mainnet",
            "5f20df933584822601f9e3f8c024eb5eb252fe8cefb24d1317dc3d432e940ebb",
        ),
        (
            "preprod",
            "d4b8de7a11d929a323373cbab6c1a9bdc931beffff11db111cf9d57356ee1937",
        ),
        (
            "preview",
            "83de1d7302569ad56cf9139a41e2e11346d4cb4a31c00142557b6ab3fa550761",
        ),
    ];

    fn shipped(network: &str) -> Vec<u8> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../config")
            .join(network)
            .join("byron-genesis.json");
        std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    #[test]
    fn the_three_network_files_hash_to_their_published_values() {
        for (network, expected) in NETWORKS {
            let hash = byron_genesis_hash(&shipped(network)).expect("hash");
            assert_eq!(hash.to_hex(), expected, "{network}");
        }
    }

    /// The preprod file with one member added. Each expected value is what
    /// `cardano-cli byron genesis print-genesis-hash` (11.0.0.0) printed for
    /// that file.
    #[test]
    fn strings_and_nesting_the_shipped_files_lack_hash_as_cardano_cli_does() {
        let preprod = shipped("preprod");
        let rest = preprod
            .trim_ascii()
            .strip_prefix(b"{")
            .expect("a JSON object");
        for (member, expected) in [
            (
                r#""a \" b \\ c""#,
                "482593cc684f31a8de476a6e7bdfd927488663841b7e30f00a92afbf21980f59",
            ),
            (
                "\"\u{e9} \u{1F600} \u{ffff}\"",
                "4cededddee19bf3cca124732d4d29893a9c23750844888f1360270e93373f685",
            ),
            (
                r#"{"z":[true,false,null,-5],"a":{}}"#,
                "0af9acdb7f03d590819ebe54c21efbbf41198abf939736270680cec35782e496",
            ),
            (
                "999999999999999",
                "bf9e8c3a093e92711eea7547e70f1ecfd83e29501438836e2787d5526990f165",
            ),
            (
                "-999999999999999",
                "37ffc782001a8687963b1b5195d63bef3311d3fbebc0a09548c83f0536a7a6bb",
            ),
        ] {
            let mut file = format!("{{\"zzExtra\":{member},").into_bytes();
            file.extend_from_slice(rest);
            let hash = byron_genesis_hash(&file).expect("hash");
            assert_eq!(hash.to_hex(), expected, "{member}");
        }
    }
}
