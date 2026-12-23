//! TxSubmission2 server — requests and validates transactions from remote peers.
//!
//! In TxSubmission2, the "server" drives the protocol by requesting tx IDs and
//! tx bodies from the remote peer (client). This is Haskell's V1 inbound side, the default of
//! cardano-node 11.2 (`txSubmissionInbound`, ouroboros-network 2.1.1.0
//! `TxSubmission/Inbound/V1.hs`), with its pipelining:
//!
//! 1. Receives `MsgInit` from the client
//! 2. With nothing to fetch and nothing in flight, sends a blocking `MsgRequestTxIds`. So the
//!    first request blocks (the outbound side raises `ProtocolErrorRequestNonBlocking` for a
//!    non-blocking one while it has no unacknowledged ids, `Outbound.hs` L185-186)
//! 3. With txs to fetch, sends a `MsgRequestTxs` and right behind it, without waiting for the
//!    txs, a non-blocking `MsgRequestTxIds`; then the next pair, as long as there are txs to
//!    fetch and no reply has come
//! 4. Hands received txs to a callback for validation/mempool admission, in the order in which
//!    the peer announced them, and acknowledges them in the next `MsgRequestTxIds`

use std::collections::{BTreeMap, HashMap, VecDeque};

use crate::error::ProtocolError;
use crate::mux::channel::MuxChannel;

use super::{
    decode_message, encode_message, TxAdmission, TxIdAndSize, TxSubmissionMessage,
    TxSubmissionState,
};

/// Maximum number of tx IDs to request in a single MsgRequestTxIds: `maxTxIdsToRequest`
/// (`Inbound/V1.hs`).
const MAX_TX_IDS_PER_REQUEST: u16 = 3;

/// Maximum number of txs to request in a single MsgRequestTxs: `maxTxToRequest`
/// (`Inbound/V1.hs`).
const MAX_TXS_PER_REQUEST: usize = 2;

/// Maximum unacknowledged tx IDs (the window), those requested and not yet announced included.
/// Haskell's `maxUnacknowledgedTxIds` is 10 (`Inbound/V2/Policy.hs` L94, "must be the same as
/// txSubmissionMaxUnacked"), and the outbound side raises `ProtocolErrorRequestedTooManyTxids`
/// when `unacked - ack + req` exceeds it (`Outbound.hs` L116-122).
const MAX_UNACKED: u16 = 10;

/// How long the peer has to answer a non-blocking `MsgRequestTxIds`, and a
/// `MsgRequestTxs`: `shortWait` in `timeLimitsTxSubmission2` (ouroboros-network
/// 2.1.1.0 `TxSubmission2/Codec.hs` L78-88). `StInit` and a blocking `StTxIds`
/// have no limit.
const REPLY_TIME_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

type TxId = [u8; 32];

/// A request the peer has not answered yet. The replies come in the order of the requests.
enum Awaited {
    TxIds { blocking: bool, req_count: u16 },
    Txs(Vec<TxId>),
}

impl Awaited {
    /// The state in which the peer answers it.
    fn state(&self) -> TxSubmissionState {
        match self {
            Self::TxIds { blocking, .. } => TxSubmissionState::StTxIds {
                blocking: *blocking,
            },
            Self::Txs(_) => TxSubmissionState::StTxs,
        }
    }
}

/// What the server knows of the peer's txs: `ServerState` (`Inbound/V1.hs`).
#[derive(Default)]
struct Window {
    /// Ids requested and not yet replied to (`requestedTxIdsInFlight`).
    ids_in_flight: u16,
    /// Announced and not yet acknowledged, in announcement order (`unacknowledgedTxIds`).
    unacked: VecDeque<TxId>,
    /// Announced and still to be requested, by ascending id as `Map.splitAt` takes them, with
    /// the era of the announcement (`availableTxids`). Haskell orders a `GenTxId` of any era by
    /// its hash bytes too (`Ord (OneEraGenTxId xs)`).
    available: BTreeMap<TxId, u8>,
    /// Settled and still to be acknowledged, because an id announced before is not settled:
    /// the tx, or `None` for one the peer left out or the mempool has (`bufferedTxs`).
    buffered: HashMap<TxId, Option<(u8, Vec<u8>)>>,
    /// Gone from `unacked`, to be acknowledged in the next request (`numTxsToAcknowledge`).
    to_ack: u16,
}

impl Window {
    /// The settled ids at the front of `unacked` (`Seq.spanl`), taken out of it.
    fn take_settled(&mut self) -> Vec<TxId> {
        let settled = self
            .unacked
            .iter()
            .take_while(|id| self.buffered.contains_key(*id))
            .count();
        self.unacked.drain(..settled).collect()
    }

    /// `acknowledgeTxIds`: an id the mempool has is settled without its tx, one that is not yet
    /// unacknowledged is to be requested. Nothing is admitted here, also when the settled ids
    /// at the front include a delivered tx.
    ///
    /// Deliberately not V1's: an id the mempool has is no longer to be requested either. A peer
    /// may announce an id twice (the tx left its mempool and came back), and the mempool may
    /// have got the tx from elsewhere in between. V1 acknowledges both and leaves the id in
    /// `availableTxids` (`acknowledgeTxIds`, `availableTxids st <> ..`), so it requests a tx the
    /// peer has forgotten, and the peer ends the connection (`ProtocolErrorRequestedUnavailableTx`,
    /// `Outbound.hs`). All a peer can see of the difference is that this does not happen.
    fn announced(&mut self, ids: &[TxIdAndSize], known: impl Fn(&TxId) -> bool) {
        let by_id: BTreeMap<TxId, u8> = ids.iter().map(|id| (id.tx_id, id.era_id)).collect();
        for (id, era) in by_id {
            if known(&id) {
                self.buffered.entry(id).or_insert(None);
                self.available.remove(&id);
            } else if !self.unacked.contains(&id) {
                self.available.entry(id).or_insert(era);
            }
        }
        self.unacked.extend(ids.iter().map(|id| id.tx_id));
        let settled = self.take_settled();
        self.to_ack += settled.len() as u16;
        // One announced again behind them stays settled.
        for id in settled {
            if !self.unacked.contains(&id) {
                self.buffered.remove(&id);
            }
        }
    }

    /// `handleReply` of `CollectTxs`, after its checks: the txs that can go to the mempool now,
    /// in announcement order. A requested id without a tx is settled too. The caller adds the
    /// second value to `to_ack` once the txs have been handled.
    fn delivered(
        &mut self,
        requested: &[TxId],
        mut received: HashMap<TxId, (u8, Vec<u8>)>,
    ) -> (Vec<(TxId, u8, Vec<u8>)>, u16) {
        for id in requested {
            // Announced once more while it was in flight: this settles that one too.
            self.available.remove(id);
            let tx = received.remove(id);
            self.buffered.entry(*id).or_insert(tx);
        }
        let settled = self.take_settled();
        let ready = settled
            .iter()
            .filter_map(|id| {
                let (era, tx) = self.buffered.get(id)?.clone()?;
                Some((*id, era, tx))
            })
            .collect();
        for id in &settled {
            // "live": announced again behind, so it is acknowledged once more later.
            if self.unacked.contains(id) {
                self.buffered.insert(*id, None);
            } else {
                self.buffered.remove(id);
            }
        }
        // An id that was announced again and known by then has been acknowledged before its tx
        // came. V1 keeps such a tx for the life of the connection; nothing waits for it.
        let unacked = &self.unacked;
        self.buffered.retain(|id, _| unacked.contains(id));
        (ready, settled.len() as u16)
    }
}

/// TxSubmission2 server that requests transactions from remote peers.
pub struct TxSubmissionServer;

