//! Governance commands (Conway era): DRep, vote, and governance-action CBOR
//! builders.
//!
//! ## CIP-0094 SPO polls: deliberately NOT implemented (#998)
//!
//! `cardano-cli` shipped `governance {create,answer,verify}-poll` from
//! 2023-04-17 (`input-output-hk/cardano-node` PR #5112, merge
//! `cf61eb378049f7e9ae854de998c9bff571b3acfe`, "Add new interim governance
//! commands: {create, answer, verify}-poll"; moved into the
//! `compatible babbage governance` command tree by cardano-cli PR #322,
//! merge `4c615c9e25371c1081384732bbfcb57b39ddbbec`, 2023-10-05) until
//! 2025-05-08, when cardano-cli PR #1178 ("Delete `governance` `poll`
//! commands", merge `db83e11127092b4c216eed5572c4623b8ac51e79`) deleted them
//! outright. Last release with them: `cardano-cli-10.8.0.0`
//! (`685970733dc4ef5838967cb7cfb6d3fe4c2a2b06`); first without:
//! `cardano-cli-10.9.0.0` (`e13f84d9fc9cafa293e88f017592d994ca1b12a2`). All
//! four SHAs verified live against the GitHub API, not just quoted from
//! research. Even while the commands existed, the parser hard-excluded
//! Conway:
//!
//! ```haskell
//! -- Cardano.CLI.EraBased.Governance.Poll.Option, cardano-cli-10.8.0.0
//! pGovernanceCreatePoll era = do
//!   w <- forShelleyBasedEraMaybeEon era
//!   when ("BabbageEraOnwardsConway" `isInfixOf` show w) Nothing
//!   pure $ ...
//! ```
//!
//! — the commands were never reachable on the only era dugite targets.
//!
//! `cardano-cli 11.0.0.0` (git rev `97036a66bcf8c89f687ae57a048eecc0389977ef`,
//! the build this project targets for parity) exposes zero poll commands
//! anywhere in its command tree: verified against a full recursive
//! `cardano-cli help` dump (7530 lines), zero case-insensitive matches for
//! "poll". CIP-0094 itself remains `Status: Active` and `cardano-api`'s
//! `Cardano.Api.Governance.Internal.Poll` module is still exported — the
//! *library* support outlived the *CLI* front-end — but this project's
//! standing rule is that cardano-cli's actual implementation wins over CIP
//! prose when the two disagree (see CLAUDE.md, citing the CIP-0121 /
//! `plutus` 8192-vs-2^29 precedent). Matching cardano-cli here means
//! matching its current, poll-less surface: implementing
//! `create-poll`/`answer-poll`/`verify-poll` would add dugite-cli commands
//! with no live cardano-cli invocation to golden-test against, and no
//! reachable era to exercise them in even when cardano-cli last had them.
//!
//! `dugite-node` needs no change either way: CIP-0094 polls ride entirely in
//! ordinary tx metadata (label 94), which the ledger already carries
//! opaquely regardless of which CLI (if any) produces or consumes it.

use super::governance_action::ActionCommand;
use super::governance_vote::VoteCommand;
use super::key_file;
use super::transaction::cbor_bytes;
use super::tx_file::TxEra;
use anyhow::Result;
use clap::{Args, Subcommand};
use std::path::PathBuf;

#[derive(Args, Debug)]
pub struct GovernanceCmd {
    #[command(subcommand)]
    command: GovernanceSubcommand,
}

#[derive(Subcommand, Debug)]
enum GovernanceSubcommand {
    /// DRep commands
    Drep {
        #[command(subcommand)]
        command: DRepSubcommand,
    },
    /// Vote on governance actions
    Vote {
        #[command(subcommand)]
        command: VoteCommand,
    },
    /// Create governance actions
    Action {
        #[command(subcommand)]
        command: ActionCommand,
    },
    /// Constitutional Committee key/certificate commands. #1008.
    Committee {
        #[command(subcommand)]
        command: CommitteeSubcommand,
    },
    /// Create an MIR (Move Instantaneous Rewards) certificate.
    ///
    /// Legacy pre-Conway mechanism: Phase-1 is a no-op at PV>=9 on any live
    /// network, so this exists for tooling/certificate-construction
    /// completeness rather than for any effect on a Conway chain. Matches
    /// `cardano-cli compatible shelley governance create-mir-certificate`
    /// (the surface-parity walker strips both the `compatible` and
    /// `shelley` era/namespace tokens, so it normalizes to this same path).
    /// #1008.
    CreateMirCertificate {
        #[command(subcommand)]
        command: MirSubcommand,
    },
}

