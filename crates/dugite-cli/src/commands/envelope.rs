//! The network and socket options that several commands share. Key files are read in `key_file`.

use anyhow::{bail, Context, Result};
use dugite_primitives::network::NetworkId;
use std::path::PathBuf;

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
    #[arg(long, value_name = "NATURAL", value_parser = clap::value_parser!(u64).range(..=0xffff_ffff))]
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

    /// The network in an address. As in cardano-cli, `--testnet-magic` is a testnet, whatever the
    /// number.
    pub fn id(&self) -> Result<NetworkId> {
        Ok(match self.testnet_magic()? {
            None => NetworkId::Mainnet,
            Some(_) => NetworkId::Testnet,
        })
    }

    /// The magic for the handshake with the node.
    pub fn magic(&self) -> Result<u64> {
        Ok(self.testnet_magic()?.unwrap_or(MAINNET_MAGIC))
    }
}

/// The socket of the node: cardano-cli's `--socket-path`, else `CARDANO_NODE_SOCKET_PATH`
/// (cardano-cli 11.7.0.0 EraBased/Common/Option.hs `pSocketPath`).
#[derive(clap::Args, Debug, Clone)]
pub struct NodeSocket {
    /// Path to the node socket. Overrides the CARDANO_NODE_SOCKET_PATH environment variable
    #[arg(long, value_name = "SOCKET_PATH")]
    socket_path: Option<PathBuf>,
}

impl NodeSocket {
    /// The value of the option alone, for a command that needs no node.
    pub fn option(&self) -> Option<PathBuf> {
        self.socket_path.clone()
    }

    /// The path, if the option or the variable gives one.
    pub fn known(&self) -> Option<PathBuf> {
        let variable = || std::env::var_os("CARDANO_NODE_SOCKET_PATH").map(PathBuf::from);
        self.option().or_else(variable)
    }

    /// With neither it is an error, as in cardano-cli: there is no default path.
    pub fn path(&self) -> Result<PathBuf> {
        self.known().context(
            "Missing: --socket-path SOCKET_PATH, or the environment variable \
             CARDANO_NODE_SOCKET_PATH",
        )
    }
}

/// The network of an address that is made offline: [`NodeNetwork`], or dugite's own `--network`.
#[derive(clap::Args, Debug, Clone)]
pub struct AddressNetwork {
    #[command(flatten)]
    node: NodeNetwork,
    /// mainnet or testnet: dugite's own option, not in cardano-cli
    #[arg(long, value_name = "NAME", conflicts_with_all = ["mainnet", "testnet_magic"])]
    network: Option<String>,
}

impl AddressNetwork {
    /// An error if no option and no `CARDANO_NODE_NETWORK_ID` gives the network: an address of the
    /// wrong network looks as good as the right one.
    pub fn id(&self) -> Result<NetworkId> {
        match self.network.as_deref() {
            None => self.node.id(),
            Some("mainnet") => Ok(NetworkId::Mainnet),
            Some("testnet" | "testnet-magic") => Ok(NetworkId::Testnet),
            Some(other) => bail!(
                "invalid --network value \"{other}\": accepted values are \
                 \"mainnet\" and \"testnet\" (synonym: \"testnet-magic\")"
            ),
        }
    }

    #[cfg(test)]
    pub fn named(network: &str) -> Self {
        Self {
            node: NodeNetwork {
                mainnet: false,
                testnet_magic: None,
            },
            network: Some(network.to_owned()),
        }
    }
}