impl TxSubmissionServer {
    /// Run the TxSubmission2 server protocol.
    ///
    /// Drives the protocol by requesting tx IDs and bodies from the remote peer.
    /// Each received transaction is passed to `on_tx` for validation and mempool
    /// admission. `on_tx` receives the HFC era index the peer tagged the `GenTx` with
    /// (`[era_id, tag24(tx)]`, which consensus decodes with `dispatchDecoder`: the tx is read
    /// by THAT era's decoder, never by a trial of several), the txid
    /// computed from the body (it is one of the ids requested, see below) and the raw tx body, and
    /// returns a [`TxAdmission`]: `Accepted`/`Rejected` keep the connection open, while
    /// `Convict` is a fatal integrity violation that disconnects the peer.
    ///
    /// A `MsgReplyTxs` is matched to the requested txids as Haskell's V1 inbound does
    /// (ouroboros-network-2.0.0.0 `TxSubmission/Inbound/V1.hs` `handleReply`, `CollectTxs`,
    /// L255-336), as a SET keyed by the txid COMPUTED from each body, never by position:
    ///
    /// - `txid_of(era, body)` computes that id (the node: the blake2b-256 of the body span of the
    ///   `GenTx` decoded in its tagged era), or says why the body does not decode. Haskell
    ///   decodes the whole `MsgReplyTxs` in its codec before the inbound logic sees it
    ///   (`TxSubmission2/Codec.hs` L432-436), so one undecodable body fails the message and
    ///   nothing of it is admitted: here too, as a `CborDecode` error.
    /// - A body whose id was not requested is `ProtocolErrorTxNotRequested` (`V1.hs` L268-269),
    ///   thrown before any tx is admitted: here [`ProtocolError::TxNotRequested`].
    /// - A requested id with no body is legal and unpenalised: any subset, an empty reply too
    ///   (`V1.hs` L273-282; the outbound side's `mapMaybe mempoolLookupTx` drops txs that left
    ///   its mempool). Such an id is no longer in flight and is acknowledged with the others in
    ///   the next `MsgRequestTxIds`; it is never requested again unless the peer announces it
    ///   again (a peer, `Outbound.hs` of ouroboros-network 2.1.1.0, raises
    ///   `ProtocolErrorDuplicateTxIds` for a txid requested while still requested and
    ///   unacknowledged).
    /// - Repeats of one id in a reply collapse (`Map.fromList`, L262-263; the last body wins).
    /// - The txs are admitted in ANNOUNCEMENT order (`txsReady` folds over
    ///   `acknowledgedTxIds`, L295-296), not reply order.
    /// - No delivered body is compared with the size its id was advertised with: V1 has no such
    ///   check (only V2 has one, within 32 bytes). The only byte bound is the per-message
    ///   limit, [`TxSubmissionState::byte_limit`], applied before decoding.
    ///
    /// `known` says whether the mempool already holds a txid. An announced txid it knows is
    /// acknowledged and its tx is not requested (see the comment where it is read).
    ///
    /// `on_tx` may wait (a mempool with no room makes the submitter wait for it). The server
    /// does nothing else for that peer meanwhile, exactly as the Haskell inbound does while
    /// `mempoolAddTxs` blocks (ouroboros-network-2.0.0.0 `TxSubmission/Inbound/V1.hs` L314):
    /// it sends no further request and acknowledges nothing of the reply until every tx of it
    /// has been handled. The peer can still answer the requests already sent; what it offers is
    /// bounded by the window.
    ///
    /// This is the server with no wait before its first request, Haskell's
    /// `NoTxSubmissionInitDelay`. A node runs [`Self::run_after`] with its configured delay.
    pub async fn run<K, I, F, Fut>(
        channel: &mut MuxChannel,
        known: K,
        txid_of: I,
        on_tx: F,
    ) -> Result<TxSubmissionStats, ProtocolError>
    where
        K: Fn(&[u8; 32]) -> bool + Send,
        I: Fn(u8, &[u8]) -> Result<[u8; 32], String> + Send,
        F: FnMut(u8, [u8; 32], Vec<u8>) -> Fut + Send,
        Fut: std::future::Future<Output = TxAdmission> + Send,
    {
        Self::run_after(std::time::Duration::ZERO, channel, known, txid_of, on_tx).await
    }

    /// [`Self::run`], with a wait of `init_delay` before the first request for tx ids.
    ///
    /// ouroboros-network 2.1.1.0, `TxSubmission/Inbound/V1.hs` L139-144 (the V2 inbound has the
    /// same lines, `V2.hs` L158-162):
    ///
    /// ```text
    /// txSubmissionInbound tracer initDelay (NumTxIdsToAck maxUnacked) mpReader mpWriter _version =
    ///     TxSubmissionServerPipelined $ do
    ///       case initDelay of
    ///         TxSubmissionInitDelay delay -> threadDelay delay
    ///         NoTxSubmissionInitDelay     -> return ()
    ///       continueWithStateM (serverIdle Zero) initialServerState
    /// ```
    ///
    /// The wait comes after the peer's `MsgInit`, for every peer alike. cardano-node takes it
    /// from its `TxSubmissionInitDelay` configuration key, 60 seconds when the key is absent
    /// (`defaultTxSubmissionInitDelay`, `V2/Types.hs` L856-857). A zero delay does not wait.
    pub async fn run_after<K, I, F, Fut>(
        init_delay: std::time::Duration,
        channel: &mut MuxChannel,
        known: K,
        txid_of: I,
        mut on_tx: F,
    ) -> Result<TxSubmissionStats, ProtocolError>
    where
        K: Fn(&[u8; 32]) -> bool + Send,
        I: Fn(u8, &[u8]) -> Result<[u8; 32], String> + Send,
        F: FnMut(u8, [u8; 32], Vec<u8>) -> Fut + Send,
        Fut: std::future::Future<Output = TxAdmission> + Send,
    {
        let mut stats = TxSubmissionStats::default();

        // Wait for MsgInit
        let init_bytes = TxSubmissionState::StInit.recv(channel, None).await?;
        let init_msg = decode_message(&init_bytes).map_err(|e| ProtocolError::CborDecode {
            protocol: "TxSubmission2",
            reason: e,
        })?;
        if !matches!(init_msg, TxSubmissionMessage::MsgInit) {
            return Err(ProtocolError::StateViolation {
                protocol: "TxSubmission2",
                expected: "MsgInit".to_string(),
                actual: format!("{init_msg:?}"),
            });
        }

        // `threadDelay delay`, before `serverIdle`. The peer has nothing to send meanwhile: the
        // agency is ours.
        if !init_delay.is_zero() {
            tokio::time::sleep(init_delay).await;
        }

        let mut window = Window::default();
        let mut awaited: VecDeque<Awaited> = VecDeque::new();
        loop {
            // `serverIdle`. With txs to request, a reply is only taken if it is there already.
            let reply = if window.available.is_empty() {
                None
            } else if let Some(request) = awaited.front() {
                match request.state().try_recv(channel)? {
                    Some(reply) => Some(reply),
                    None => {
                        Self::request_txs_and_ids(channel, &mut window, &mut awaited).await?;
                        continue;
                    }
                }
            } else {
                Self::request_txs_and_ids(channel, &mut window, &mut awaited).await?;
                continue;
            };
            if awaited.is_empty() {
                // Nothing in flight and nothing to fetch, so everything announced is settled
                // and gone from the window: only the wait for new ids is left.
                Self::request_tx_ids(channel, &mut window, &mut awaited, true).await?;
            }
            let Some(request) = awaited.pop_front() else {
                // Unreachable: with nothing in flight and nothing to fetch the window is empty.
                return Err(ProtocolError::BoundsExceeded {
                    protocol: "TxSubmission2",
                    reason: "no room to ask for tx ids".to_string(),
                });
            };
            // The time runs from here, not from the request: a reply that came while a tx
            // waited for the mempool is not late.
            let reply = match (reply, request.state()) {
                (Some(reply), _) => reply,
                (None, state @ TxSubmissionState::StTxIds { blocking: true }) => {
                    state.recv(channel, None).await?
                }
                (None, state) => state.recv(channel, Some(REPLY_TIME_LIMIT)).await?,
            };
            let reply = decode_message(&reply).map_err(|e| ProtocolError::CborDecode {
                protocol: "TxSubmission2",
                reason: e,
            })?;

            match (request, reply) {
                (
                    Awaited::TxIds {
                        blocking,
                        req_count,
                    },
                    TxSubmissionMessage::MsgReplyTxIds(ids),
                ) => {
                    if ids.is_empty() && blocking {
                        // `codecTxSubmission2` refuses a blocking `MsgReplyTxIds` with no
                        // ids ("MsgReplyTxIds: empty list not permitted", ouroboros-network-
                        // 2.0.0.0 `TxSubmission2/Codec.hs` L416-425): a codec failure, which
                        // ends the connection.
                        return Err(ProtocolError::CborDecode {
                            protocol: "TxSubmission2",
                            reason: "MsgReplyTxIds: empty list not permitted in a blocking \
                                     request"
                                .to_string(),
                        });
                    }
                    // A well-behaved peer never sends more IDs than were requested. With the
                    // ids in flight counted in every request, this also bounds the window.
                    if ids.len() > usize::from(req_count) {
                        return Err(ProtocolError::BoundsExceeded {
                            protocol: "TxSubmission2",
                            reason: format!(
                                "peer sent {} tx IDs but only {} were requested",
                                ids.len(),
                                req_count
                            ),
                        });
                    }
                    window.ids_in_flight -= req_count;
                    stats.tx_ids_received += ids.len() as u64;
                    // The mempool is read once the ids have ARRIVED and passed the count check
                    // (`handleReply`, `CollectTxIds`: `mpSnapshot <- atomically
                    // mempoolGetSnapshot`). Each id is looked up in turn; Haskell's snapshot is
                    // one atomic view. A tx that enters the pool in between is then fetched or
                    // not by a race that is harmless: the mempool refuses a duplicate.
                    window.announced(&ids, &known);
                }
                // Legal only in the blocking state (`StTxIds StBlocking`).
                (Awaited::TxIds { blocking: true, .. }, TxSubmissionMessage::MsgDone) => {
                    tracing::debug!(?stats, "txsubmission: client sent MsgDone");
                    return Ok(stats);
                }
                (Awaited::Txs(requested), TxSubmissionMessage::MsgReplyTxs(txs)) => {
                    // Match the bodies to the requested ids by the id COMPUTED from
                    // each body, and check them ALL before anything is admitted.
                    let mut received: HashMap<TxId, (u8, Vec<u8>)> =
                        HashMap::with_capacity(txs.len());
                    // The ids in reply order, so the offending id reported is the
                    // first unrequested one of the reply, not a hash-order accident.
                    let mut reply_order: Vec<TxId> = Vec::with_capacity(txs.len());
                    for (era_id, body) in txs {
                        let id =
                            txid_of(era_id, &body).map_err(|reason| ProtocolError::CborDecode {
                                protocol: "TxSubmission2",
                                reason: format!(
                                    "MsgReplyTxs: GenTx of era {era_id} does not decode: {reason}"
                                ),
                            })?;
                        reply_order.push(id);
                        received.insert(id, (era_id, body));
                    }
                    if let Some(id) = reply_order.iter().find(|id| !requested.contains(id)) {
                        return Err(ProtocolError::TxNotRequested {
                            protocol: "TxSubmission2",
                            tx_id: *id,
                        });
                    }
                    stats.txs_received += received.len() as u64;

                    let (ready, settled) = window.delivered(&requested, received);
                    // The era is the one the peer tagged the `GenTx` with.
                    for (id, era_id, tx_bytes) in ready {
                        match on_tx(era_id, id, tx_bytes).await {
                            TxAdmission::Accepted => stats.txs_accepted += 1,
                            TxAdmission::Rejected => stats.txs_rejected += 1,
                            TxAdmission::ConvictUndecodable => {
                                return Err(ProtocolError::CborDecode {
                                    protocol: "TxSubmission2",
                                    reason: format!(
                                        "GenTx of era {era_id} (txid {}) does not decode \
                                         in its tagged era",
                                        hex::encode(id)
                                    ),
                                });
                            }
                            TxAdmission::TimedOut { elapsed } => {
                                return Err(ProtocolError::MempoolTimeout {
                                    protocol: "TxSubmission2",
                                    elapsed,
                                });
                            }
                            TxAdmission::Convict => {
                                return Err(ProtocolError::IntegrityViolation {
                                    protocol: "TxSubmission2",
                                    reason: format!(
                                        "delivered tx {} was convicted at admission",
                                        hex::encode(id)
                                    ),
                                });
                            }
                        }
                    }
                    window.to_ack += settled;
                }
                (request, other) => {
                    return Err(ProtocolError::StateViolation {
                        protocol: "TxSubmission2",
                        expected: match request {
                            Awaited::TxIds { blocking: true, .. } => "MsgReplyTxIds or MsgDone",
                            Awaited::TxIds { .. } => "MsgReplyTxIds",
                            Awaited::Txs(_) => "MsgReplyTxs",
                        }
                        .to_string(),
                        actual: format!("{other:?}"),
                    });
                }
            }
        }
    }

