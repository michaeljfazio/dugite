//! The era of the stored chain's first block against the one the configuration gives.
//!
//! The ledger refuses every block of a chain that starts in another era than the
//! configuration says ([`dugite_ledger::start_era`]). Found out by the replay, that would
//! come after the ledger snapshots were set aside and the UTxO store was wiped. So the
//! first stored block is looked at before the database is opened. Without one, the era is
//! known all the same for the public networks.

use std::path::Path;

use anyhow::bail;
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_storage::immutable_validation::{first_block, FirstBlock};

use crate::config::NodeConfig;

/// The public networks by the hash of their Shelley genesis, with the era of their first
/// block. Preview's is an Alonzo block (Koios: protocol version 6 in epoch 0).
pub(crate) static PUBLIC_NETWORKS: [(&str, &str, Era); 3] = [
    (
        "mainnet",
        "1a3be38bcbb7911969283716ad7aa550250226b76a61fc51cc9a9a35d9276d81",
        Era::Byron,
    ),
    (
        "preprod",
        "162d29c4e1cf6b8a84f2d692e67a3ac6bc7851bc3e6e4afe64d15778bed8bd86",
        Era::Byron,
    ),
    (
        "preview",
        "363498d1024f84bb39d3fa9593ce391483cb40d479b87233f868d6e57c3a400d",
        Era::Alonzo,
    ),
];

/// For the checks below: an epoch of the Shelley hard fork that is not known, and not 0.
/// Such a chain starts in Byron.
pub(crate) const STARTS_IN_BYRON: u64 = u64::MAX;

/// The era that the wrapper tag of a stored block names.
pub(crate) fn era_of_tag(tag: u64) -> Option<Era> {
    Era::from_era_index(u16::try_from(tag.saturating_sub(1)).ok()?)
}

/// Refuse a database whose first block is not of the era in which the configured chain
/// starts, and change nothing. Where no first block is stored, or it cannot be read, the
/// configured network's counts, if it is a public one: a node with an empty database would
/// otherwise refuse the first block of one peer after the other. For any other network such
/// a database passes.
pub(crate) fn check_stored_chain(
    database_path: &Path,
    chunk_size: u64,
    config: &NodeConfig,
    shelley_genesis: Option<Hash32>,
    shelley_transition_epoch: u64,
) -> anyhow::Result<()> {
    let immutable = database_path.join("immutable");
    let first = first_block(&immutable, chunk_size)?;
    let stored = match first {
        FirstBlock::Block { tag, .. } => era_of_tag(tag),
        FirstBlock::NoBlock | FirstBlock::Unreadable => None,
    };
    match stored {
        Some(stored) => check(None, stored, config, shelley_transition_epoch),
        None => {
            let hash = shelley_genesis.map(|h| h.to_hex());
            match PUBLIC_NETWORKS
                .iter()
                .find(|(_, h, _)| hash.as_deref() == Some(*h))
            {
                Some((name, _, era)) => check(Some(*name), *era, config, shelley_transition_epoch),
                None => Ok(()),
            }
        }
    }
}

/// As [`check_stored_chain`], for a first block of the era `stored`: the one in the
/// database, or that of the public network `network`.
pub(crate) fn check(
    network: Option<&str>,
    stored: Era,
    config: &NodeConfig,
    shelley_transition_epoch: u64,
) -> anyhow::Result<()> {
    let triggers = config.hard_fork_triggers();
    let configured = dugite_ledger::start_era(&triggers, shelley_transition_epoch);
    if stored == configured {
        return Ok(());
    }
    let line = |era: Era| format!("\"Test{era}HardForkAtEpoch\": 0");
    let eras = |from: Era, to: Era| {
        (from.to_era_index() + 1..=to.to_era_index())
            .filter_map(|i| Era::from_era_index(i as u16))
            .collect::<Vec<_>>()
    };
    let advice = if stored > configured {
        let lines: Vec<_> = eras(Era::Byron, stored).into_iter().map(line).collect();
        format!("Add these lines to it: {}", lines.join(", "))
    } else {
        let extra: Vec<_> = eras(stored, configured)
            .into_iter()
            .filter(|era| triggers.get(era) == Some(&0))
            .map(line)
            .collect();
        let mut advice = Vec::new();
        if !extra.is_empty() {
            advice.push(format!("Remove these lines from it: {}", extra.join(", ")));
        }
        if stored == Era::Byron && shelley_transition_epoch == 0 {
            advice.push(
                "Set \"TestShelleyHardForkAtEpoch\" in it to the epoch in which this network \
                 left Byron"
                    .into(),
            );
        }
        advice.join(". ")
    };
    let chain = match network {
        Some(name) => format!("{name}'s chain"),
        None => "the stored chain".into(),
    };
    bail!(
        "The configuration does not fit {chain}: its first block is of the {stored} era, and \
         the node configuration starts the chain in {configured}. The database was not changed, \
         and nothing has to be deleted. Correct the node configuration and start again. \
         {advice}. (A configuration with a \"Configuration\" section has these under \
         \"Testing\" in it.) If the database is of another network, correct its path instead."
    )
}