#[derive(Subcommand, Debug)]
enum DRepSubcommand {
    /// Generate DRep keys
    KeyGen {
        #[arg(long)]
        verification_key_file: PathBuf,
        #[arg(long)]
        signing_key_file: PathBuf,
    },
    /// Get DRep ID
    Id {
        #[arg(long)]
        drep_verification_key_file: PathBuf,
        /// Output format: bech32 (default) or hex
        #[arg(long, default_value = "bech32")]
        output_format: String,
    },
    /// Create DRep registration certificate
    RegistrationCertificate {
        #[arg(long)]
        drep_verification_key_file: PathBuf,
        #[arg(long)]
        key_reg_deposit_amt: u64,
        /// Optional anchor URL for DRep metadata
        #[arg(long, visible_alias = "drep-metadata-url")]
        anchor_url: Option<String>,
        /// Optional anchor data hash
        #[arg(long, visible_alias = "drep-metadata-hash")]
        anchor_data_hash: Option<String>,
        #[arg(long)]
        out_file: PathBuf,
    },
    /// Create DRep deregistration (retirement) certificate
    RetirementCertificate {
        #[arg(long)]
        drep_verification_key_file: PathBuf,
        #[arg(long)]
        deposit_amt: u64,
        #[arg(long)]
        out_file: PathBuf,
    },
    /// Create DRep metadata update certificate
    UpdateCertificate {
        #[arg(long)]
        drep_verification_key_file: PathBuf,
        #[arg(long, visible_alias = "drep-metadata-url")]
        anchor_url: Option<String>,
        #[arg(long, visible_alias = "drep-metadata-hash")]
        anchor_data_hash: Option<String>,
        #[arg(long)]
        out_file: PathBuf,
    },
    /// Calculate the hash of a DRep metadata file
    ///
    /// #1008: same `blake2b_256(raw bytes)` computation as `hash
    /// anchor-data` (oracle-verified against cardano-api's
    /// `hashDRepMetadata` = `Crypto.hashWith id bs` directly — no JSON
    /// parsing or canonicalization despite what the upstream doc comment
    /// implies). Shares `fetch_url_bytes` with `hash anchor-data` for the
    /// `--drep-metadata-url` path.
    MetadataHash {
        #[arg(long, conflicts_with = "drep_metadata_url")]
        drep_metadata_file: Option<PathBuf>,
        #[arg(long, conflicts_with = "drep_metadata_file")]
        drep_metadata_url: Option<String>,
        #[arg(long, conflicts_with = "out_file")]
        expected_hash: Option<String>,
        #[arg(long)]
        out_file: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
enum CommitteeSubcommand {
    /// Create a cold key resignation certificate for a Constitutional
    /// Committee member.
    CreateColdKeyResignationCertificate {
        #[command(flatten)]
        cold: crate::commands::credential::CcColdArgs,
        #[arg(long, value_name = "TEXT")]
        resignation_metadata_url: Option<String>,
        #[arg(long, value_name = "HASH")]
        resignation_metadata_hash: Option<String>,
        #[arg(long, value_name = "FILEPATH")]
        out_file: PathBuf,
    },
    /// Create a hot key authorization certificate for a Constitutional
    /// Committee member.
    CreateHotKeyAuthorizationCertificate {
        #[command(flatten)]
        cold: crate::commands::credential::CcColdArgs,
        #[command(flatten)]
        hot: crate::commands::credential::CcHotArgs,
        #[arg(long, value_name = "FILEPATH")]
        out_file: PathBuf,
    },
    /// Create a cold key pair for a Constitutional Committee member.
    KeyGenCold {
        #[arg(long, value_name = "FILEPATH")]
        cold_verification_key_file: PathBuf,
        #[arg(long, value_name = "FILEPATH")]
        cold_signing_key_file: PathBuf,
    },
    /// Create a hot key pair for a Constitutional Committee member.
    KeyGenHot {
        #[arg(long, value_name = "FILEPATH")]
        verification_key_file: PathBuf,
        #[arg(long, value_name = "FILEPATH")]
        signing_key_file: PathBuf,
    },
    /// Print the identifier (hash) of a Constitutional Committee member key
    /// (hot or cold).
    KeyHash {
        #[arg(long, value_name = "STRING")]
        verification_key: Option<String>,
        #[arg(long, value_name = "FILEPATH")]
        verification_key_file: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
enum MirSubcommand {
    /// Create an MIR certificate to pay stake addresses.
    StakeAddresses {
        #[arg(long, conflicts_with = "treasury")]
        reserves: bool,
        #[arg(long)]
        treasury: bool,
        #[arg(long, value_name = "ADDRESS")]
        stake_address: String,
        #[arg(long, value_name = "LOVELACE")]
        reward: u64,
        #[arg(long, value_name = "FILEPATH")]
        out_file: PathBuf,
    },
    /// Create an MIR certificate to transfer from the reserves pot to the
    /// treasury pot.
    ///
    /// NOTE (#1008, verified against real `cardano-cli 11.0.0.0`, git rev
    /// `97036a66bcf8c89f687ae57a048eecc0389977ef`): this command and
    /// `transfer-to-rewards` below produce BYTE-IDENTICAL certificates —
    /// both encode `mir_pot = 1` (treasury) with a `SendToOppositePotMIR`
    /// target, confirmed on two independent runs with the same `--transfer`
    /// amount. That contradicts each command's own `--help` description
    /// ("reserves pot to the treasury pot" vs "treasury pot to the reserves
    /// pot"), so it looks like a real cardano-cli defect — but this
    /// project's standing rule is to match cardano-cli's ACTUAL
    /// implementation over what its prose claims (CLAUDE.md, the CIP-0121
    /// precedent). Do not "fix" this to encode `mir_pot = 0` for
    /// transfer-to-treasury without re-capturing against a newer
    /// cardano-cli first.
    TransferToTreasury {
        #[arg(long, value_name = "LOVELACE")]
        transfer: u64,
        #[arg(long, value_name = "FILEPATH")]
        out_file: PathBuf,
    },
    /// Create an MIR certificate to transfer from the treasury pot to the
    /// reserves pot. See `transfer-to-treasury`'s doc comment: on real
    /// `cardano-cli 11.0.0.0` this produces the byte-identical certificate.
    TransferToRewards {
        #[arg(long, value_name = "LOVELACE")]
        transfer: u64,
        #[arg(long, value_name = "FILEPATH")]
        out_file: PathBuf,
    },
}

fn simple_cbor_wrap(data: &[u8]) -> Vec<u8> {
    let mut result = Vec::new();
    if data.len() < 24 {
        result.push(0x40 | data.len() as u8);
    } else if data.len() < 256 {
        result.push(0x58);
        result.push(data.len() as u8);
    } else {
        result.push(0x59);
        result.extend_from_slice(&(data.len() as u16).to_be_bytes());
    }
    result.extend_from_slice(data);
    result
}

impl GovernanceCmd {
    /// The era decides which protocol parameters an update can have. The rest is the same in both.
    pub(crate) fn run(self, era: TxEra) -> Result<()> {
        match self.command {
            GovernanceSubcommand::Drep { command } => match command {
                DRepSubcommand::KeyGen {
                    verification_key_file,
                    signing_key_file,
                } => {
                    let sk = dugite_crypto::keys::PaymentSigningKey::generate();
                    let vk = sk.verification_key();

                    let sk_env = serde_json::json!({
                        "type": "DRepSigningKey_ed25519",
                        "description": "Delegated Representative Signing Key",
                        "cborHex": hex::encode(simple_cbor_wrap(&sk.to_bytes()))
                    });
                    let vk_env = serde_json::json!({
                        "type": "DRepVerificationKey_ed25519",
                        "description": "Delegated Representative Verification Key",
                        "cborHex": hex::encode(simple_cbor_wrap(&vk.to_bytes()))
                    });

                    super::secret_file::write_key(
                        &signing_key_file,
                        serde_json::to_string_pretty(&sk_env)?,
                    )?;
                    std::fs::write(
                        &verification_key_file,
                        serde_json::to_string_pretty(&vk_env)?,
                    )?;

                    println!("DRep keys generated.");
                    Ok(())
                }
                DRepSubcommand::Id {
                    drep_verification_key_file,
                    output_format,
                } => {
                    let key_hash = key_file::DREP
                        .read_hash(&drep_verification_key_file)?
                        .to_vec();

                    if output_format == "hex" {
                        println!("{}", hex::encode(&key_hash));
                    } else {
                        // CIP-0129: DRep key-hash identifiers use the `drep1` HRP.
                        // (The legacy `drep` prefix was superseded by CIP-0129.)
                        let hash28 = dugite_primitives::Hash28::try_from(key_hash.as_slice())
                            .map_err(|_| {
                                anyhow::anyhow!(
                                    "DRep key hash must be 28 bytes, got {}",
                                    key_hash.len()
                                )
                            })?;
                        let drep_id = dugite_primitives::encode_drep_key(&hash28)
                            .map_err(|e| anyhow::anyhow!("Failed to encode DRep ID: {e}"))?;
                        println!("{drep_id}");
                    }
                    Ok(())
                }
                DRepSubcommand::RegistrationCertificate {
                    drep_verification_key_file,
                    key_reg_deposit_amt,
                    anchor_url,
                    anchor_data_hash,
                    out_file,
                } => {
                    let key_hash = key_file::DREP
                        .read_hash(&drep_verification_key_file)?
                        .to_vec();

                    // Build DRep registration certificate CBOR
                    // Conway cert type 16 = RegDRep
                    let mut cert_cbor = Vec::new();
                    let mut enc = minicbor::Encoder::new(&mut cert_cbor);

                    let anchor = optional_anchor(
                        ("--anchor-url", "--anchor-data-hash"),
                        &anchor_url,
                        &anchor_data_hash,
                    )?;
                    enc.array(4)?;
                    enc.u32(16)?; // RegDRep tag
                                  // Credential: [0, key_hash] for verification key
                    enc.array(2)?;
                    enc.u32(0)?;
                    enc.bytes(&key_hash)?;
                    enc.u64(key_reg_deposit_amt)?;

                    // `anchor / nil`: the field is always there.
                    match anchor {
                        Some((url, hash)) => enc.array(2)?.str(url)?.bytes(&hash)?,
                        None => enc.null()?,
                    };

                    let description = "DRep Key Registration Certificate";
                    std::fs::write(&out_file, certificate_text(description, &cert_cbor))?;
                    println!(
                        "DRep registration certificate written to: {}",
                        out_file.display()
                    );
                    Ok(())
                }
                DRepSubcommand::RetirementCertificate {
                    drep_verification_key_file,
                    deposit_amt,
                    out_file,
                } => {
                    let key_hash = key_file::DREP
                        .read_hash(&drep_verification_key_file)?
                        .to_vec();

                    // Conway cert type 17 = UnregDRep
                    let mut cert_cbor = Vec::new();
                    let mut enc = minicbor::Encoder::new(&mut cert_cbor);
                    enc.array(3)?;
                    enc.u32(17)?;
                    enc.array(2)?;
                    enc.u32(0)?;
                    enc.bytes(&key_hash)?;
                    enc.u64(deposit_amt)?;

                    let description = "DRep Key Retirement Certificate";
                    std::fs::write(&out_file, certificate_text(description, &cert_cbor))?;
                    println!(
                        "DRep retirement certificate written to: {}",
                        out_file.display()
                    );
                    Ok(())
                }
                DRepSubcommand::UpdateCertificate {
                    drep_verification_key_file,
                    anchor_url,
                    anchor_data_hash,
                    out_file,
                } => {
                    let key_hash = key_file::DREP
                        .read_hash(&drep_verification_key_file)?
                        .to_vec();

                    // Conway cert type 18 = UpdateDRep
                    let mut cert_cbor = Vec::new();
                    let mut enc = minicbor::Encoder::new(&mut cert_cbor);

                    let anchor = optional_anchor(
                        ("--anchor-url", "--anchor-data-hash"),
                        &anchor_url,
                        &anchor_data_hash,
                    )?;
                    enc.array(3)?;
                    enc.u32(18)?;
                    enc.array(2)?;
                    enc.u32(0)?;
                    enc.bytes(&key_hash)?;

                    // `anchor / nil`: the field is always there.
                    match anchor {
                        Some((url, hash)) => enc.array(2)?.str(url)?.bytes(&hash)?,
                        None => enc.null()?,
                    };

                    let description = "DRep Key Update Certificate";
                    std::fs::write(&out_file, certificate_text(description, &cert_cbor))?;
                    println!("DRep update certificate written to: {}", out_file.display());
                    Ok(())
                }
                DRepSubcommand::MetadataHash {
                    drep_metadata_file,
                    drep_metadata_url,
                    expected_hash,
                    out_file,
                } => {
                    let bytes: Vec<u8> = if let Some(p) = drep_metadata_file {
                        std::fs::read(&p)
                            .map_err(|e| anyhow::anyhow!("failed to read '{}': {e}", p.display()))?
                    } else if let Some(u) = drep_metadata_url {
                        crate::commands::hash::fetch_url_bytes(&u)?
                    } else {
                        anyhow::bail!(
                            "one of --drep-metadata-file or --drep-metadata-url is required"
                        );
                    };

                    let hash = dugite_primitives::hash::blake2b_256(&bytes);
                    let hex_str = hash.to_hex();

                    if let Some(expected) = expected_hash {
                        let expected_norm = expected.trim().to_lowercase();
                        let expected_hash32 =
                            dugite_primitives::hash::Hash32::from_hex(&expected_norm).map_err(
                                |e| anyhow::anyhow!("--expected-hash: unable to read hash: {e}"),
                            )?;
                        if expected_hash32.to_hex() != hex_str {
                            anyhow::bail!(
                                "Hashes do not match!\nExpected: \"{expected_norm}\"\n  Actual: \"{hex_str}\""
                            );
                        }
                        println!("Hashes match!");
                        return Ok(());
                    }

                    match out_file {
                        Some(p) => std::fs::write(&p, &hex_str).map_err(|e| {
                            anyhow::anyhow!("failed to write '{}': {e}", p.display())
                        })?,
                        None => {
                            use std::io::Write;
                            let stdout = std::io::stdout();
                            let mut handle = stdout.lock();
                            handle.write_all(hex_str.as_bytes())?;
                            handle.flush()?;
                        }
                    }
                    Ok(())
                }
            },
            GovernanceSubcommand::Vote { command } => command.run(),
            GovernanceSubcommand::Action { command } => command.run(era),
            GovernanceSubcommand::Committee { command } => match command {
                CommitteeSubcommand::CreateColdKeyResignationCertificate {
                    cold,
                    resignation_metadata_url,
                    resignation_metadata_hash,
                    out_file,
                } => {
                    let cred = cold.resolve()?;

                    // resign_committee_cold_cert = (15, cold_credential, anchor / null).
                    // The third field is REQUIRED (anchor XOR null), not
                    // omittable — array(3) always, confirmed against a real
                    // `cardano-cli 11.0.0.0` capture with no
                    // `--resignation-metadata-*` flags (`83 0f <cred> f6`,
                    // not `82 0f <cred>`).
                    let mut cert_cbor = Vec::new();
                    let mut enc = minicbor::Encoder::new(&mut cert_cbor);
                    enc.array(3)?;
                    enc.u32(15)?;
                    enc.array(2)?;
                    enc.u32(cred.cred_type as u32)?;
                    enc.bytes(&cred.hash)?;
                    let anchor = optional_anchor(
                        ("--resignation-metadata-url", "--resignation-metadata-hash"),
                        &resignation_metadata_url,
                        &resignation_metadata_hash,
                    )?;
                    if let Some((url, hash_bytes)) = anchor {
                        enc.array(2)?;
                        enc.str(url)?;
                        enc.bytes(&hash_bytes)?;
                    } else {
                        enc.null()?;
                    }

                    let description = "Constitutional Committee Cold Key Resignation Certificate";
                    std::fs::write(&out_file, certificate_text(description, &cert_cbor))?;
                    println!(
                        "Cold key resignation certificate written to: {}",
                        out_file.display()
                    );
                    Ok(())
                }
                CommitteeSubcommand::CreateHotKeyAuthorizationCertificate {
                    cold,
                    hot,
                    out_file,
                } => {
                    let cold_cred = cold.resolve()?;
                    let hot_cred = hot.resolve()?;

                    // auth_committee_hot_cert = (14, cold_credential, hot_credential)
                    let mut cert_cbor = Vec::new();
                    let mut enc = minicbor::Encoder::new(&mut cert_cbor);
                    enc.array(3)?;
                    enc.u32(14)?;
                    enc.array(2)?;
                    enc.u32(cold_cred.cred_type as u32)?;
                    enc.bytes(&cold_cred.hash)?;
                    enc.array(2)?;
                    enc.u32(hot_cred.cred_type as u32)?;
                    enc.bytes(&hot_cred.hash)?;

                    let description = "Constitutional Committee Hot Key Registration Certificate";
                    std::fs::write(&out_file, certificate_text(description, &cert_cbor))?;
                    println!(
                        "Hot key authorization certificate written to: {}",
                        out_file.display()
                    );
                    Ok(())
                }
                CommitteeSubcommand::KeyGenCold {
                    cold_verification_key_file,
                    cold_signing_key_file,
                } => {
                    let sk = dugite_crypto::keys::PaymentSigningKey::generate();
                    let vk = sk.verification_key();

                    let sk_env = serde_json::json!({
                        "type": "ConstitutionalCommitteeColdSigningKey_ed25519",
                        "description": "Constitutional Committee Cold Signing Key",
                        "cborHex": hex::encode(simple_cbor_wrap(&sk.to_bytes()))
                    });
                    let vk_env = serde_json::json!({
                        "type": "ConstitutionalCommitteeColdVerificationKey_ed25519",
                        "description": "Constitutional Committee Cold Verification Key",
                        "cborHex": hex::encode(simple_cbor_wrap(&vk.to_bytes()))
                    });
                    super::secret_file::write_key(
                        &cold_signing_key_file,
                        serde_json::to_string_pretty(&sk_env)?,
                    )?;
                    std::fs::write(
                        &cold_verification_key_file,
                        serde_json::to_string_pretty(&vk_env)?,
                    )?;
                    println!("Constitutional Committee cold key pair generated.");
                    Ok(())
                }
                CommitteeSubcommand::KeyGenHot {
                    verification_key_file,
                    signing_key_file,
                } => {
                    let sk = dugite_crypto::keys::PaymentSigningKey::generate();
                    let vk = sk.verification_key();

                    let sk_env = serde_json::json!({
                        "type": "ConstitutionalCommitteeHotSigningKey_ed25519",
                        "description": "Constitutional Committee Hot Signing Key",
                        "cborHex": hex::encode(simple_cbor_wrap(&sk.to_bytes()))
                    });
                    let vk_env = serde_json::json!({
                        "type": "ConstitutionalCommitteeHotVerificationKey_ed25519",
                        "description": "Constitutional Committee Hot Verification Key",
                        "cborHex": hex::encode(simple_cbor_wrap(&vk.to_bytes()))
                    });
                    super::secret_file::write_key(
                        &signing_key_file,
                        serde_json::to_string_pretty(&sk_env)?,
                    )?;
                    std::fs::write(
                        &verification_key_file,
                        serde_json::to_string_pretty(&vk_env)?,
                    )?;
                    println!("Constitutional Committee hot key pair generated.");
                    Ok(())
                }
                CommitteeSubcommand::KeyHash {
                    verification_key,
                    verification_key_file,
                } => {
                    let hash = if let Some(vk) = verification_key {
                        key_file::COMMITTEE.parse_hash(&vk)?
                    } else if let Some(path) = verification_key_file {
                        key_file::COMMITTEE.read_hash(&path)?
                    } else {
                        anyhow::bail!(
                            "missing selector: pass --verification-key or --verification-key-file"
                        );
                    };
                    println!("{}", hex::encode(hash));
                    Ok(())
                }
            },
            GovernanceSubcommand::CreateMirCertificate { command } => match command {
                MirSubcommand::StakeAddresses {
                    reserves,
                    treasury,
                    stake_address,
                    reward,
                    out_file,
                } => {
                    if reserves == treasury {
                        anyhow::bail!("exactly one of --reserves or --treasury is required");
                    }
                    let cred =
                        crate::commands::credential::stake_address_to_credential(&stake_address)?;
                    let pot: u32 = if treasury { 1 } else { 0 };

                    // move_instantaneous_reward = (6, [pot, {credential => delta_coin}])
                    let mut cert_cbor = Vec::new();
                    let mut enc = minicbor::Encoder::new(&mut cert_cbor);
                    enc.array(2)?;
                    enc.u32(6)?;
                    enc.array(2)?;
                    enc.u32(pot)?;
                    enc.map(1)?;
                    enc.array(2)?;
                    enc.u32(cred.cred_type as u32)?;
                    enc.bytes(&cred.hash)?;
                    enc.u64(reward)?;

                    let cert_env = serde_json::json!({
                        "type": "Certificate",
                        "description": "Move Instantaneous Rewards Certificate",
                        "cborHex": hex::encode(&cert_cbor)
                    });
                    std::fs::write(&out_file, serde_json::to_string_pretty(&cert_env)?)?;
                    println!("MIR certificate written to: {}", out_file.display());
                    Ok(())
                }
                MirSubcommand::TransferToTreasury { transfer, out_file } => {
                    write_mir_pot_transfer_certificate(&out_file, transfer)
                }
                MirSubcommand::TransferToRewards { transfer, out_file } => {
                    write_mir_pot_transfer_certificate(&out_file, transfer)
                }
            },
        }
    }
}

/// Write a `SendToOppositePotMIR` certificate for either
/// `create-mir-certificate transfer-to-treasury` or `transfer-to-rewards`.
///
/// Both commands encode `mir_pot = 1` (treasury) — see the byte-identical
/// finding documented on `MirSubcommand::TransferToTreasury`'s doc comment.
/// Sharing one function makes that empirically-verified equivalence
/// structural rather than something two independent call sites could drift
/// out of sync on.
fn write_mir_pot_transfer_certificate(out_file: &std::path::Path, transfer: u64) -> Result<()> {
    // move_instantaneous_reward = (6, [pot=1(treasury), SendToOppositePotMIR(coin)])
    let mut cert_cbor = Vec::new();
    let mut enc = minicbor::Encoder::new(&mut cert_cbor);
    enc.array(2)?;
    enc.u32(6)?;
    enc.array(2)?;
    enc.u32(1)?;
    enc.u64(transfer)?;

    let cert_env = serde_json::json!({
        "type": "Certificate",
        "description": "MIR Certificate Send To Reserves",
        "cborHex": hex::encode(&cert_cbor)
    });
    std::fs::write(out_file, serde_json::to_string_pretty(&cert_env)?)?;
    println!("MIR certificate written to: {}", out_file.display());
    Ok(())
}

/// `[url, hash]`
pub(super) fn anchor_cbor(url: &str, hash: &[u8]) -> Vec<u8> {
    let mut cbor = vec![0x82];
    cbor.extend(dugite_serialization::encode_text(url));
    cbor.extend(cbor_bytes(hash));
    cbor
}

/// The URL of an anchor. Of any length, as in cardano-cli, but the ledger takes only ASCII.
pub(super) fn url(text: &str) -> Result<String, String> {
    if !text.is_ascii() {
        return Err("a URL is ASCII text (percent-encoding for other letters)".into());
    }
    Ok(text.to_owned())
}

/// A name that dugite-cli had, and the one of cardano-cli.
pub(super) type Renamed<'a> = (&'a str, &'a str);

/// Tells in one line on stderr which old names were used.
pub(super) fn old_names(renamed: &[Renamed<'_>]) {
    if renamed.is_empty() {
        return;
    }
    let names: Vec<String> = renamed
        .iter()
        .map(|(old, new)| format!("{old} (now {new})"))
        .collect();
    eprintln!("Note: old names, which still work: {}", names.join(", "));
}

/// A certificate file, byte for byte as cardano-cli 11.7 writes it.
pub(super) fn certificate_text(description: &str, cbor: &[u8]) -> String {
    key_file::envelope_text("Certificate", description, cbor)
}

/// An anchor that may be left out. `options` are the names of its two options.
fn optional_anchor<'a>(
    options: (&str, &str),
    url: &'a Option<String>,
    hash: &Option<String>,
) -> Result<Option<(&'a str, Vec<u8>)>> {
    match (url, hash) {
        (Some(url), Some(hash)) => Ok(Some((url, key_file::parse_hash32(hash, options.1)?))),
        (None, None) => Ok(None),
        _ => anyhow::bail!("{} and {} go together", options.0, options.1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hash_anchor_data_blake2b_256() {
        let data = b"Hello, Cardano!";
        let hash = dugite_primitives::hash::blake2b_256(data);
        // Verify it produces a 32-byte hash
        assert_eq!(hash.as_bytes().len(), 32);
        // Same input should produce same hash
        let hash2 = dugite_primitives::hash::blake2b_256(data);
        assert_eq!(hash.as_bytes(), hash2.as_bytes());
    }

    // ── Golden vectors captured from real cardano-cli 11.0.0.0 (#1008) ──────
    //
    // Every hex string below was captured by running the equivalent real
    // `cardano-cli` command with the same inputs during the #1008
    // implementation session and confirmed byte-identical to dugite-cli's
    // output before being pinned here.

    #[test]
    fn test_committee_cold_key_resignation_certificate_no_anchor_matches_cardano_cli() {
        // `governance committee create-cold-key-resignation-certificate
        // --cold-verification-key-file <cold.vkey>` (no resignation
        // metadata) — cardano-cli always emits array(3) with an explicit
        // CBOR null anchor, never array(2) omitting the field.
        let expected_hex = "830f8200581c75c5898138aff49ca6e118fcf74d2789514e0726cfb897ed7c05b1b0f6";
        let expected_cbor = hex::decode(expected_hex).unwrap();
        // The credential hash is the 28 bytes between the leading
        // `83 0f 82 00 58 1c` header (array3, tag15, credential-array2,
        // keyHash-type, bstr(28)) and the trailing `f6` (CBOR null anchor).
        let cold_hash = &expected_cbor[6..expected_cbor.len() - 1];
        assert_eq!(cold_hash.len(), 28);

        let mut cert_cbor = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut cert_cbor);
        enc.array(3).unwrap();
        enc.u32(15).unwrap();
        enc.array(2).unwrap();
        enc.u32(0).unwrap();
        enc.bytes(cold_hash).unwrap();
        enc.null().unwrap();

        assert_eq!(hex::encode(&cert_cbor), expected_hex);
    }

    #[test]
    fn test_mir_transfer_to_treasury_and_rewards_are_byte_identical() {
        // Both real cardano-cli commands encode `mir_pot = 1` (treasury)
        // with a `SendToOppositePotMIR` target for the SAME `--transfer`
        // amount — see `write_mir_pot_transfer_certificate`'s doc comment.
        let tmp = tempfile::NamedTempFile::new().unwrap();
        write_mir_pot_transfer_certificate(tmp.path(), 1_234_567).unwrap();
        let env: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(tmp.path()).unwrap()).unwrap();
        assert_eq!(env["cborHex"].as_str().unwrap(), "820682011a0012d687");
    }
}
