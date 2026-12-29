//! Ends the session of a peer whose chain goes through a block known to be invalid:
//! ouroboros-consensus 5.5.0.0 `checkKnownInvalid` (`MiniProtocol/ChainSync/Client.hs`
//! L1652-1691) and `invalidBlockRejector` (L2103-2171).
//!
//! The tip of the peer's chain is exempt: with diffusion pipelining a peer offers a
//! header before it has validated the block. The next header shows that it kept it.
//!
//! dugite also keeps blocks out of chain selection that it could not judge or apply
//! itself. Haskell has no such entries, and they end no session
//! ([`InvalidCause::Ours`]).

use std::net::SocketAddr;
use std::sync::Arc;

use dugite_consensus::ConsensusError;
use dugite_ledger::state::LedgerError;
use dugite_primitives::hash::Hash32;
use dugite_storage::{InvalidBlockCache, InvalidCause};
use tokio::sync::RwLock;

use super::refused;
use crate::genesis_peer_state::PeerStateRegistry;

pub(super) type InvalidBlocks = Arc<RwLock<InvalidBlockCache>>;

fn cause(refuses_the_block: bool) -> InvalidCause {
    if refuses_the_block {
        InvalidCause::Block
    } else {
        InvalidCause::Ours
    }
}

/// Whose failure it is when a header is refused at block apply.
pub(super) fn cause_of_header(error: &ConsensusError) -> InvalidCause {
    cause(refused::by_the_header_rules(error))
}

/// Whose failure it is when the ledger does not take a block.
///
/// `Phase2CollectErrors` does not tell Haskell's `CollectErrors` from what dugite could
/// not decode or evaluate itself (`PlutusError::CollectError`), so no session ends because
/// the peer's chain contains such a block. Who delivered it is held to it all the same
/// (`Node::punish_for_the_block`).
pub(super) fn cause_of_ledger(error: &LedgerError) -> InvalidCause {
    if let LedgerError::EndorserBlockMissing { endorser_block, .. } = error {
        return InvalidCause::Waits(*endorser_block);
    }
    let ours = matches!(error, LedgerError::Phase2CollectErrors { .. });
    cause(!ours && refused::by_the_ledger(error))
}

/// Completes when a block below the tip of the peer's candidate becomes known to be
/// invalid, with the reason to end its session. Cancel-safe.
pub(super) async fn chain_turned_invalid(
    blocks: InvalidBlocks,
    peers: Arc<PeerStateRegistry>,
    addr: SocketAddr,
) -> anyhow::Error {
    let mut changes = blocks.read().await.changes();
    loop {
        changes.borrow_and_update();
        if let Some(peer) = peers.get(&addr) {
            let fragment = peer.fragment_snapshot();
            let blocks = blocks.read().await;
            // The invalid one is likely to be recent.
            let found = fragment.entries.iter().rev().skip(1).find_map(|e| {
                let reason = blocks.refuted(&Hash32::from_bytes(e.hash))?;
                Some(anyhow::anyhow!(
                    "ChainSync: the chain of {addr} contains an invalid block at slot {} \
                     ({}): {reason}; disconnecting",
                    e.slot,
                    hex::encode(e.hash)
                ))
            });
            if let Some(e) = found {
                return e;
            }
        }
        // The sender is part of the cache, which this holds.
        let _ = changes.changed().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_we_could_not_do_ourselves_is_not_held_against_the_block() {
        use InvalidCause::{Block, Ours};
        for (error, cause) in [
            (LedgerError::UtxoError("read".into()), Ours),
            (LedgerError::EpochTransition("era".into()), Ours),
            (
                LedgerError::BlockDoesNotConnect {
                    expected: "a".into(),
                    got: "b".into(),
                },
                Ours,
            ),
            (
                LedgerError::Phase2CollectErrors {
                    slot: 1,
                    tx_hash: "a".into(),
                    error: "decode".into(),
                },
                Ours,
            ),
            (LedgerError::InvalidTransaction("fee".into()), Block),
            (
                LedgerError::WrongBlockBodySize {
                    actual: 1,
                    claimed: 2,
                },
                Block,
            ),
        ] {
            assert_eq!(cause_of_ledger(&error), cause, "{error}");
        }
        for (error, cause) in [
            (
                ConsensusError::FutureBlock {
                    current: 1,
                    block: 9,
                },
                Ours,
            ),
            (ConsensusError::InvalidVrfProof, Block),
            (ConsensusError::InvalidKesSignature, Block),
        ] {
            assert_eq!(cause_of_header(&error), cause, "{error}");
        }
    }
}
