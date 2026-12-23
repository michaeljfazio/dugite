//! Shared credential/key-selector resolution helpers.
//!
//! cardano-cli 11 repeats a handful of selector shapes across many
//! subcommands: "give me a stake credential" (verification key / file / hash
//! / script hash / script file / bech32 address), "give me a pool ID"
//! (verification key / extended verification key / cold key file / bech32 or
//! hex pool id), and "give me a DRep" (script hash / verification key / file
//! / key hash / always-abstain / always-no-confidence). Centralising the
//! resolution here means every new #1008 shim (stake-address combined certs,
//! governance committee certs, MIR certs) decodes these the same way instead
//! of re-deriving five ad-hoc branches per command.

use super::key_file::{self, parse_hash28, KeyKind};
use super::script_file::Script;
use anyhow::Result;
use clap::Args;
use std::path::{Path, PathBuf};

/// A resolved credential: key-hash or script-hash, 28 bytes either way.
/// `cred_type` follows the Shelley/Conway `stake_credential` discriminator:
/// 0 = key hash, 1 = script hash.
pub(crate) struct ResolvedCredential {
    pub cred_type: u8,
    pub hash: Vec<u8>,
}

/// Resolve the common 5-way selector: `--*-verification-key STRING`,
/// `--*-verification-key-file FILEPATH`, a key-hash flag (`key_hash_flag`: cardano-cli spells it
/// `--*-key-hash` in some families and `--*-verification-key-hash` in others), `--*-script-hash
/// HASH`, `--*-script-file FILEPATH`. Exactly one of the five `Option`s must be `Some`; `kind` is
/// the kind of key that the family takes, `label` names it in error messages (`"--stake-"`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_credential_5way(
    kind: &KeyKind,
    verification_key: Option<&str>,
    verification_key_file: Option<&Path>,
    key_hash: Option<&str>,
    script_hash: Option<&str>,
    script_file: Option<&Path>,
    label: &str,
    key_hash_flag: &str,
) -> Result<ResolvedCredential> {
    let (cred_type, hash) = if let Some(vk) = verification_key {
        (0, kind.parse_hash(vk)?.to_vec())
    } else if let Some(path) = verification_key_file {
        (0, kind.read_hash(path)?.to_vec())
    } else if let Some(hash) = key_hash {
        (0, parse_hash28(hash, None, key_hash_flag)?)
    } else if let Some(hash) = script_hash {
        (1, parse_hash28(hash, None, &format!("{label}script-hash"))?)
    } else if let Some(path) = script_file {
        (1, Script::read(path)?.hash().to_vec())
    } else {
        anyhow::bail!(
            "missing selector: pass one of {label}verification-key, {label}verification-key-file, \
             {key_hash_flag}, {label}script-hash, or {label}script-file"
        );
    };
    Ok(ResolvedCredential { cred_type, hash })
}

/// The credential of a stake address, and of no other address.
pub(crate) fn stake_address_to_credential(addr: &str) -> Result<ResolvedCredential> {
    let address = super::stake_address_info::StakeAddress::parse(addr)?;
    Ok(ResolvedCredential {
        cred_type: address.is_script.into(),
        hash: address.hash.to_vec(),
    })
}

/// Resolve a stake pool ID from cardano-cli's 4-way selector:
/// `--stake-pool-verification-key`, `--stake-pool-verification-extended-key`,
/// `--cold-verification-key-file`, `--stake-pool-id` (bech32 `pool1…` or hex).
/// Always a 28-byte key hash — pools have no script variant.
pub(crate) fn resolve_pool_id(
    verification_key: Option<&str>,
    verification_extended_key: Option<&str>,
    cold_verification_key_file: Option<&Path>,
    stake_pool_id: Option<&str>,
) -> Result<Vec<u8>> {
    if let Some(vk) = verification_key {
        return Ok(key_file::POOL.parse_hash(vk)?.to_vec());
    }
    if let Some(vk) = verification_extended_key {
        return Ok(key_file::POOL_EXTENDED.parse_hash(vk)?.to_vec());
    }
    if let Some(path) = cold_verification_key_file {
        return Ok(key_file::POOL.read_hash(path)?.to_vec());
    }
    if let Some(id) = stake_pool_id {
        return parse_pool_id(id);
    }
    anyhow::bail!(
        "missing selector: pass one of --stake-pool-verification-key, \
         --stake-pool-verification-extended-key, --cold-verification-key-file, \
         or --stake-pool-id"
    );
}

