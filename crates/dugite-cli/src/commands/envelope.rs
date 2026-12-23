//! The network options that several commands share. Key files are read in `key_file`.

use anyhow::{bail, Result};

/// The network magic of mainnet.
pub const MAINNET_MAGIC: u64 = 764_824_073;

/// The network of a command that talks to a node: cardano-cli's
/// `(--mainnet | --testnet-magic NATURAL)`.
#[derive(clap::Args, Debug, Clone)]
pub struct NodeNetwork {
    /// Use the mainnet magic id. Overrides the CARDANO_NODE_NETWORK_ID environment variable
    #[arg(long, conflicts_with = "testnet_magic")]
    mainnet: bool,
    /// Specify a testnet magic id. Overrides the CARDANO_NODE_NETWORK_ID environment variable
    #[arg(long, value_name = "NATURAL")]
    testnet_magic: Option<u64>,
}

impl NodeNetwork {
    /// The testnet magic of the options, else of `CARDANO_NODE_NETWORK_ID` (`mainnet` or a
    /// number); `None` is mainnet. With neither it is an error, as in cardano-cli 11.7: a silent
    /// mainnet would be the wrong network for every testnet command.
    pub fn testnet_magic(&self) -> Result<Option<u64>> {
        if self.mainnet {
            return Ok(None);
        }
        if self.testnet_magic.is_some() {
            return Ok(self.testnet_magic);
        }
        match std::env::var("CARDANO_NODE_NETWORK_ID") {
            Ok(v) if v == "mainnet" => Ok(None),
            Ok(v) => v.trim().parse().map(Some).map_err(|_| {
                anyhow::anyhow!(
                    "The network id specified in CARDANO_NODE_NETWORK_ID is invalid: {v}\n\
                     It should be either 'mainnet' or a number."
                )
            }),
            Err(std::env::VarError::NotPresent) => bail!(
                "Missing: (--mainnet | --testnet-magic NATURAL), or the environment variable \
                 CARDANO_NODE_NETWORK_ID"
            ),
            Err(error) => bail!("CARDANO_NODE_NETWORK_ID: {error}"),
        }
    }

    /// The magic for the handshake with the node.
    pub fn magic(&self) -> Result<u64> {
        Ok(self.testnet_magic()?.unwrap_or(MAINNET_MAGIC))
    }
}

/// Resolve the target network the way cardano-cli does (#935 item 1).
///
/// cardano-cli takes `--mainnet | --testnet-magic NATURAL` (mutually
/// exclusive, one required) and, when neither is given, falls back to the
/// `CARDANO_NODE_NETWORK_ID` environment variable (`mainnet` or a magic
/// number). dugite additionally keeps its own `--network mainnet|testnet`
/// string flag, which has no cardano-cli counterpart.
///
/// Precedence: explicit flags first, then `--network`, then the environment
/// variable, then mainnet. A typo in any explicit source is a hard error —
/// never a silent testnet fallback (the #934 regression).
pub fn resolve_network(
    mainnet: bool,
    testnet_magic: Option<u32>,
    network: Option<&str>,
) -> Result<dugite_primitives::network::NetworkId> {
    use dugite_primitives::network::NetworkId;

    if mainnet && testnet_magic.is_some() {
        bail!("--mainnet and --testnet-magic are mutually exclusive");
    }
    if mainnet {
        return Ok(NetworkId::Mainnet);
    }
    if testnet_magic.is_some() {
        return Ok(NetworkId::Testnet);
    }

    if let Some(n) = network {
        return match n {
            "mainnet" => Ok(NetworkId::Mainnet),
            "testnet" | "testnet-magic" => Ok(NetworkId::Testnet),
            other => bail!(
                "invalid --network value \"{other}\": accepted values are \
                 \"mainnet\" and \"testnet\" (synonym: \"testnet-magic\")"
            ),
        };
    }

    match std::env::var("CARDANO_NODE_NETWORK_ID") {
        Ok(v) if v == "mainnet" => Ok(NetworkId::Mainnet),
        Ok(v) if v.parse::<u32>().is_ok() => Ok(NetworkId::Testnet),
        Ok(v) => bail!(
            "invalid CARDANO_NODE_NETWORK_ID value \"{v}\": expected \"mainnet\" \
             or a testnet magic number"
        ),
        Err(_) => Ok(NetworkId::Mainnet),
    }
}

#[cfg(test)]
mod network_tests {
    use super::*;
    use dugite_primitives::network::NetworkId;

    /// Guard: these tests mutate a process-global env var.
    fn with_env<T>(value: Option<&str>, f: impl FnOnce() -> T) -> T {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var("CARDANO_NODE_NETWORK_ID").ok();
        match value {
            Some(v) => std::env::set_var("CARDANO_NODE_NETWORK_ID", v),
            None => std::env::remove_var("CARDANO_NODE_NETWORK_ID"),
        }
        let out = f();
        match prev {
            Some(v) => std::env::set_var("CARDANO_NODE_NETWORK_ID", v),
            None => std::env::remove_var("CARDANO_NODE_NETWORK_ID"),
        }
        out
    }

    #[test]
    fn explicit_flags_win() {
        assert_eq!(
            resolve_network(true, None, None).unwrap(),
            NetworkId::Mainnet
        );
        assert_eq!(
            resolve_network(false, Some(2), None).unwrap(),
            NetworkId::Testnet
        );
        assert!(resolve_network(true, Some(2), None).is_err());
    }

    #[test]
    fn network_string_is_honoured_and_typos_hard_error() {
        assert_eq!(
            resolve_network(false, None, Some("mainnet")).unwrap(),
            NetworkId::Mainnet
        );
        assert_eq!(
            resolve_network(false, None, Some("testnet")).unwrap(),
            NetworkId::Testnet
        );
        // #934: a typo must never silently become testnet.
        assert!(resolve_network(false, None, Some("mainnnet")).is_err());
    }

    #[test]
    fn env_var_is_the_fallback_and_flags_override_it() {
        with_env(Some("2"), || {
            assert_eq!(
                resolve_network(false, None, None).unwrap(),
                NetworkId::Testnet,
                "CARDANO_NODE_NETWORK_ID=2 must select testnet"
            );
            // An explicit flag outranks the environment.
            assert_eq!(
                resolve_network(true, None, None).unwrap(),
                NetworkId::Mainnet
            );
        });
        with_env(Some("mainnet"), || {
            assert_eq!(
                resolve_network(false, None, None).unwrap(),
                NetworkId::Mainnet
            );
        });
        with_env(Some("not-a-network"), || {
            assert!(resolve_network(false, None, None).is_err());
        });
        with_env(None, || {
            assert_eq!(
                resolve_network(false, None, None).unwrap(),
                NetworkId::Mainnet,
                "no flags and no env => mainnet"
            );
        });
    }
}
