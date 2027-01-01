//! What the peers send of the endorser blocks that they were asked for
//! (`MiniProtocol/LeiosFetch/Client/Replies.hs`, ouroboros-consensus 12.0.1).

use std::collections::HashMap;
use std::sync::Arc;

use dugite_network::error::ProtocolError;
use dugite_network::protocol::leios_fetch::client::ReplyHandler;
use dugite_network::protocol::leios_fetch::Bitmap;
use dugite_primitives::hash::{blake2b_256, Hash32};
use dugite_primitives::leios::{EbReference, EndorserBlockLimits, LeiosPoint};
use dugite_serialization::leios::endorsed_transaction;
use dugite_storage::{EbStoreError, EndorserBlocks};
use tracing::{debug, info, warn};

use super::fetch::{Asked, Job};
use super::{LeiosNet, LeiosPeer};

pub(in crate::node) struct Fetching {
    peer: Arc<LeiosPeer>,
}

impl Fetching {
    pub(in crate::node) fn new(peer: Arc<LeiosPeer>) -> Self {
        Self { peer }
    }

    fn replied(&self) -> Asked {
        let peer = &self.peer;
        let asked = peer.net.fetch.lock().replied(peer.run);
        // It owes less, so more can be asked of it.
        peer.net.changed.notify_one();
        asked.expect("a reply comes after its request, which was noted first")
    }
}

fn offence(reason: impl Into<String>) -> ProtocolError {
    ProtocolError::IntegrityViolation {
        protocol: "LeiosFetch",
        reason: reason.into(),
    }
}

impl ReplyHandler for Fetching {
    async fn body(&mut self, _: LeiosPoint, body: Vec<u8>) -> Result<(), ProtocolError> {
        let Asked::Body {
            point,
            size,
            limits,
        } = self.replied()
        else {
            unreachable!("the client sends the requests in the order in which they were noted");
        };
        let arrived = body.len();
        let net = Arc::clone(&self.peer.net);
        let taken = blocking(move || net.take_body(point, body, limits)).await;
        if let Stored::NotNow { no_room } = taken.map_err(offence)? {
            let asked = Asked::Body {
                point,
                size,
                limits,
            };
            self.peer
                .net
                .fetch
                .lock()
                .not_stored(self.peer.run, asked, no_room);
        }
        self.peer.net.changed.notify_one();
        // Judged last: the body is right, and only the offer was not.
        if arrived != size as usize {
            return Err(offence(format!(
                "the body of {point} has {arrived} bytes, and {size} were offered"
            )));
        }
        Ok(())
    }

    async fn transactions(
        &mut self,
        _: LeiosPoint,
        asked: Bitmap,
        transactions: Vec<Vec<u8>>,
    ) -> Result<(), ProtocolError> {
        let Asked::Transactions { point, jobs } = self.replied() else {
            unreachable!("the client sends the requests in the order in which they were noted");
        };
        if transactions.len() != asked.count() {
            return Err(offence(format!(
                "{} transactions of {point} instead of {}",
                transactions.len(),
                asked.count()
            )));
        }
        let transactions: HashMap<usize, Vec<u8>> = asked.indices().zip(transactions).collect();
        for job in jobs.values() {
            let lengths = job.indices.iter().map(|index| transactions[index].len());
            if lengths.sum::<usize>() as u64 != job.bytes {
                let what = "transactions that together have another length than the ones it names";
                return Err(offence(format!("{point}: {what}")));
            }
        }
        // Others can have brought some meanwhile. Those are not looked at.
        let pending = self.peer.net.fetch.lock().pending(point, &jobs);
        if pending.is_empty() {
            return Ok(());
        }
        let net = Arc::clone(&self.peer.net);
        let stored = blocking(move || net.take_transactions(point, &pending, &transactions)).await;
        let net = &self.peer.net;
        match stored.map_err(offence)? {
            Stored::Yes => {
                let complete = net.fetch.lock().has_transactions(point, &jobs);
                if complete {
                    info!(endorser_block = %point, "All transactions of an endorser block are here");
                    net.log.transactions(point);
                }
            }
            Stored::NotNow { no_room } => {
                let asked = Asked::Transactions { point, jobs };
                net.fetch.lock().not_stored(self.peer.run, asked, no_room);
            }
            Stored::BodyIsGone => net.fetch.lock().body_is_gone(point),
        }
        self.peer.net.changed.notify_one();
        Ok(())
    }
}

/// What became of a body, or of transactions, that are right.
enum Stored {
    Yes,
    /// They have to be asked for again.
    NotNow {
        no_room: bool,
    },
    BodyIsGone,
}

