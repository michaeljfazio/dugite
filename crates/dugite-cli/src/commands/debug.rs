//! `debug` command group (#1091).
//!
//! Two of cardano-cli's three `debug` subcommands: `check-node-configuration`
//! and `transaction view`. `log-epoch-state` remains deferred — see
//! `scripts/validation/cli-surface-known-gaps.txt`.
//!
//! # `debug transaction view` replaces a hand-rolled partial decoder
//!
//! dugite-cli's PRE-EXISTING `transaction view` (`transaction.rs`, kept
//! as-is — it is a documented SUPERSET entry, not this command) is a
//! ~200-line hand-rolled minicbor walker that counts-but-skips certificates
//! and withdrawals and dumps Conway governance fields as `Field N: <present>`
//! instead of decoding them — this project's own recurring N-copies defect
//! pattern (see #1091's issue body). `debug transaction view` instead reuses
//! `dugite_serialization::decode::decode_transaction` — the SAME production
//! decoder the node's own sync/mempool paths use — so every field, including
//! Conway governance (proposals, votes, treasury donations), decodes for
//! real. `Transaction` and its nested types already derive `Serialize`, so
//! the JSON dump is a direct `serde_json::to_value`, not a second hand-built
//! schema.
//!
//! The file is read by the reader of all `transaction` commands (`tx_file.rs`), which also takes
//! the body files of earlier versions. As cardano-cli 11.7 it also shows Dijkstra transactions,
//! and none of an era before Conway.
//!
//! `--output-yaml` is NOT implemented (bails clearly) — no YAML serializer
//! is a dependency anywhere in this workspace, and pulling one in for a
//! single deferred-then-closed CLI flag was judged out of proportion to
//! this session's scope. `--output-json` (the documented DEFAULT) is fully
//! implemented.

use super::min_fee::elements;
use super::terminal::{printable, printable_json};
use super::tx_file::Envelope;
use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use dugite_primitives::hash::blake2b_256;
use dugite_serialization::byron_genesis::byron_genesis_hash;
use std::path::PathBuf;

#[derive(Args, Debug)]
pub struct DebugCmd {
    #[command(subcommand)]
    command: DebugSubcommand,
}

#[derive(Subcommand, Debug)]
enum DebugSubcommand {
    /// Check hashes and paths of genesis files in the given node
    /// configuration file.
    CheckNodeConfiguration {
        #[arg(long = "node-configuration-file", value_name = "FILEPATH")]
        node_configuration_file: PathBuf,
    },
    /// Transaction commands
    Transaction {
        #[command(subcommand)]
        command: DebugTransactionSubcommand,
    },
    /// Certificate commands
    Certificate {
        #[command(subcommand)]
        command: DebugCertificateSubcommand,
    },
}

#[derive(Subcommand, Debug)]
enum DebugCertificateSubcommand {
    /// Print a certificate.
    View {
        /// Format certificate view output to JSON (default).
        #[arg(long = "output-json", conflicts_with = "output_yaml")]
        output_json: bool,
        /// Format certificate view output to YAML.
        #[arg(long = "output-yaml")]
        output_yaml: bool,
        /// Optional output file. Default is to write to stdout.
        #[arg(long = "out-file", value_name = "FILEPATH")]
        out_file: Option<PathBuf>,
        /// Input filepath of the certificate. Use `-` to read from standard
        /// input.
        #[arg(long = "certificate-file", value_name = "FILEPATH")]
        certificate_file: PathBuf,
    },
}

#[derive(Subcommand, Debug)]
enum DebugTransactionSubcommand {
    /// Print a transaction.
    View {
        #[arg(long = "output-json", conflicts_with = "output_yaml")]
        output_json: bool,
        #[arg(long = "output-yaml")]
        output_yaml: bool,
        #[arg(long = "out-file", value_name = "FILEPATH")]
        out_file: Option<PathBuf>,
        #[arg(
            long = "tx-body-file",
            value_name = "FILEPATH",
            conflicts_with = "tx_file"
        )]
        tx_body_file: Option<PathBuf>,
        #[arg(long = "tx-file", value_name = "FILEPATH")]
        tx_file: Option<PathBuf>,
    },
}

impl DebugCmd {
    pub fn run(self) -> Result<()> {
        match self.command {
            DebugSubcommand::CheckNodeConfiguration {
                node_configuration_file,
            } => cmd_check_node_configuration(&node_configuration_file),
            DebugSubcommand::Transaction { command } => match command {
                DebugTransactionSubcommand::View {
                    output_yaml,
                    out_file,
                    tx_body_file,
                    tx_file,
                    ..
                } => cmd_view(output_yaml, out_file.as_deref(), tx_body_file, tx_file),
            },
            DebugSubcommand::Certificate { command } => match command {
                DebugCertificateSubcommand::View {
                    output_yaml,
                    out_file,
                    certificate_file,
                    ..
                } => {
                    super::cert_view::run_view(&certificate_file, output_yaml, out_file.as_deref())
                }
            },
        }
    }
}