/// `--stake-pool-id`: bech32 `pool1...` or hex.
pub(crate) fn parse_pool_id(id: &str) -> Result<Vec<u8>> {
    parse_hash28(id, Some("pool"), "--stake-pool-id")
}

/// A resolved DRep target for a vote-delegation/vote-cert CBOR `drep` arm.
pub(crate) enum DRepSelector {
    Key(Vec<u8>),
    Script(Vec<u8>),
    AlwaysAbstain,
    AlwaysNoConfidence,
}

impl DRepSelector {
    /// Encode the `drep` CBOR arm: `[0, hash]` key / `[1, hash]` script /
    /// `[2]` abstain / `[3]` no-confidence.
    pub(crate) fn encode(&self, enc: &mut minicbor::Encoder<&mut Vec<u8>>) -> Result<()> {
        match self {
            DRepSelector::Key(h) => {
                enc.array(2)?;
                enc.u32(0)?;
                enc.bytes(h)?;
            }
            DRepSelector::Script(h) => {
                enc.array(2)?;
                enc.u32(1)?;
                enc.bytes(h)?;
            }
            DRepSelector::AlwaysAbstain => {
                enc.array(1)?;
                enc.u32(2)?;
            }
            DRepSelector::AlwaysNoConfidence => {
                enc.array(1)?;
                enc.u32(3)?;
            }
        }
        Ok(())
    }
}

/// Resolve cardano-cli's DRep selector: `--drep-script-hash`,
/// `--drep-verification-key`, `--drep-verification-key-file`,
/// `--drep-key-hash`, `--always-abstain`, `--always-no-confidence`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_drep_selector(
    drep_script_hash: Option<&str>,
    drep_verification_key: Option<&str>,
    drep_verification_key_file: Option<&Path>,
    drep_key_hash: Option<&str>,
    always_abstain: bool,
    always_no_confidence: bool,
) -> Result<DRepSelector> {
    if always_abstain {
        return Ok(DRepSelector::AlwaysAbstain);
    }
    if always_no_confidence {
        return Ok(DRepSelector::AlwaysNoConfidence);
    }
    if let Some(h) = drep_script_hash {
        return Ok(DRepSelector::Script(parse_hash28(
            h,
            None,
            "--drep-script-hash",
        )?));
    }
    if let Some(vk) = drep_verification_key {
        return Ok(DRepSelector::Key(key_file::DREP.parse_hash(vk)?.to_vec()));
    }
    if let Some(path) = drep_verification_key_file {
        return Ok(DRepSelector::Key(key_file::DREP.read_hash(path)?.to_vec()));
    }
    if let Some(h) = drep_key_hash {
        return Ok(DRepSelector::Key(parse_drep_key_hash(h)?));
    }
    anyhow::bail!(
        "missing DRep selector: pass --drep-script-hash, --drep-verification-key, \
         --drep-verification-key-file, --drep-key-hash, --always-abstain, \
         or --always-no-confidence"
    );
}

/// `--drep-key-hash`: bech32 `drep1...` of the bare 28 bytes, or hex.
pub(crate) fn parse_drep_key_hash(hash: &str) -> Result<Vec<u8>> {
    parse_hash28(hash, Some("drep"), "--drep-key-hash")
}

/// The 5-way Constitutional Committee COLD credential selector cardano-cli
/// repeats across `governance committee create-cold-key-resignation-certificate`,
/// `governance committee create-hot-key-authorization-certificate`, and
/// `governance vote create`'s CC-voter arm.
#[derive(Args, Debug)]
pub(crate) struct CcColdArgs {
    #[arg(long = "cold-verification-key", value_name = "STRING")]
    pub(crate) cold_verification_key: Option<String>,
    #[arg(long = "cold-verification-key-file", value_name = "FILEPATH")]
    pub(crate) cold_verification_key_file: Option<PathBuf>,
    #[arg(long = "cold-verification-key-hash", value_name = "STRING")]
    pub(crate) cold_verification_key_hash: Option<String>,
    #[arg(long = "cold-script-hash", value_name = "HASH")]
    pub(crate) cold_script_hash: Option<String>,
    #[arg(long = "cold-script-file", value_name = "FILEPATH")]
    pub(crate) cold_script_file: Option<PathBuf>,
}