    /// `serverReqTxs`, then `serverReqTxIds`: the next txs, and more ids if the window has room.
    async fn request_txs_and_ids(
        channel: &mut MuxChannel,
        window: &mut Window,
        awaited: &mut VecDeque<Awaited>,
    ) -> Result<(), ProtocolError> {
        let txs: Vec<(u8, TxId)> =
            std::iter::from_fn(|| window.available.pop_first().map(|(id, era)| (era, id)))
                .take(MAX_TXS_PER_REQUEST)
                .collect();
        awaited.push_back(Awaited::Txs(txs.iter().map(|(_, id)| *id).collect()));
        let request = encode_message(&TxSubmissionMessage::MsgRequestTxs(txs));
        channel.send(request).await.map_err(ProtocolError::from)?;
        Self::request_tx_ids(channel, window, awaited, false).await
    }

    /// Ask for as many ids as the window has room for, and acknowledge what is settled. With no
    /// room nothing is sent, and the acknowledgement waits for the next request.
    async fn request_tx_ids(
        channel: &mut MuxChannel,
        window: &mut Window,
        awaited: &mut VecDeque<Awaited>,
        blocking: bool,
    ) -> Result<(), ProtocolError> {
        let req_count = MAX_UNACKED
            .saturating_sub(window.unacked.len() as u16)
            .saturating_sub(window.ids_in_flight)
            .min(MAX_TX_IDS_PER_REQUEST);
        if req_count == 0 {
            return Ok(());
        }
        let ack_count = std::mem::take(&mut window.to_ack);
        tracing::debug!(
            blocking,
            ack_count,
            req_count,
            unacked = window.unacked.len(),
            in_flight = awaited.len(),
            "txsubmission2 server: sending MsgRequestTxIds"
        );
        window.ids_in_flight += req_count;
        awaited.push_back(Awaited::TxIds {
            blocking,
            req_count,
        });
        let request = encode_message(&TxSubmissionMessage::MsgRequestTxIds {
            blocking,
            ack_count,
            req_count,
        });
        channel.send(request).await.map_err(ProtocolError::from)
    }
}

/// Statistics from a TxSubmission2 session.
#[derive(Debug, Clone, Default)]
pub struct TxSubmissionStats {
    /// Number of tx IDs received from the remote peer.
    pub tx_ids_received: u64,
    /// Number of full transactions received.
    pub txs_received: u64,
    /// Number of transactions that passed validation.
    pub txs_accepted: u64,
    /// Number of transactions that failed validation.
    pub txs_rejected: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use tokio::sync::mpsc;

    /// The test txid: the first 32 bytes of the body, zero padded. A test announces the id of
    /// the body it will deliver, as an honest peer announces the hash of its tx.
    fn id_of(_era: u8, body: &[u8]) -> Result<[u8; 32], String> {
        let mut id = [0u8; 32];
        let n = body.len().min(32);
        id[..n].copy_from_slice(&body[..n]);
        Ok(id)
    }

    fn padded(body: &[u8]) -> [u8; 32] {
        id_of(0, body).unwrap()
    }

    type Egress = mpsc::Receiver<(u16, crate::mux::Direction, Bytes)>;

    async fn next(egress: &mut Egress) -> TxSubmissionMessage {
        let (_, _, bytes) = egress.recv().await.expect("the server sends a message");
        decode_message(&bytes).unwrap()
    }

    async fn send(ingress: &mpsc::Sender<Bytes>, message: TxSubmissionMessage) {
        let bytes = Bytes::from(encode_message(&message));
        ingress.send(bytes).await.expect("the server listens");
    }

    fn ids_request(blocking: bool, ack_count: u16, req_count: u16) -> TxSubmissionMessage {
        TxSubmissionMessage::MsgRequestTxIds {
            blocking,
            ack_count,
            req_count,
        }
    }

    fn announce(ids: &[TxId]) -> TxSubmissionMessage {
        let announced = ids.iter().map(|id| TxIdAndSize {
            era_id: 6,
            tx_id: *id,
            size_in_bytes: 100,
        });
        TxSubmissionMessage::MsgReplyTxIds(announced.collect())
    }

    fn make_test_channel() -> (
        MuxChannel,
        mpsc::Receiver<(u16, crate::mux::Direction, Bytes)>,
        mpsc::Sender<Bytes>,
    ) {
        let (egress_tx, egress_rx) = mpsc::channel(64);
        let (ingress_tx, ingress_rx) = mpsc::channel(64);
        let channel = MuxChannel::new(
            4,
            crate::mux::Direction::ResponderDir,
            egress_tx,
            ingress_rx,
            1_000_000,
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        (channel, egress_rx, ingress_tx)
    }

    /// Drive a server to the state after `replies`, then say nothing. Returns
    /// how long it waited, or `None` if it was still waiting after an hour.
    async fn silence_after(replies: Vec<TxSubmissionMessage>) -> Option<u64> {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let server = tokio::spawn(async move {
            TxSubmissionServer::run(
                &mut channel,
                |_| false,
                id_of,
                |_era, _tx_id, _tx_bytes| async { TxAdmission::Accepted },
            )
            .await
        });
        for reply in replies {
            ingress_tx
                .send(Bytes::from(encode_message(&reply)))
                .await
                .unwrap();
            egress_rx.recv().await.expect("the next request");
        }
        let start = tokio::time::Instant::now();
        match tokio::time::timeout(std::time::Duration::from_secs(3600), server).await {
            Ok(end) => {
                assert!(end.unwrap().is_err());
                Some(start.elapsed().as_secs())
            }
            Err(_) => None,
        }
    }

    /// The first `MsgRequestTxIds` is sent `init_delay` after the peer's `MsgInit`, and nothing
    /// before it (`threadDelay delay` ahead of `serverIdle`, `Inbound/V1.hs` L141-144).
    #[tokio::test(start_paused = true)]
    async fn the_first_request_waits_for_the_init_delay() {
        use std::time::Duration;
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let _server = tokio::spawn(async move {
            TxSubmissionServer::run_after(
                Duration::from_secs(60),
                &mut channel,
                |_| false,
                id_of,
                |_era, _tx_id, _tx_bytes| async { TxAdmission::Accepted },
            )
            .await
        });
        send(&ingress_tx, TxSubmissionMessage::MsgInit).await;
        let start = tokio::time::Instant::now();
        let early = tokio::time::timeout(Duration::from_millis(59_999), egress_rx.recv()).await;
        assert!(early.is_err(), "a request before the delay is over");
        let (_, _, bytes) = tokio::time::timeout(Duration::from_secs(1), egress_rx.recv())
            .await
            .expect("the request once the delay is over")
            .expect("the server is running");
        assert_eq!(start.elapsed(), Duration::from_secs(60));
        assert!(matches!(
            decode_message(&bytes).unwrap(),
            TxSubmissionMessage::MsgRequestTxIds { blocking: true, .. }
        ));
    }

    /// No delay, no wait: the request follows `MsgInit` at once (`NoTxSubmissionInitDelay`).
    #[tokio::test(start_paused = true)]
    async fn without_an_init_delay_the_first_request_is_sent_at_once() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let _server = tokio::spawn(async move {
            TxSubmissionServer::run_after(
                std::time::Duration::ZERO,
                &mut channel,
                |_| false,
                id_of,
                |_era, _tx_id, _tx_bytes| async { TxAdmission::Accepted },
            )
            .await
        });
        send(&ingress_tx, TxSubmissionMessage::MsgInit).await;
        let start = tokio::time::Instant::now();
        egress_rx.recv().await.expect("the first request");
        assert_eq!(start.elapsed(), std::time::Duration::ZERO);
    }