/// `debug check-node-configuration` — verify each declared genesis file
/// (Byron/Shelley/Alonzo/Conway) exists at its declared path (resolved
/// relative to the config file's own directory, matching cardano-node's own
/// convention) and its blake2b-256 hash matches the declared
/// `<Era>GenesisHash` field.
///
/// Scoped to the genesis-hash/path check the command's own one-line
/// description promises, NOT a full parse of cardano-node's entire
/// `NodeConfiguration` Aeson schema (hundreds of unrelated fields —
/// confirmed empirically: a real dugite `config.json` that check-node-
/// configuration's OWN genesis-hash fields validate correctly against still
/// fails real cardano-cli 11.0.0.0 with `key "RequiresNetworkMagic" not
/// found`, i.e. cardano-cli's check is coupled to the full schema). Being
/// lenient about fields outside genesis-hash-checking can never produce a
/// false PASS on a genesis mismatch, which is this command's actual job.
///
/// Byron hashes a CANONICAL-JSON re-serialisation of the genesis file, not
/// its raw bytes, so it goes through `byron_genesis_hash`, the function
/// dugite-node's startup check uses too.
fn cmd_check_node_configuration(config_path: &std::path::Path) -> Result<()> {
    let content = std::fs::read_to_string(config_path)
        .map_err(|e| anyhow::anyhow!("failed to read '{}': {e}", config_path.display()))?;
    let config: serde_json::Value = serde_json::from_str(&content)
        .map_err(|e| anyhow::anyhow!("'{}' is not valid JSON: {e}", config_path.display()))?;
    let base_dir = config_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));

    const ERAS: [(&str, &str); 4] = [
        ("Byron", "ByronGenesisFile"),
        ("Shelley", "ShelleyGenesisFile"),
        ("Alonzo", "AlonzoGenesisFile"),
        ("Conway", "ConwayGenesisFile"),
    ];

    let mut any_checked = false;
    let mut any_failed = false;

    // cardano-node 11.2 publishes its configs as a `cardano-config` envelope
    // (`{"Version": 2, "Configuration": {"Protocol": {...}}}`), which keeps the
    // genesis pairs under `Configuration.Protocol`. The flat form keeps them at
    // the top level. A file with a `Configuration` key is an envelope, as
    // cardano-node's `classifyConfigurationFile` decides.
    let genesis_keys = match config.get("Configuration") {
        Some(c) => c.get("Protocol").unwrap_or(c),
        None => &config,
    };

    for (era_name, file_key) in ERAS {
        let hash_key = format!("{era_name}GenesisHash");
        let Some(file_rel) = genesis_keys.get(file_key).and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(expected_hash) = genesis_keys.get(&hash_key).and_then(|v| v.as_str()) else {
            println!("{era_name}: {file_key} present but {hash_key} missing — SKIPPED");
            continue;
        };
        any_checked = true;

        let genesis_path = base_dir.join(file_rel);
        let genesis_bytes = match std::fs::read(&genesis_path) {
            Ok(b) => b,
            Err(e) => {
                any_failed = true;
                println!(
                    "{era_name}: FAIL — could not read '{}': {e}",
                    printable(&genesis_path.to_string_lossy())
                );
                continue;
            }
        };
        let actual_hash = if era_name == "Byron" {
            match byron_genesis_hash(&genesis_bytes).map(|h| h.to_hex()) {
                Ok(h) => h,
                Err(e) => {
                    any_failed = true;
                    println!(
                        "{era_name}: FAIL — '{}' is not valid JSON: {}",
                        printable(&genesis_path.to_string_lossy()),
                        printable(&e.to_string())
                    );
                    continue;
                }
            }
        } else {
            blake2b_256(&genesis_bytes).to_hex()
        };
        if actual_hash.eq_ignore_ascii_case(expected_hash.trim()) {
            println!(
                "{era_name}: PASS — '{}' matches {hash_key}",
                printable(&genesis_path.to_string_lossy())
            );
        } else {
            any_failed = true;
            println!(
                "{era_name}: FAIL — '{}' hash mismatch: expected {}, got {actual_hash}",
                printable(&genesis_path.to_string_lossy()),
                printable(expected_hash)
            );
        }
    }

    if !any_checked {
        bail!(
            "no <Era>GenesisFile/<Era>GenesisHash pairs found in '{}'",
            config_path.display()
        );
    }
    if any_failed {
        bail!("one or more genesis file checks failed — see output above");
    }
    Ok(())
}