impl CcColdArgs {
    pub(crate) fn resolve(&self) -> Result<ResolvedCredential> {
        resolve_credential_5way(
            &key_file::CC_COLD,
            self.cold_verification_key.as_deref(),
            self.cold_verification_key_file.as_deref(),
            self.cold_verification_key_hash.as_deref(),
            self.cold_script_hash.as_deref(),
            self.cold_script_file.as_deref(),
            "--cold-",
            "--cold-verification-key-hash",
        )
    }
}

/// The 5-way Constitutional Committee HOT credential selector, mirroring
/// [`CcColdArgs`] with the `--hot-*` flag family.
#[derive(Args, Debug)]
pub(crate) struct CcHotArgs {
    #[arg(long = "hot-verification-key", value_name = "STRING")]
    pub(crate) hot_verification_key: Option<String>,
    #[arg(long = "hot-verification-key-file", value_name = "FILEPATH")]
    pub(crate) hot_verification_key_file: Option<PathBuf>,
    #[arg(long = "hot-verification-key-hash", value_name = "STRING")]
    pub(crate) hot_verification_key_hash: Option<String>,
    #[arg(long = "hot-script-hash", value_name = "HASH")]
    pub(crate) hot_script_hash: Option<String>,
    #[arg(long = "hot-script-file", value_name = "FILEPATH")]
    pub(crate) hot_script_file: Option<PathBuf>,
}

impl CcHotArgs {
    pub(crate) fn resolve(&self) -> Result<ResolvedCredential> {
        resolve_credential_5way(
            &key_file::CC_HOT,
            self.hot_verification_key.as_deref(),
            self.hot_verification_key_file.as_deref(),
            self.hot_verification_key_hash.as_deref(),
            self.hot_script_hash.as_deref(),
            self.hot_script_file.as_deref(),
            "--hot-",
            "--hot-verification-key-hash",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stake_address_to_credential_key_vs_script() {
        // Testnet key-hash reward address: header 0xe0.
        let mut key_addr = vec![0xe0u8];
        key_addr.extend_from_slice(&[0x11; 28]);
        let hrp = bech32::Hrp::parse("stake_test").unwrap();
        let encoded = bech32::encode::<bech32::Bech32>(hrp, &key_addr).unwrap();
        let resolved = stake_address_to_credential(&encoded).unwrap();
        assert_eq!(resolved.cred_type, 0);
        assert_eq!(resolved.hash, vec![0x11; 28]);

        // Testnet script-hash reward address: header 0xf0.
        let mut script_addr = vec![0xf0u8];
        script_addr.extend_from_slice(&[0x22; 28]);
        let encoded = bech32::encode::<bech32::Bech32>(hrp, &script_addr).unwrap();
        let resolved = stake_address_to_credential(&encoded).unwrap();
        assert_eq!(resolved.cred_type, 1);
        assert_eq!(resolved.hash, vec![0x22; 28]);
    }

    #[test]
    fn test_resolve_drep_selector_abstain_and_no_confidence() {
        let sel = resolve_drep_selector(None, None, None, None, true, false).unwrap();
        assert!(matches!(sel, DRepSelector::AlwaysAbstain));
        let sel = resolve_drep_selector(None, None, None, None, false, true).unwrap();
        assert!(matches!(sel, DRepSelector::AlwaysNoConfidence));
    }

    #[test]
    fn test_resolve_drep_selector_key_hash() {
        let hash_hex = hex::encode([0x33u8; 28]);
        let sel = resolve_drep_selector(None, None, None, Some(&hash_hex), false, false).unwrap();
        match sel {
            DRepSelector::Key(h) => assert_eq!(h, vec![0x33; 28]),
            _ => panic!("expected Key"),
        }
    }

    #[test]
    fn test_resolve_pool_id_hex_and_bech32() {
        let hex_id = hex::encode([0x44u8; 28]);
        let bytes = resolve_pool_id(None, None, None, Some(&hex_id)).unwrap();
        assert_eq!(bytes, vec![0x44; 28]);

        let hrp = bech32::Hrp::parse("pool").unwrap();
        let encoded = bech32::encode::<bech32::Bech32>(hrp, &[0x55; 28]).unwrap();
        let bytes = resolve_pool_id(None, None, None, Some(&encoded)).unwrap();
        assert_eq!(bytes, vec![0x55; 28]);
    }
}