    /// `timeLimitsTxSubmission2` (ouroboros-network 2.1.1.0
    /// `TxSubmission2/Codec.hs` L83-87): `StTxs` and a non-blocking `StTxIds`
    /// have 10 s, a blocking `StTxIds` no limit.
    #[tokio::test(start_paused = true)]
    async fn a_peer_that_withholds_requested_txs_is_given_10_seconds() {
        let ids = TxSubmissionMessage::MsgReplyTxIds(vec![TxIdAndSize {
            era_id: 6,
            tx_id: padded(b"tx"),
            size_in_bytes: 2,
        }]);
        assert_eq!(
            silence_after(vec![TxSubmissionMessage::MsgInit, ids.clone()]).await,
            Some(10)
        );
        let txs = TxSubmissionMessage::MsgReplyTxs(vec![(6, b"tx".to_vec())]);
        assert_eq!(
            silence_after(vec![TxSubmissionMessage::MsgInit, ids, txs]).await,
            Some(10),
            "the request for ids behind the one for txs"
        );
        assert_eq!(
            silence_after(vec![TxSubmissionMessage::MsgInit]).await,
            None
        );
    }

    #[tokio::test]
    async fn server_blocking_mode_matches_haskell_invariants() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();

        let handle = tokio::spawn(async move {
            TxSubmissionServer::run(
                &mut channel,
                |_| false,
                id_of,
                |_era, _tx_id, _tx_bytes| async { TxAdmission::Accepted },
            )
            .await
        });

        // Send MsgInit
        let init = encode_message(&TxSubmissionMessage::MsgInit);
        ingress_tx.send(Bytes::from(init)).await.unwrap();

        // Read first MsgRequestTxIds — MUST be blocking (unacked is empty).
        // The Haskell txSubmissionOutbound enforces:
        //   non-blocking when unacked is empty → ProtocolErrorRequestNonBlocking
        let (_, _, req) = egress_rx.recv().await.unwrap();
        if let TxSubmissionMessage::MsgRequestTxIds {
            blocking,
            ack_count,
            ..
        } = decode_message(&req).unwrap()
        {
            assert!(
                blocking,
                "first request must be blocking (unacked is empty)"
            );
            assert_eq!(ack_count, 0, "first request must have ack_count=0");
        } else {
            panic!("expected MsgRequestTxIds");
        }

        // The peer ends the protocol (allowed in the blocking state with no txs). An empty
        // MsgReplyTxIds to the blocking request is a codec failure instead (see the test
        // `an_empty_reply_to_a_blocking_request_is_a_codec_failure`).
        let done = encode_message(&TxSubmissionMessage::MsgDone);
        ingress_tx.send(Bytes::from(done)).await.unwrap();