/// The ids of the eras as `decode_transaction` takes them
const CONWAY: u16 = 6;
const DIJKSTRA: u16 = 7;

fn cmd_view(
    output_yaml: bool,
    out_file: Option<&std::path::Path>,
    tx_body_file: Option<PathBuf>,
    tx_file: Option<PathBuf>,
) -> Result<()> {
    if output_yaml {
        bail!("--output-yaml is not yet supported by dugite-cli; use --output-json (the default)");
    }

    let Some(path) = tx_body_file.or(tx_file) else {
        bail!("pass one of --tx-body-file or --tx-file");
    };
    let file = Envelope::read(&path)?;
    let (era_id, cbor) = match file.kind.as_str() {
        "Tx DijkstraEra" => {
            // Also that nothing follows it, which the decoder does not say.
            elements(&file.cbor)
                .with_context(|| format!("no transaction in {}", path.display()))?;
            (DIJKSTRA, file.cbor)
        }
        // cardano-cli reads these files and then refuses to show them.
        "TxSignedShelley" | "Tx AllegraEra" | "Tx MaryEra" | "Tx AlonzoEra" | "Tx BabbageEra" => {
            bail!(
                "{}: transactions of an era before Conway are no longer supported (type {:?})",
                path.display(),
                file.kind
            )
        }
        _ => {
            let tx = file.transaction()?;
            let cbor = if file.is_body() { tx.cbor() } else { file.cbor };
            (CONWAY, cbor)
        }
    };
    let tx = dugite_serialization::decode::decode_transaction(era_id, &cbor)
        .map_err(|e| anyhow::anyhow!("failed to decode {}: {e}", path.display()))?;
    let json = serde_json::to_string_pretty(&tx)?;

    match out_file {
        Some(p) => std::fs::write(p, &json)
            .map_err(|e| anyhow::anyhow!("failed to write '{}': {e}", p.display()))?,
        None => println!("{}", printable_json(&json)),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_config(dir: &std::path::Path) -> (PathBuf, PathBuf, [u8; 6]) {
        let genesis_bytes = *b"hello!";
        let genesis_path = dir.join("shelley-genesis.json");
        std::fs::write(&genesis_path, genesis_bytes).unwrap();
        let hash = blake2b_256(&genesis_bytes).to_hex();
        let config = serde_json::json!({
            "ShelleyGenesisFile": "shelley-genesis.json",
            "ShelleyGenesisHash": hash,
        });
        let config_path = dir.join("config.json");
        std::fs::write(&config_path, serde_json::to_string(&config).unwrap()).unwrap();
        (config_path, genesis_path, genesis_bytes)
    }

    #[test]
    fn check_node_configuration_passes_on_matching_hash() {
        let dir = tempfile::tempdir().unwrap();
        let (config_path, _genesis_path, _bytes) = write_config(dir.path());
        cmd_check_node_configuration(&config_path).unwrap();
    }

    #[test]
    fn check_node_configuration_fails_on_hash_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let genesis_path = dir.path().join("shelley-genesis.json");
        std::fs::write(&genesis_path, b"hello!").unwrap();
        let config = serde_json::json!({
            "ShelleyGenesisFile": "shelley-genesis.json",
            "ShelleyGenesisHash": "0".repeat(64),
        });
        let config_path = dir.path().join("config.json");
        std::fs::write(&config_path, serde_json::to_string(&config).unwrap()).unwrap();
        let err = cmd_check_node_configuration(&config_path).unwrap_err();
        assert!(err.to_string().contains("failed"));
    }

    #[test]
    fn check_node_configuration_fails_on_missing_genesis_file() {
        let dir = tempfile::tempdir().unwrap();
        let config = serde_json::json!({
            "ShelleyGenesisFile": "does-not-exist.json",
            "ShelleyGenesisHash": "0".repeat(64),
        });
        let config_path = dir.path().join("config.json");
        std::fs::write(&config_path, serde_json::to_string(&config).unwrap()).unwrap();
        let err = cmd_check_node_configuration(&config_path).unwrap_err();
        assert!(err.to_string().contains("failed"));
    }

    /// Real preprod Byron genesis, pinned against `cardano-cli byron genesis
    /// print-genesis-hash` — same vector as
    /// `dugite-node`'s `byron_genesis_hash_matches_cardano_node` test. Uses
    /// the repo's real config file rather than a synthetic fixture, since
    /// this is exactly the check that caught the raw-bytes-vs-canonical-JSON
    /// bug during manual testing.
    #[test]
    fn check_node_configuration_hashes_byron_canonically() {
        let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .expect("crate is two levels below the repo root");
        for network in ["mainnet", "preview", "preprod"] {
            let config_path = repo_root.join(format!("config/{network}/config.json"));
            if !config_path.exists() {
                // Not every checkout carries the config/ tree (e.g. a crates-only
                // publish) — skip rather than fail on an environment difference.
                return;
            }
            // The shipped configs are cardano-node's enveloped ones: the
            // genesis pairs sit under `Configuration.Protocol`.
            cmd_check_node_configuration(&config_path).unwrap_or_else(|e| {
                panic!(
                    "{network}'s real config.json must pass its own declared genesis hashes: {e}"
                )
            });
        }
    }

    /// The flat form keeps the genesis pairs at the top level; the envelope
    /// keeps them under `Configuration.Protocol`. Both are checked, and a hash
    /// that does not match is refused in each.
    #[test]
    fn check_node_configuration_reads_both_config_dialects() {
        let dir = tempfile::tempdir().unwrap();
        let genesis = br#"{"a":1}"#;
        std::fs::write(dir.path().join("g.json"), genesis).unwrap();
        let hash = blake2b_256(genesis).to_hex();
        let bad = "0".repeat(64);
        let cases = [
            // (config body, passes)
            (
                format!(r#"{{"ConwayGenesisFile":"g.json","ConwayGenesisHash":"{hash}"}}"#),
                true,
            ),
            (
                format!(r#"{{"ConwayGenesisFile":"g.json","ConwayGenesisHash":"{bad}"}}"#),
                false,
            ),
            (
                format!(
                    r#"{{"Version":2,"Configuration":{{"Protocol":{{"ConwayGenesisFile":"g.json","ConwayGenesisHash":"{hash}"}}}}}}"#
                ),
                true,
            ),
            (
                format!(
                    r#"{{"Version":2,"Configuration":{{"Protocol":{{"ConwayGenesisFile":"g.json","ConwayGenesisHash":"{bad}"}}}}}}"#
                ),
                false,
            ),
        ];
        for (i, (body, passes)) in cases.iter().enumerate() {
            let path = dir.path().join(format!("c{i}.json"));
            std::fs::write(&path, body).unwrap();
            assert_eq!(
                cmd_check_node_configuration(&path).is_ok(),
                *passes,
                "case {i}: {body}"
            );
        }
    }

    #[test]
    fn check_node_configuration_errors_with_no_genesis_pairs() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.json");
        std::fs::write(&config_path, "{}").unwrap();
        let err = cmd_check_node_configuration(&config_path).unwrap_err();
        assert!(err.to_string().contains("no"));
    }

    #[test]
    fn view_requires_a_file_selector() {
        let err = cmd_view(false, None, None, None).unwrap_err();
        assert!(err.to_string().contains("pass one of"));
    }

    #[test]
    fn view_rejects_output_yaml() {
        let err = cmd_view(true, None, None, Some(PathBuf::from("/nonexistent"))).unwrap_err();
        assert!(err.to_string().contains("--output-yaml"));
    }

    /// End-to-end: decode a real Conway tx-body envelope (the shape that
    /// `transaction build-raw --out-file` wrote in earlier versions) and confirm the real fields (inputs/outputs/fee) come
    /// back, not a hand-rolled placeholder.
    #[test]
    fn view_decodes_a_real_tx_body_envelope() {
        // A minimal Conway tx body: {0: [[txid#0]], 1: [[addr, 5000000]], 2: 200000}
        // built the same way `transaction build-raw` constructs one.
        let mut body = Vec::new();
        {
            let mut enc = minicbor::Encoder::new(&mut body);
            enc.map(3).unwrap();
            enc.u8(0).unwrap(); // inputs
            enc.array(1).unwrap();
            enc.array(2).unwrap();
            enc.bytes(&[0xaa; 32]).unwrap();
            enc.u32(0).unwrap();
            enc.u8(1).unwrap(); // outputs
            enc.array(1).unwrap();
            enc.array(2).unwrap();
            enc.bytes(&[0x61; 29]).unwrap(); // a fake 29-byte address
            enc.u64(5_000_000).unwrap();
            enc.u8(2).unwrap(); // fee
            enc.u64(200_000).unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tx.body");
        let env = serde_json::json!({
            "type": "TxBodyConway",
            "description": "",
            "cborHex": hex::encode(&body),
        });
        std::fs::write(&path, serde_json::to_string(&env).unwrap()).unwrap();

        let out_path = dir.path().join("out.json");
        cmd_view(false, Some(&out_path), Some(path), None).unwrap();
        let out_content = std::fs::read_to_string(&out_path).unwrap();
        let decoded: serde_json::Value = serde_json::from_str(&out_content).unwrap();
        // The real decoded fee must appear — not a "Field 2: <present>" stub.
        assert_eq!(decoded["body"]["fee"], 200_000);
    }
}