/// On the blocking pool. A panic there is one here.
pub(super) async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    match tokio::task::spawn_blocking(work).await {
        Ok(done) => done,
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        // The runtime shuts down.
        Err(_) => std::future::pending().await,
    }
}

impl LeiosNet {
    /// Checks a body that was asked for and stores it, with what our mempool has of its
    /// transactions. The error is the peer's fault.
    fn take_body(
        &self,
        point: LeiosPoint,
        body: Vec<u8>,
        limits: EndorserBlockLimits,
    ) -> Result<Stored, String> {
        if blake2b_256(&body) != point.hash {
            return Err(format!("another endorser block than {point}"));
        }
        // Somebody else was faster, or it is not needed any more.
        if !self.fetch.lock().wants_body(point) {
            return Ok(Stored::Yes);
        }
        // Nothing is stored of one that breaks a limit, and nothing more is fetched for it.
        let references = dugite_serialization::leios::decode_endorser_block(&body)
            .map_err(|e| e.to_string())
            .and_then(|references| {
                limits.check(body.len(), &references)?;
                Ok(references)
            });
        let references = match references {
            Ok(references) => references,
            Err(why) => {
                self.fetch.lock().has_body(point, Vec::new());
                return Err(format!(
                    "{point} is not one that a pool may announce: {why}"
                ));
            }
        };
        let own = self.of_our_mempool(&references);
        let own: Vec<(usize, &[u8])> = own.iter().map(|(i, tx)| (*i, tx.as_slice())).collect();
        let stored = self
            .store
            .put_body(point, &body)
            .and_then(|progress| match own.is_empty() {
                true => Ok(progress),
                false => self.store.put_transactions(point, &own),
            });
        // Another one can have taken its room at once.
        let missing = stored.and_then(|_| self.store.missing(point).ok_or(EbStoreError::NoBody));
        let missing = match missing {
            Ok(missing) => missing,
            Err(e) => {
                return Ok(not_stored(point, &e));
            }
        };
        let jobs = Job::split(&references, &missing);
        let (all, left) = (references.len(), missing.len());
        if self.fetch.lock().has_body(point, jobs) {
            debug!(
                endorser_block = %point,
                transactions = all,
                of_our_mempool = own.len(),
                missing = left,
                "The body of an endorser block is here"
            );
            self.log.body(point, body.len() as u32);
            if left == 0 {
                self.log.transactions(point);
            }
        }
        Ok(Stored::Yes)
    }

    /// Checks and stores the transactions of `jobs`. The error is the peer's fault.
    fn take_transactions(
        &self,
        point: LeiosPoint,
        jobs: &[Arc<Job>],
        transactions: &HashMap<usize, Vec<u8>>,
    ) -> Result<Stored, String> {
        let indices = jobs.iter().flat_map(|job| &job.indices);
        let batch: Vec<(usize, &[u8])> = indices
            .map(|index| (*index, transactions[index].as_slice()))
            .collect();
        match self.store.put_transactions(point, &batch) {
            Ok(_) => Ok(Stored::Yes),
            Err(
                e
                @ (EbStoreError::WrongTransaction { .. } | EbStoreError::NoSuchTransaction { .. }),
            ) => Err(format!("{point}: {e}")),
            Err(e) => {
                let stored = not_stored(point, &e);
                Ok(match e {
                    EbStoreError::NoBody => Stored::BodyIsGone,
                    _ => stored,
                })
            }
        }
    }

    /// The transactions of our mempool that an endorser block names, with their places in it.
    /// It names each by the hash of all its bytes, which is not its id.
    fn of_our_mempool(&self, references: &[EbReference]) -> Vec<(usize, Vec<u8>)> {
        let named = references.iter().enumerate();
        let named: HashMap<Hash32, usize> = named.map(|(i, r)| (r.tx_hash, i)).collect();
        let pooled = self.mempool.snapshot().txs;
        let pooled = pooled.iter().filter_map(|tx| {
            let bytes = endorsed_transaction(tx);
            let index = named.get(&blake2b_256(&bytes))?;
            Some((*index, bytes))
        });
        pooled.collect()
    }
}

fn not_stored(point: LeiosPoint, why: &EbStoreError) -> Stored {
    match why {
        // It is older than our last final block.
        EbStoreError::TooOld | EbStoreError::NoBody => {
            debug!(endorser_block = %point, %why, "An endorser block was not stored");
        }
        _ => warn!(endorser_block = %point, %why, "An endorser block could not be stored"),
    }
    Stored::NotNow {
        no_room: *why == EbStoreError::Full,
    }
}
