//! The endorser blocks that we make (`onForgedLeiosEb` in `NodeKernel.hs`, `forgeLeiosEb` in
//! `Leios/Types.hs` and `acquireForgedEb` in `MiniProtocol/LeiosFetch/Client/Replies.hs`,
//! ouroboros-consensus 12.0.1).
//!
//! Peers hear of one before the block that announces it is stored. It is offered when its body
//! and all of its transactions are on the disk, and no peer can have it of us before. The forger
//! waits for neither.

use std::sync::Arc;
use std::time::Instant;

use dugite_network::protocol::chainsync::server::extract_header_for_chainsync;
use dugite_primitives::block::EbReferencesAnnouncement;
use dugite_primitives::hash::blake2b_256;
use dugite_primitives::leios::EbReference;
use dugite_primitives::transaction::Transaction;
use dugite_serialization::leios::{encode_endorser_block, endorsed_transaction};
use tracing::{error, info, warn};

use super::*;
use crate::node::header_shadow::Announcement;

/// More than this many that wait for the disk are not stored: 12 MB each, and a pool leads a slot
/// now and then.
const WAITING: usize = 4;

/// A transaction as an endorser block of ours has it.
#[derive(Debug)]
pub(in crate::node) struct Endorsed {
    reference: EbReference,
    bytes: Vec<u8>,
}

impl Endorsed {
    pub(in crate::node) fn of(tx: &Transaction) -> Self {
        let bytes = endorsed_transaction(tx);
        let reference = EbReference {
            tx_hash: blake2b_256(&bytes),
            size: bytes.len() as u32,
        };
        Self { reference, bytes }
    }
}

/// An endorser block of ours, and the bytes of the transactions that it names, in its order.
#[derive(Debug)]
pub(in crate::node) struct OwnEndorserBlock {
    body: Vec<u8>,
    transactions: Vec<Vec<u8>>,
}

impl OwnEndorserBlock {
    /// `None` of no transaction: CIP-0164 allows no empty endorser block.
    ///
    /// The slot may have begun, since a selection that it ends gives what it has. What is left to
    /// do for it here is the body, which is 600 kB at most. The transactions, 12 MB, are encoded
    /// and hashed while they are selected.
    pub(in crate::node) fn made_of(transactions: Vec<Endorsed>) -> Option<Self> {
        if transactions.is_empty() {
            return None;
        }
        let (references, transactions): (Vec<_>, _) = transactions
            .into_iter()
            .map(|tx| (tx.reference, tx.bytes))
            .unzip();
        let body = encode_endorser_block(&references);
        Some(Self { body, transactions })
    }

    #[cfg(test)]
    pub(in crate::node) fn of(transactions: &[Transaction]) -> Option<Self> {
        Self::made_of(transactions.iter().map(Endorsed::of).collect())
    }

    pub(in crate::node) fn announcement(&self) -> EbReferencesAnnouncement {
        EbReferencesAnnouncement {
            hash: blake2b_256(&self.body),
            size: self.body.len() as u32,
        }
    }

    #[cfg(test)]
    pub(in crate::node) fn bytes(&self) -> (&[u8], Vec<u8>) {
        (&self.body, self.transactions.concat())
    }

    pub(in crate::node) fn transactions(&self) -> usize {
        self.transactions.len()
    }

    pub(in crate::node) fn transactions_size(&self) -> usize {
        self.transactions.iter().map(Vec::len).sum()
    }
}

pub(super) type Queue = (
    mpsc::Sender<(LeiosPoint, OwnEndorserBlock)>,
    tokio::sync::Mutex<mpsc::Receiver<(LeiosPoint, OwnEndorserBlock)>>,
);

pub(super) fn queue() -> Queue {
    let (sender, receiver) = mpsc::channel(WAITING);
    (sender, tokio::sync::Mutex::new(receiver))
}

impl LeiosNet {
    /// We made `block` (its bytes), which announces `made`. Its header is judged as one from a
    /// peer is: a peer ends the connection over a wrong one, and nobody has judged it yet.
    ///
    /// The block has to get to the chain at once, so nothing here waits for what is done for
    /// peers: not for the checks of their headers, and not for the store, which has nothing of
    /// this endorser block yet. That is also why cardano-node has a worker for it (`forgedEbs`).
    pub(in crate::node) async fn announce_own(&self, block: &[u8], made: OwnEndorserBlock) {
        let header = extract_header_for_chainsync(block);
        let read = header.and_then(|header| {
            let arrived = WireHeader::read(&header, 0).map_err(|e| format!("{e:?}"))?;
            Ok((header, arrived))
        });
        let (header, arrived) = match read {
            Ok(read) => read,
            Err(why) => return error!("The header of a block of ours cannot be read: {why}"),
        };
        let announced = arrived.header.as_ref().and_then(Announced::by);
        let Some(announced) = announced else {
            return error!("A block of ours does not announce its endorser block");
        };
        let slot = announced.election.slot;
        let Some(onset) = self.onset_of(slot).await else {
            return warn!(
                slot = slot.0,
                "Our endorser block is not announced: no time of its slot"
            );
        };
        match self
            .shadow
            .judge_own_announcement(&self.consensus, &arrived)
        {
            Announcement::Right => {}
            Announcement::Wrong(why) => {
                return error!(
                    slot = slot.0,
                    "The header of a block of ours is not valid, and its endorser block is not \
                     announced: {why}"
                );
            }
            Announcement::NotJudged => {
                return warn!(
                    slot = slot.0,
                    "Our endorser block is not announced: we cannot judge the header"
                );
            }
        }
        self.announced_and_stored(&announced, &header, onset, Utc::now() - onset, false);
        if self.own.0.try_send((announced.point(), made)).is_err() {
            error!(
                endorser_block = %announced.point(),
                "Our endorser block is announced and not stored: the disk is {WAITING} behind"
            );
        }
    }

    /// Never ends.
    pub(super) async fn store_own_as_they_come(self: &Arc<Self>) {
        let mut queue = self.own.1.lock().await;
        while let Some((point, made)) = queue.recv().await {
            let net = Arc::clone(self);
            fetching::blocking(move || net.store_own(point, &made)).await;
            self.changed.notify_one();
        }
    }

    pub(in crate::node) fn store_own(&self, point: LeiosPoint, made: &OwnEndorserBlock) {
        let started = Instant::now();
        let transactions = made.transactions.iter().map(Vec::as_slice).enumerate();
        let transactions: Vec<(usize, &[u8])> = transactions.collect();
        let stored = self
            .store
            .put_body(point, &made.body)
            .and_then(|_| self.store.put_transactions(point, &transactions));
        if let Err(why) = stored {
            return error!(endorser_block = %point, %why, "Our endorser block is not stored");
        }
        if !self.store.is_complete(point) {
            return error!(endorser_block = %point, "Our endorser block is not in the store");
        }
        let offered = self.fetch.lock().has_body(point, Vec::new());
        if offered {
            self.log.body(point, made.body.len() as u32);
            self.log.transactions(point);
        }
        info!(
            endorser_block = %point,
            transactions = made.transactions(),
            bytes = made.transactions_size(),
            elapsed_ms = started.elapsed().as_millis() as u64,
            offered,
            "{}",
            match offered {
                true => "Our endorser block is stored and offered",
                false => "Our endorser block is stored and not offered: nobody waits for it any more",
            }
        );
    }
}