        let result = handle.await.unwrap().unwrap();
        assert_eq!(result.tx_ids_received, 0);
    }

    #[tokio::test]
    async fn server_receives_and_validates_txs() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();

        let accepted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let accepted_clone = accepted.clone();

        let handle = tokio::spawn(async move {
            TxSubmissionServer::run(
                &mut channel,
                |_| false,
                id_of,
                move |era, tx_id, tx_bytes| {
                    accepted_clone.lock().unwrap().push((tx_id, tx_bytes, era));
                    async { TxAdmission::Accepted } // accept all
                },
            )
            .await
        });

        // Send MsgInit
        ingress_tx
            .send(Bytes::from(encode_message(&TxSubmissionMessage::MsgInit)))
            .await
            .unwrap();

        // Read first request
        let _ = egress_rx.recv().await.unwrap();

        // Reply with one tx ID
        let reply = encode_message(&TxSubmissionMessage::MsgReplyTxIds(vec![TxIdAndSize {
            era_id: 6,
            tx_id: padded(&[0x01, 0x02]),
            size_in_bytes: 100,
        }]));
        ingress_tx.send(Bytes::from(reply)).await.unwrap();

        // Read MsgRequestTxs
        let (_, _, req_txs) = egress_rx.recv().await.unwrap();
        assert!(matches!(
            decode_message(&req_txs).unwrap(),
            TxSubmissionMessage::MsgRequestTxs(_)
        ));

        // Reply with tx body — (era_id, tx_cbor) tuple
        let reply_txs = encode_message(&TxSubmissionMessage::MsgReplyTxs(vec![(
            6u8,
            vec![0x01, 0x02],
        )]));
        ingress_tx.send(Bytes::from(reply_txs)).await.unwrap();

        // The request for more ids was sent right behind the one for the tx.
        assert_eq!(next(&mut egress_rx).await, ids_request(false, 0, 3));
        send(&ingress_tx, announce(&[])).await;
        assert_eq!(
            next(&mut egress_rx).await,
            ids_request(true, 1, 3),
            "should acknowledge received tx IDs"
        );

        // Send MsgDone
        ingress_tx
            .send(Bytes::from(encode_message(&TxSubmissionMessage::MsgDone)))
            .await
            .unwrap();

        let stats = handle.await.unwrap().unwrap();
        assert_eq!(stats.tx_ids_received, 1);
        assert_eq!(stats.txs_received, 1);
        assert_eq!(stats.txs_accepted, 1);

        let accepted = accepted.lock().unwrap();
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].0, padded(&[0x01, 0x02]));
        assert_eq!(accepted[0].1, vec![0x01, 0x02]);
        // the era the peer tagged the GenTx with reaches the callback
        assert_eq!(accepted[0].2, 6);
    }

    /// Helper: generate N unique TxIdAndSize entries with distinct tx_id bytes.
    fn make_tx_ids(n: usize, start_byte: u8) -> Vec<TxIdAndSize> {
        (0..n)
            .map(|i| {
                let mut id = [0u8; 32];
                // Use two bytes to support up to 65535 unique IDs.
                id[0] = start_byte;
                id[1] = (i >> 8) as u8;
                id[2] = (i & 0xFF) as u8;
                TxIdAndSize {
                    era_id: 6,
                    tx_id: id,
                    size_in_bytes: 100,
                }
            })
            .collect()
    }

    #[tokio::test]
    async fn server_rejects_reply_exceeding_request() {
        // Peer sends 4 tx IDs when only MAX_TX_IDS_PER_REQUEST (3) were requested.
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();

        let handle = tokio::spawn(async move {
            TxSubmissionServer::run(
                &mut channel,
                |_| false,
                id_of,
                |_era, _tx_id, _tx_bytes| async { TxAdmission::Accepted },
            )
            .await
        });

        // MsgInit
        ingress_tx
            .send(Bytes::from(encode_message(&TxSubmissionMessage::MsgInit)))
            .await
            .unwrap();

        // Read first request
        let _ = egress_rx.recv().await.unwrap();

        // Reply with 4 tx IDs (exceeds the 3 requested)
        let too_many = make_tx_ids(4, 0xBB);
        let reply = encode_message(&TxSubmissionMessage::MsgReplyTxIds(too_many));
        ingress_tx.send(Bytes::from(reply)).await.unwrap();

        let result = handle.await.unwrap();
        assert!(result.is_err(), "server should reject oversized reply");
        let err = result.unwrap_err();
        assert!(
            matches!(err, ProtocolError::BoundsExceeded { .. }),
            "expected BoundsExceeded, got: {err:?}"
        );
    }

    /// B8: Server must disconnect (StateViolation) when peer sends wrong message
    /// type instead of MsgReplyTxs after a MsgRequestTxs.
    ///
    /// Before the exhaustive match fix, an `if let` silently fell through,
    /// leaving inflight entries forever and eventually stalling the pipeline at
    /// MAX_INFLIGHT_TX_IDS.
    #[tokio::test]
    async fn server_rejects_wrong_reply_to_request_txs() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();

        let handle = tokio::spawn(async move {
            TxSubmissionServer::run(
                &mut channel,
                |_| false,
                id_of,
                |_era, _tx_id, _tx_bytes| async { TxAdmission::Accepted },
            )
            .await
        });

        // MsgInit
        ingress_tx
            .send(Bytes::from(encode_message(&TxSubmissionMessage::MsgInit)))
            .await
            .unwrap();

        // Read first MsgRequestTxIds
        let _ = egress_rx.recv().await.unwrap();

        // Reply with one tx ID so the server will send MsgRequestTxs.
        let reply = encode_message(&TxSubmissionMessage::MsgReplyTxIds(vec![TxIdAndSize {
            era_id: 6,
            tx_id: [0xDD; 32],
            size_in_bytes: 50,
        }]));
        ingress_tx.send(Bytes::from(reply)).await.unwrap();

        // Read MsgRequestTxs
        let (_, _, req) = egress_rx.recv().await.unwrap();
        assert!(matches!(
            decode_message(&req).unwrap(),
            TxSubmissionMessage::MsgRequestTxs(_)
        ));

        // Send MsgReplyTxIds instead of MsgReplyTxs — agency violation.
        let wrong_reply = encode_message(&TxSubmissionMessage::MsgReplyTxIds(vec![TxIdAndSize {
            era_id: 6,
            tx_id: [0xEE; 32],
            size_in_bytes: 50,
        }]));
        ingress_tx.send(Bytes::from(wrong_reply)).await.unwrap();

        let result = handle.await.unwrap();
        assert!(
            result.is_err(),
            "wrong reply to MsgRequestTxs should be a protocol error"
        );
        assert!(
            matches!(
                result.unwrap_err(),
                ProtocolError::StateViolation {
                    protocol: "TxSubmission2",
                    ..
                }
            ),
            "expected StateViolation"
        );
    }

    /// #864: when the callback convicts the peer (the delivered body's canonical
    /// id != the attested txid), the server must return a fatal
    /// `IntegrityViolation` that drops the connection — not silently continue.
    #[tokio::test]
    async fn server_convicts_peer_on_txid_mismatch() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();

        let handle = tokio::spawn(async move {
            // Callback simulates the node's blake2b(body) check failing.
            TxSubmissionServer::run(
                &mut channel,
                |_| false,
                id_of,
                |_era, _tx_id, _tx_bytes| async { TxAdmission::Convict },
            )
            .await
        });

        ingress_tx
            .send(Bytes::from(encode_message(&TxSubmissionMessage::MsgInit)))
            .await
            .unwrap();
        let _ = egress_rx.recv().await.unwrap();

        // Advertise one txid so the server requests the body.
        let reply = encode_message(&TxSubmissionMessage::MsgReplyTxIds(vec![TxIdAndSize {
            era_id: 6,
            tx_id: padded(&[0x01, 0x02]),
            size_in_bytes: 100,
        }]));
        ingress_tx.send(Bytes::from(reply)).await.unwrap();

        // Read MsgRequestTxs.
        let (_, _, req_txs) = egress_rx.recv().await.unwrap();
        assert!(matches!(
            decode_message(&req_txs).unwrap(),
            TxSubmissionMessage::MsgRequestTxs(_)
        ));

        // Deliver a body — the callback will convict regardless of content.
        let reply_txs = encode_message(&TxSubmissionMessage::MsgReplyTxs(vec![(
            6u8,
            vec![0x01, 0x02],
        )]));
        ingress_tx.send(Bytes::from(reply_txs)).await.unwrap();

        let result = handle.await.unwrap();
        assert!(
            matches!(
                result,
                Err(ProtocolError::IntegrityViolation {
                    protocol: "TxSubmission2",
                    ..
                })
            ),
            "txid mismatch must convict the peer with IntegrityViolation, got: {result:?}"
        );
    }

    /// An undecodable `GenTx` is reported as a codec failure, not as an id mismatch.
    #[tokio::test]
    async fn server_convicts_peer_on_an_undecodable_tx_as_a_codec_failure() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();

        let handle = tokio::spawn(async move {
            // Callback simulates the node's blake2b(body) check failing.
            TxSubmissionServer::run(
                &mut channel,
                |_| false,
                id_of,
                |_era, _tx_id, _tx_bytes| async { TxAdmission::ConvictUndecodable },
            )
            .await
        });

        ingress_tx
            .send(Bytes::from(encode_message(&TxSubmissionMessage::MsgInit)))
            .await
            .unwrap();
        let _ = egress_rx.recv().await.unwrap();

        // Advertise one txid so the server requests the body.
        let reply = encode_message(&TxSubmissionMessage::MsgReplyTxIds(vec![TxIdAndSize {
            era_id: 6,
            tx_id: padded(&[0x01, 0x02]),
            size_in_bytes: 100,
        }]));
        ingress_tx.send(Bytes::from(reply)).await.unwrap();

        // Read MsgRequestTxs.
        let (_, _, req_txs) = egress_rx.recv().await.unwrap();
        assert!(matches!(
            decode_message(&req_txs).unwrap(),
            TxSubmissionMessage::MsgRequestTxs(_)
        ));

        // Deliver a body — the callback will convict regardless of content.
        let reply_txs = encode_message(&TxSubmissionMessage::MsgReplyTxs(vec![(
            6u8,
            vec![0x01, 0x02],
        )]));
        ingress_tx.send(Bytes::from(reply_txs)).await.unwrap();

        let result = handle.await.unwrap();
        assert!(
            matches!(
                result,
                Err(ProtocolError::CborDecode {
                    protocol: "TxSubmission2",
                    ..
                })
            ),
            "an undecodable tx is a codec failure, not an id mismatch, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn server_normal_flow_within_bounds() {
        // Normal flow: peer sends exactly MAX_TX_IDS_PER_REQUEST IDs, all accepted.
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();

        let handle = tokio::spawn(async move {
            TxSubmissionServer::run(
                &mut channel,
                |_| false,
                id_of,
                |_era, _tx_id, _tx_bytes| async { TxAdmission::Accepted },
            )
            .await
        });

        // MsgInit
        ingress_tx
            .send(Bytes::from(encode_message(&TxSubmissionMessage::MsgInit)))
            .await
            .unwrap();

        // Read first request
        let _ = egress_rx.recv().await.unwrap();

        // Reply with exactly 3 tx IDs (within bounds)
        let ids = make_tx_ids(MAX_TX_IDS_PER_REQUEST as usize, 0xCC);
        send(&ingress_tx, TxSubmissionMessage::MsgReplyTxIds(ids)).await;

        // Two requests for txs, each with one for ids behind it.
        for count in [MAX_TXS_PER_REQUEST, 1] {
            let TxSubmissionMessage::MsgRequestTxs(fetch_ids) = next(&mut egress_rx).await else {
                panic!("expected MsgRequestTxs");
            };
            assert_eq!(fetch_ids.len(), count);
            assert_eq!(next(&mut egress_rx).await, ids_request(false, 0, 3));
            let txs = fetch_ids.iter().map(|(era, id)| (*era, id[..3].to_vec()));
            send(&ingress_tx, TxSubmissionMessage::MsgReplyTxs(txs.collect())).await;
            send(&ingress_tx, announce(&[])).await;
        }
        assert_eq!(next(&mut egress_rx).await, ids_request(true, 3, 3));

        // Send MsgDone
        ingress_tx
            .send(Bytes::from(encode_message(&TxSubmissionMessage::MsgDone)))
            .await
            .unwrap();

        let stats = handle.await.unwrap().unwrap();
        assert_eq!(stats.tx_ids_received, MAX_TX_IDS_PER_REQUEST as u64);
        assert_eq!(stats.txs_received, MAX_TX_IDS_PER_REQUEST as u64);
        assert_eq!(stats.txs_accepted, MAX_TX_IDS_PER_REQUEST as u64);
    }

    /// One server session in which the peer answers a `MsgRequestTxs` with a `MsgReplyTxs`
    /// whose encoding is exactly `message_len` bytes (one tx, advertised at that size). Returns
    /// the session result and how many txs reached the admission callback.
    async fn reply_txs_of_message_len(
        message_len: usize,
    ) -> (Result<TxSubmissionStats, ProtocolError>, usize) {
        let (egress_tx, mut egress_rx) = mpsc::channel(64);
        let (ingress_tx, ingress_rx) = mpsc::channel(64);
        // The mux ingress limit sits above the message limit, so the message limit decides.
        let mut channel = MuxChannel::new(
            4,
            crate::mux::Direction::ResponderDir,
            egress_tx,
            ingress_rx,
            8 * 1024 * 1024,
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        let admitted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let admitted_cb = admitted.clone();
        let handle = tokio::spawn(async move {
            TxSubmissionServer::run(
                &mut channel,
                |_| false,
                id_of,
                move |_era, _id, _bytes| {
                    admitted_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async { TxAdmission::Accepted }
                },
            )
            .await
        });

        ingress_tx
            .send(Bytes::from(encode_message(&TxSubmissionMessage::MsgInit)))
            .await
            .unwrap();
        let _ = egress_rx.recv().await.unwrap();
        let reply = encode_message(&TxSubmissionMessage::MsgReplyTxIds(vec![TxIdAndSize {
            era_id: 6,
            tx_id: [0x5A; 32],
            size_in_bytes: u32::try_from(message_len).unwrap(),
        }]));
        ingress_tx.send(Bytes::from(reply)).await.unwrap();
        let (_, _, req_txs) = egress_rx.recv().await.unwrap();
        assert!(matches!(
            decode_message(&req_txs).unwrap(),
            TxSubmissionMessage::MsgRequestTxs(_)
        ));
        assert_eq!(next(&mut egress_rx).await, ids_request(false, 0, 3));

        let encode = |n: usize| {
            encode_message(&TxSubmissionMessage::MsgReplyTxs(vec![(
                6u8,
                vec![0x5A; n],
            )]))
        };
        let overhead = encode(message_len - 100).len() - (message_len - 100);
        let reply_txs = encode(message_len - overhead);
        assert_eq!(
            reply_txs.len(),
            message_len,
            "the message has the length asked"
        );
        ingress_tx.send(Bytes::from(reply_txs)).await.unwrap();

        // An honest session goes on to ask for more ids; end it with MsgDone. The other one may
        // have ended before this reply.
        let _ = ingress_tx
            .send(Bytes::from(encode_message(&announce(&[]))))
            .await;
        if let Some((_, _, next)) = egress_rx.recv().await {
            assert_eq!(decode_message(&next).unwrap(), ids_request(true, 1, 3));
            send(&ingress_tx, TxSubmissionMessage::MsgDone).await;
        }
        let result = handle.await.unwrap();
        (result, admitted.load(std::sync::atomic::Ordering::SeqCst))
    }

    /// `MsgReplyTxs` above `largeByteLimit` (2 500 000 bytes) ends the session with a protocol
    /// error, and nothing is decoded or admitted: Haskell's driver throws `ExceededSizeLimit`.
    #[tokio::test]
    async fn a_reply_txs_over_the_large_byte_limit_ends_the_session_unadmitted() {
        let (result, admitted) = reply_txs_of_message_len(2_500_001).await;
        assert!(
            matches!(
                &result,
                Err(ProtocolError::BoundsExceeded {
                    protocol: "TxSubmission2",
                    reason
                }) if reason.contains("ExceededSizeLimit")
            ),
            "expected the size-limit protocol error, got {result:?}"
        );
        assert_eq!(admitted, 0, "nothing reached admission");
    }

    /// A `MsgReplyTxs` of exactly `largeByteLimit` bytes is accepted (the limit is exceeded
    /// only by more bytes than it).
    #[tokio::test]
    async fn a_reply_txs_of_exactly_the_large_byte_limit_is_accepted() {
        let (result, admitted) = reply_txs_of_message_len(2_500_000).await;
        let stats = result.expect("a message at the limit is accepted");
        assert_eq!(stats.txs_accepted, 1);
        assert_eq!(admitted, 1);
    }

    /// A peer announces a txid the mempool already holds: the next message we send is a
    /// `MsgRequestTxIds` acknowledging it, never a `MsgRequestTxs` for it, and nothing reaches
    /// admission. (ouroboros-network-2.0.0.0 `Inbound/V1.hs` `acknowledgeTxIds`.)
    #[tokio::test]
    async fn a_txid_already_in_the_mempool_is_acknowledged_not_requested() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let admitted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let admitted_cb = admitted.clone();
        let handle = tokio::spawn(async move {
            TxSubmissionServer::run(
                &mut channel,
                |id| id == &[0xAA; 32],
                id_of,
                move |_era, _id, _bytes| {
                    admitted_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async { TxAdmission::Accepted }
                },
            )
            .await
        });
        ingress_tx
            .send(Bytes::from(encode_message(&TxSubmissionMessage::MsgInit)))
            .await
            .unwrap();
        let _ = egress_rx.recv().await.unwrap();
        let reply = encode_message(&TxSubmissionMessage::MsgReplyTxIds(vec![TxIdAndSize {
            era_id: 6,
            tx_id: [0xAA; 32],
            size_in_bytes: 100,
        }]));
        ingress_tx.send(Bytes::from(reply)).await.unwrap();

        let (_, _, next) = egress_rx.recv().await.unwrap();
        match decode_message(&next).unwrap() {
            TxSubmissionMessage::MsgRequestTxIds { ack_count, .. } => assert_eq!(ack_count, 1),
            other => panic!("expected MsgRequestTxIds acknowledging 1, got {other:?}"),
        }
        ingress_tx
            .send(Bytes::from(encode_message(&TxSubmissionMessage::MsgDone)))
            .await
            .unwrap();
        let stats = handle.await.unwrap().unwrap();
        assert_eq!(stats.tx_ids_received, 1);
        assert_eq!(stats.txs_received, 0);
        assert_eq!(admitted.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// Of a batch, only the txids the mempool lacks are requested; every announced txid is
    /// acknowledged afterwards.
    #[tokio::test]
    async fn only_the_unknown_txids_of_a_batch_are_requested() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let handle = tokio::spawn(async move {
            TxSubmissionServer::run(
                &mut channel,
                |id| id == &[0xAA; 32],
                id_of,
                |_, _, _| async { TxAdmission::Accepted },
            )
            .await
        });
        ingress_tx
            .send(Bytes::from(encode_message(&TxSubmissionMessage::MsgInit)))
            .await
            .unwrap();
        let _ = egress_rx.recv().await.unwrap();
        let ids = vec![
            TxIdAndSize {
                era_id: 6,
                tx_id: [0xAA; 32],
                size_in_bytes: 100,
            },
            TxIdAndSize {
                era_id: 6,
                tx_id: padded(&[0x01]),
                size_in_bytes: 100,
            },
        ];
        ingress_tx
            .send(Bytes::from(encode_message(
                &TxSubmissionMessage::MsgReplyTxIds(ids),
            )))
            .await
            .unwrap();
        let (_, _, req) = egress_rx.recv().await.unwrap();
        match decode_message(&req).unwrap() {
            TxSubmissionMessage::MsgRequestTxs(pairs) => {
                assert_eq!(pairs, vec![(6u8, padded(&[0x01]))])
            }
            other => panic!("expected MsgRequestTxs for the unknown id only, got {other:?}"),
        }
        // The known id is acknowledged at once, the other one when its tx has been handled.
        assert_eq!(next(&mut egress_rx).await, ids_request(false, 1, 3));
        send(
            &ingress_tx,
            TxSubmissionMessage::MsgReplyTxs(vec![(6u8, vec![0x01])]),
        )
        .await;
        send(&ingress_tx, announce(&[])).await;
        assert_eq!(next(&mut egress_rx).await, ids_request(true, 1, 3));
        drop(ingress_tx);
        let _ = handle.await;
    }

    /// The mempool is read when the ids ARRIVE (V1 reads `mempoolGetSnapshot` after receiving
    /// `MsgReplyTxIds`), not when they were requested: a tx that enters the pool in between is
    /// known.
    #[tokio::test]
    async fn the_mempool_is_read_when_the_ids_arrive() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let in_pool = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let in_pool_k = in_pool.clone();
        let handle = tokio::spawn(async move {
            TxSubmissionServer::run(
                &mut channel,
                move |_| in_pool_k.load(std::sync::atomic::Ordering::SeqCst),
                id_of,
                |_, _, _| async { TxAdmission::Accepted },
            )
            .await
        });
        ingress_tx
            .send(Bytes::from(encode_message(&TxSubmissionMessage::MsgInit)))
            .await
            .unwrap();
        // The request for ids is out; only now does the tx enter the pool.
        let _ = egress_rx.recv().await.unwrap();
        in_pool.store(true, std::sync::atomic::Ordering::SeqCst);
        let reply = encode_message(&TxSubmissionMessage::MsgReplyTxIds(vec![TxIdAndSize {
            era_id: 6,
            tx_id: [0xCC; 32],
            size_in_bytes: 100,
        }]));
        ingress_tx.send(Bytes::from(reply)).await.unwrap();
        let (_, _, next) = egress_rx.recv().await.unwrap();
        assert!(
            matches!(
                decode_message(&next).unwrap(),
                TxSubmissionMessage::MsgRequestTxIds { ack_count: 1, .. }
            ),
            "known at arrival, so acknowledged and not requested"
        );
        drop(ingress_tx);
        let _ = handle.await;
    }

    /// Drive one session: announce `bodies` (ids computed from them) and answer every request
    /// until the server blocks for new ids. A `MsgRequestTxs` is answered with the bodies of
    /// `reply` that it asks for, in `reply`'s order, and with those that were never announced.
    /// Returns the admitted `(id, body)` list in admission order, how many ids were
    /// acknowledged, and the session result once ended.
    async fn session(
        bodies: &[&[u8]],
        reply: Vec<Vec<u8>>,
        id_of_fn: fn(u8, &[u8]) -> Result<[u8; 32], String>,
    ) -> (
        Vec<([u8; 32], Vec<u8>)>,
        Option<u16>,
        Result<TxSubmissionStats, ProtocolError>,
    ) {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let admitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let admitted_cb = admitted.clone();
        let handle = tokio::spawn(async move {
            TxSubmissionServer::run(
                &mut channel,
                |_| false,
                id_of_fn,
                move |_era, id, body| {
                    admitted_cb.lock().unwrap().push((id, body));
                    async { TxAdmission::Accepted }
                },
            )
            .await
        });
        send(&ingress_tx, TxSubmissionMessage::MsgInit).await;
        assert_eq!(next(&mut egress_rx).await, ids_request(true, 0, 3));
        let ids: Vec<TxId> = bodies.iter().map(|b| padded(b)).collect();
        send(&ingress_tx, announce(&ids)).await;
        let mut acked = 0;
        let mut ack = None;
        while let Some((_, _, request)) = egress_rx.recv().await {
            let answer = match decode_message(&request).unwrap() {
                TxSubmissionMessage::MsgRequestTxs(requested) => {
                    let asked = |body: &Vec<u8>| {
                        let id = padded(body);
                        requested.iter().any(|(_, r)| *r == id) || !ids.contains(&id)
                    };
                    TxSubmissionMessage::MsgReplyTxs(
                        reply
                            .iter()
                            .filter(|body| asked(body))
                            .map(|body| (6u8, body.clone()))
                            .collect(),
                    )
                }
                TxSubmissionMessage::MsgRequestTxIds {
                    blocking,
                    ack_count,
                    ..
                } => {
                    acked += ack_count;
                    if blocking {
                        ack = Some(acked);
                        TxSubmissionMessage::MsgDone
                    } else {
                        announce(&[])
                    }
                }
                other => panic!("unexpected {other:?}"),
            };
            // Requests that were sent ahead can still be read after the server has ended.
            if ingress_tx
                .send(Bytes::from(encode_message(&answer)))
                .await
                .is_err()
            {
                break;
            }
        }
        let result = handle.await.unwrap();
        let admitted = admitted.lock().unwrap().clone();
        (admitted, ack, result)
    }

    /// A reply is matched to the requested ids by the id computed from each body: one of three
    /// omitted, the two delivered are admitted under their own ids, in announcement order (not
    /// in the ascending order they are requested in), and all three are acknowledged.
    #[tokio::test]
    async fn a_subset_reply_in_any_order_is_matched_by_computed_id() {
        let (a, b, c) = (vec![0x0A], vec![0x0B], vec![0x0C]);
        let (admitted, ack, result) =
            session(&[&c, &a, &b], vec![a.clone(), c.clone()], id_of).await;
        result.expect("no conviction");
        assert_eq!(ack, Some(3));
        assert_eq!(
            admitted,
            vec![(padded(&c), c.clone()), (padded(&a), a.clone())],
            "announcement order, own ids"
        );
        // Within one request the peer may answer in any order too.
        let (admitted, _, result) = session(&[&a, &b], vec![b.clone(), a.clone()], id_of).await;
        result.expect("no conviction");
        assert_eq!(admitted, vec![(padded(&a), a), (padded(&b), b)]);
    }

    /// A reply with no body at all is legal (every requested tx left the peer's mempool).
    #[tokio::test]
    async fn an_empty_reply_to_a_request_for_txs_is_legal() {
        let (admitted, ack, result) = session(&[&[0x0A], &[0x0B]], vec![], id_of).await;
        result.expect("no conviction");
        assert!(admitted.is_empty());
        assert_eq!(ack, Some(2));
    }

    /// A repeated body is admitted once.
    #[tokio::test]
    async fn a_repeated_body_is_admitted_once() {
        let a = vec![0x0A];
        let (admitted, _, result) = session(&[&a], vec![a.clone(), a.clone()], id_of).await;
        result.expect("no conviction");
        assert_eq!(admitted.len(), 1);
    }

    /// A body whose computed id was not requested ends the connection (`TxNotRequested`) and
    /// nothing of the reply is admitted, whatever its position.
    #[tokio::test]
    async fn an_unrequested_body_ends_the_connection_before_anything_is_admitted() {
        let (a, x) = (vec![0x0A], vec![0x0F]);
        let (admitted, _, result) =
            session(&[&a, &[0x0B]], vec![a.clone(), x.clone()], id_of).await;
        match result {
            Err(ProtocolError::TxNotRequested { tx_id, .. }) => assert_eq!(tx_id, padded(&x)),
            other => panic!("expected TxNotRequested, got {other:?}"),
        }
        assert!(admitted.is_empty(), "nothing of the message is admitted");
    }

    /// One undecodable body fails the whole `MsgReplyTxs`: nothing of it is admitted.
    #[tokio::test]
    async fn an_undecodable_body_fails_the_whole_reply() {
        fn refuse_empty(era: u8, body: &[u8]) -> Result<[u8; 32], String> {
            if body.is_empty() {
                Err("empty".to_string())
            } else {
                id_of(era, body)
            }
        }
        let a = vec![0x0A];
        let (admitted, _, result) =
            session(&[&a, &[0x00]], vec![a.clone(), vec![]], refuse_empty).await;
        assert!(
            matches!(result, Err(ProtocolError::CborDecode { .. })),
            "{result:?}"
        );
        assert!(admitted.is_empty());
    }

    /// A blocking `MsgReplyTxIds` with no ids is a codec failure in Haskell.
    #[tokio::test]
    async fn an_empty_reply_to_a_blocking_request_is_a_codec_failure() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let handle = tokio::spawn(async move {
            TxSubmissionServer::run(
                &mut channel,
                |_| false,
                id_of,
                |_, _, _| async { TxAdmission::Accepted },
            )
            .await
        });
        ingress_tx
            .send(Bytes::from(encode_message(&TxSubmissionMessage::MsgInit)))
            .await
            .unwrap();
        let _ = egress_rx.recv().await.unwrap();
        ingress_tx
            .send(Bytes::from(encode_message(
                &TxSubmissionMessage::MsgReplyTxIds(vec![]),
            )))
            .await
            .unwrap();
        let result = handle.await.unwrap();
        assert!(
            matches!(result, Err(ProtocolError::CborDecode { .. })),
            "{result:?}"
        );
    }

    /// The requests of V1 on the wire (`serverReqTxs`, `serverReqTxIds`): two txs at a time by
    /// ascending id, and right behind them, with no reply yet, a non-blocking request for three
    /// more ids. A tx whose predecessor has not come is neither admitted nor acknowledged.
    #[tokio::test]
    async fn txs_and_ids_are_requested_ahead_of_the_replies() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let admitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let admitted_cb = admitted.clone();
        let server = tokio::spawn(async move {
            let on_tx = move |_, id: TxId, _| {
                admitted_cb.lock().unwrap().push(id[0]);
                async { TxAdmission::Accepted }
            };
            TxSubmissionServer::run(&mut channel, |_| false, id_of, on_tx).await
        });
        let txs = |ids: &[u8]| {
            TxSubmissionMessage::MsgReplyTxs(ids.iter().map(|id| (6, vec![*id])).collect())
        };
        let request = |ids: &[u8]| {
            TxSubmissionMessage::MsgRequestTxs(ids.iter().map(|id| (6, padded(&[*id]))).collect())
        };
        send(&ingress_tx, TxSubmissionMessage::MsgInit).await;
        assert_eq!(next(&mut egress_rx).await, ids_request(true, 0, 3));

        let ids = [[3], [2], [1]].map(|id| padded(&id));
        send(&ingress_tx, announce(&ids)).await;
        assert_eq!(next(&mut egress_rx).await, request(&[1, 2]));
        assert_eq!(next(&mut egress_rx).await, ids_request(false, 0, 3));
        assert_eq!(next(&mut egress_rx).await, request(&[3]));
        assert_eq!(next(&mut egress_rx).await, ids_request(false, 0, 3));

        send(&ingress_tx, txs(&[1, 2])).await;
        send(&ingress_tx, announce(&[padded(&[4])])).await;
        assert_eq!(next(&mut egress_rx).await, request(&[4]));
        assert!(admitted.lock().unwrap().is_empty(), "3 was announced first");
        // Four ids unacknowledged and three in flight: room for three more.
        assert_eq!(next(&mut egress_rx).await, ids_request(false, 0, 3));

        send(&ingress_tx, txs(&[3])).await;
        send(&ingress_tx, announce(&[padded(&[5])])).await;
        assert_eq!(next(&mut egress_rx).await, request(&[5]));
        assert_eq!(*admitted.lock().unwrap(), [3, 2, 1]);
        assert_eq!(next(&mut egress_rx).await, ids_request(false, 3, 3));

        for reply in [txs(&[4]), announce(&[]), txs(&[5]), announce(&[])] {
            send(&ingress_tx, reply).await;
        }
        assert_eq!(next(&mut egress_rx).await, ids_request(true, 2, 3));
        send(&ingress_tx, TxSubmissionMessage::MsgDone).await;
        assert_eq!(server.await.unwrap().unwrap().txs_accepted, 5);
        assert_eq!(*admitted.lock().unwrap(), [3, 2, 1, 4, 5]);
    }

    /// `MsgDone` is legal only in the blocking state.
    #[tokio::test]
    async fn done_in_reply_to_a_non_blocking_request_is_a_violation() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let server = tokio::spawn(async move {
            let on_tx = |_, _, _| async { TxAdmission::Accepted };
            TxSubmissionServer::run(&mut channel, |_| false, id_of, on_tx).await
        });
        send(&ingress_tx, TxSubmissionMessage::MsgInit).await;
        next(&mut egress_rx).await;
        send(&ingress_tx, announce(&[padded(&[1])])).await;
        send(&ingress_tx, TxSubmissionMessage::MsgReplyTxs(vec![])).await;
        send(&ingress_tx, TxSubmissionMessage::MsgDone).await;
        assert!(matches!(
            server.await.unwrap(),
            Err(ProtocolError::StateViolation { .. })
        ));
    }

    /// A peer with more txs than the window, checked as `txSubmissionOutbound` checks it
    /// (`Outbound.hs` L113-122, L159-162, L185-186, L214-249): every tx is requested once and
    /// admitted in announcement order, and the window stays used.
    #[tokio::test]
    async fn a_long_backlog_is_fetched_within_the_outbound_sides_rules() {
        const TXS: u8 = 200;
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let admitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let admitted_cb = admitted.clone();
        let server = tokio::spawn(async move {
            let on_tx = move |_, id: TxId, _| {
                admitted_cb.lock().unwrap().push(id[1]);
                async { TxAdmission::Accepted }
            };
            TxSubmissionServer::run(&mut channel, |_| false, id_of, on_tx).await
        });
        send(&ingress_tx, TxSubmissionMessage::MsgInit).await;
        // Ids in no particular order: the first byte is a permutation of the place.
        let mut backlog = (0..TXS).map(|n| vec![n.wrapping_mul(77), n]);
        let mut unacked: VecDeque<TxId> = VecDeque::new();
        let mut requested = std::collections::HashSet::new();
        let mut most_ahead = 0;
        let mut unanswered = VecDeque::new();
        loop {
            // Take everything the server has sent before answering the oldest request.
            if unanswered.is_empty() {
                unanswered.push_back(next(&mut egress_rx).await);
            }
            tokio::task::yield_now().await;
            while let Ok((_, _, bytes)) = egress_rx.try_recv() {
                unanswered.push_back(decode_message(&bytes).unwrap());
            }
            most_ahead = most_ahead.max(unanswered.len());
            let answer = match unanswered.pop_front().unwrap() {
                TxSubmissionMessage::MsgRequestTxIds {
                    blocking,
                    ack_count,
                    req_count,
                } => {
                    assert!(usize::from(ack_count) <= unacked.len());
                    unacked.drain(..usize::from(ack_count));
                    assert!(unacked.len() + usize::from(req_count) <= 10);
                    assert!(req_count > 0);
                    assert_eq!(blocking, unacked.is_empty());
                    let ids: Vec<TxId> = backlog
                        .by_ref()
                        .take(usize::from(req_count))
                        .map(|body| padded(&body))
                        .collect();
                    if blocking && ids.is_empty() {
                        break;
                    }
                    unacked.extend(&ids);
                    announce(&ids)
                }
                TxSubmissionMessage::MsgRequestTxs(txs) => {
                    assert!((1..=2).contains(&txs.len()));
                    for (_, id) in &txs {
                        assert!(unacked.contains(id), "unavailable");
                        assert!(requested.insert(*id), "requested twice");
                    }
                    TxSubmissionMessage::MsgReplyTxs(
                        txs.iter().map(|(_, id)| (6, id[..2].to_vec())).collect(),
                    )
                }
                other => panic!("unexpected {other:?}"),
            };
            send(&ingress_tx, answer).await;
        }
        send(&ingress_tx, TxSubmissionMessage::MsgDone).await;
        assert_eq!(server.await.unwrap().unwrap().txs_accepted, u64::from(TXS));
        assert!(admitted.lock().unwrap().iter().copied().eq(0..TXS));
        assert!(most_ahead >= 4, "at most {most_ahead} requests in flight");
    }

    fn window_after(announcements: &[(&[u8], &[u8])]) -> Window {
        let mut window = Window::default();
        for (ids, known) in announcements {
            let ids = ids.iter().map(|id| TxIdAndSize {
                era_id: 6,
                tx_id: padded(&[*id]),
                size_in_bytes: 1,
            });
            window.announced(&ids.collect::<Vec<_>>(), |id| known.contains(&id[0]));
        }
        window
    }

    fn delivery(ids: &[u8]) -> HashMap<TxId, (u8, Vec<u8>)> {
        let txs = ids.iter().map(|id| (padded(&[*id]), (6, vec![*id])));
        txs.collect()
    }

    /// An id announced again while it is unacknowledged is requested once, admitted at its
    /// first place and acknowledged at both (`live`, `V1.hs` `handleReply`).
    #[test]
    fn a_repeated_announcement_is_settled_again_without_a_second_tx() {
        let mut window = window_after(&[(&[1, 2], &[]), (&[1], &[])]);
        assert_eq!(window.available.len(), 2);
        let (ready, settled) = window.delivered(&[padded(&[1])], delivery(&[1]));
        assert_eq!((ready.len(), settled), (1, 1));
        assert_eq!(window.buffered.get(&padded(&[1])), Some(&None));
        let (ready, settled) = window.delivered(&[padded(&[2])], delivery(&[2]));
        let ids: Vec<u8> = ready.iter().map(|(id, ..)| id[0]).collect();
        assert_eq!((ids, settled), (vec![2], 2), "the repeat has no tx");
        assert!(window.unacked.is_empty() && window.buffered.is_empty());
    }

    /// Known ids are settled in order only: one behind an unsettled id waits with it.
    #[test]
    fn a_known_id_is_acknowledged_once_the_ids_before_it_are_settled() {
        let mut window = window_after(&[(&[9, 1, 8], &[8, 9])]);
        assert_eq!(window.to_ack, 1);
        assert_eq!(window.unacked.len(), 2);
        let (ready, settled) = window.delivered(&[padded(&[1])], HashMap::new());
        assert_eq!((ready.len(), settled), (0, 2), "left out by the peer");
        assert!(window.buffered.is_empty());
    }

    /// An id that is announced again when the mempool has the tx is acknowledged at both
    /// places and not requested any more: the peer has forgotten it by then.
    #[test]
    fn a_repeated_id_the_mempool_has_got_meanwhile_is_not_requested() {
        let window = window_after(&[(&[1, 2], &[]), (&[1], &[1])]);
        assert_eq!((window.to_ack, window.unacked.len()), (1, 2));
        let available: Vec<u8> = window.available.keys().map(|id| id[0]).collect();
        assert_eq!(available, [2]);
    }

    /// Repeated ids and ids the mempool has or gets meanwhile, against the rules of the outbound
    /// side (`Outbound.hs`): never more acknowledged than announced, at most 10 unacknowledged,
    /// and a tx only requested for an id that is unacknowledged and not requested yet. Every
    /// session comes to an end with everything acknowledged.
    #[test]
    fn repeated_and_known_ids_stay_within_the_outbound_sides_rules() {
        // A small generator (xorshift), the same sessions in every run.
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut below = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let mut forgotten_meanwhile = 0;
        for session in 0..8_000 {
            let mut window = Window::default();
            let mut mempool = std::collections::HashSet::new();
            // The outbound side's own record.
            let mut unacked: VecDeque<TxId> = VecDeque::new();
            // The places in it that were requested.
            let mut asked: Vec<usize> = Vec::new();
            // Txs requested and not yet answered, oldest first.
            let mut requests: VecDeque<Vec<TxId>> = VecDeque::new();
            for step in 0..400 {
                let ending = step >= 100;
                if below(4) == 0 {
                    // From another peer. Six ids only, so that they repeat.
                    let id = padded(&[below(6) as u8]);
                    if window.available.contains_key(&id) {
                        forgotten_meanwhile += 1;
                    }
                    mempool.insert(id);
                }
                if below(6) == 0 {
                    mempool.clear();
                }
                match below(3) {
                    0 => {
                        // `MsgRequestTxIds` and its reply.
                        assert!(usize::from(window.to_ack) <= unacked.len(), "{session}");
                        let acked = usize::from(std::mem::take(&mut window.to_ack));
                        unacked.drain(..acked);
                        asked.retain(|place| *place >= acked);
                        asked.iter_mut().for_each(|place| *place -= acked);
                        let room = 10 - unacked.len() as u64;
                        let count = if ending { 0 } else { below(room.min(3) + 1) };
                        let ids: Vec<TxIdAndSize> = (0..count)
                            .map(|_| TxIdAndSize {
                                era_id: 6,
                                tx_id: padded(&[below(6) as u8]),
                                size_in_bytes: 1,
                            })
                            .collect();
                        unacked.extend(ids.iter().map(|id| id.tx_id));
                        window.announced(&ids, |id| mempool.contains(id));
                    }
                    1 => {
                        // `MsgRequestTxs`, of at most two.
                        let txs: Vec<TxId> = window.available.keys().take(2).copied().collect();
                        for id in &txs {
                            // `lookupTxIds`: each place can be requested once.
                            let place = (0..unacked.len())
                                .find(|place| unacked[*place] == *id && !asked.contains(place));
                            asked.push(place.unwrap_or_else(|| {
                                panic!("{session}: requested, and unavailable or a duplicate")
                            }));
                            window.available.remove(id);
                        }
                        if !txs.is_empty() {
                            requests.push_back(txs);
                        }
                    }
                    _ => {
                        // `MsgReplyTxs`, some of them left out.
                        if let Some(txs) = requests.pop_front() {
                            let sent: Vec<u8> = txs.iter().map(|id| id[0]).collect();
                            let sent: Vec<u8> = sent.into_iter().filter(|_| below(4) > 0).collect();
                            let (ready, settled) = window.delivered(&txs, delivery(&sent));
                            mempool.extend(ready.iter().map(|(id, ..)| *id));
                            window.to_ack += settled;
                        }
                    }
                }
            }
            assert_eq!(usize::from(window.to_ack), unacked.len(), "{session}");
            assert!(window.unacked.is_empty() && window.buffered.is_empty());
            assert!(window.available.is_empty() && requests.is_empty());
        }
        assert!(
            forgotten_meanwhile > 100,
            "the case came up {forgotten_meanwhile} times"
        );
    }

    /// A tx whose id was acknowledged before it came is not kept.
    #[test]
    fn a_tx_that_nothing_waits_for_is_not_kept() {
        let mut window = window_after(&[(&[1], &[]), (&[1], &[1])]);
        assert_eq!((window.to_ack, window.unacked.len()), (2, 0));
        let (ready, settled) = window.delivered(&[padded(&[1])], delivery(&[1]));
        assert_eq!((ready.len(), settled), (0, 0));
        assert!(window.buffered.is_empty());
    }
}