/// The public network of this Shelley genesis and the epoch its Shelley era starts in. By
/// the genesis and not by the magic, which a private network may share.
fn public_network(shelley_genesis: Option<Hash32>) -> Option<(&'static str, u64)> {
    let hash = shelley_genesis?.to_hex();
    let (name, _, _) = PUBLIC_NETWORKS.iter().find(|(_, h, _)| *h == hash)?;
    let magic = match *name {
        "mainnet" => 764_824_073,
        "preprod" => 1,
        _ => 2,
    };
    let right = super::epoch::shelley_transition_epoch_for_magic(magic)?;
    Some((*name, right))
}

/// The public network of this Shelley genesis and the epoch its Shelley era starts in, if
/// that is not `configured`.
pub(crate) fn other_epoch_than_the_network(
    shelley_genesis: Option<Hash32>,
    configured: u64,
) -> Option<(&'static str, u64)> {
    public_network(shelley_genesis).filter(|(_, right)| *right != configured)
}

/// Refuse a ledger snapshot that was made with the Shelley era starting in another epoch
/// (`stored`) than the configuration gives. Its epoch number could be corrected, but not its
/// stake snapshots, nonces, rewards and era starts, which are those of the old numbering.
/// Which of the two is right is said for a public network only.
pub(crate) fn check_snapshot(
    snapshot: &Path,
    stored: u64,
    configured: u64,
    shelley_genesis: Option<Hash32>,
) -> anyhow::Result<()> {
    if stored == configured {
        return Ok(());
    }
    let correct = format!(
        "correct \"TestShelleyHardForkAtEpoch\" in the node configuration to {stored} and \
         start again"
    );
    let replay = "move every file whose name starts with `ledger-snapshot` out of the database \
                  folder and start again: the ledger is then replayed from genesis over the \
                  stored blocks, and nothing is downloaded again";
    let known = public_network(shelley_genesis).map(|(_, right)| right);
    let advice = if known == Some(stored) {
        format!("{stored} is right for this network: {correct} (or remove the setting).")
    } else if known == Some(configured) {
        format!("{configured} is right for this network: {replay}.")
    } else {
        format!("If {stored} is right, {correct}. If {configured} is right, {replay}.")
    };
    bail!(
        "The start stops: the ledger snapshot {} was made with the Shelley era starting at \
         epoch {stored}, and by the node configuration it starts at epoch {configured}. All \
         epoch numbers in the snapshot follow from that, so it is not used. The UTxO store was \
         not wiped. {advice}",
        snapshot.display()
    )
}

/// The ledger state of a Mithril import is in another epoch than the configuration gives
/// its tip.
#[derive(Debug, thiserror::Error)]
#[error(
    "The start stops: the ledger state of the Mithril import in {} is in epoch {epoch} at slot \
     {slot}, and by the node configuration that slot is in epoch {configured}. The Shelley era \
     does not start at epoch {first_shelley_epoch} on this chain, or the Byron and Shelley \
     genesis files are not those of this chain. Correct \"TestShelleyHardForkAtEpoch\" in the \
     node configuration (mainnet and preprod need none) and start again. The UTxO store was \
     not wiped.",
    .snapshot.display()
)]
pub(crate) struct OtherEpochNumbers {
    pub(crate) snapshot: std::path::PathBuf,
    pub(crate) slot: u64,
    pub(crate) epoch: u64,
    pub(crate) configured: u64,
    pub(crate) first_shelley_epoch: u64,
}
