//! TxSubmission2 server — requests and validates transactions from remote peers.
//!
//! In TxSubmission2, the "server" drives the protocol by requesting tx IDs and
//! tx bodies from the remote peer (client). The server:
//!
//! 1. Receives `MsgInit` from the client
//! 2. Sends `MsgRequestTxIds(blocking=true, ack=0, req=N)` as the **first request**
//!    (the outbound side raises `ProtocolErrorRequestNonBlocking` for a non-blocking request
//!    while it has no unacknowledged ids, `Outbound.hs` of ouroboros-network 2.1.1.0 L185-186)
//! 3. Receives tx IDs, tracks them in a FIFO queue
//! 4. Requests full tx bodies for IDs not already known
//! 5. Passes received txs to a callback for validation/mempool admission
//! 6. Uses `blocking=true` only when all unacknowledged IDs have been processed

use std::collections::{HashMap, HashSet, VecDeque};

use crate::error::ProtocolError;
use crate::mux::channel::MuxChannel;
use crate::protocol::recv_within;

use super::{
    check_message_size, decode_message, encode_message, TxAdmission, TxIdAndSize,
    TxSubmissionMessage, TxSubmissionState,
};

/// Maximum number of tx IDs to request in a single MsgRequestTxIds.
const MAX_TX_IDS_PER_REQUEST: u16 = 10;

/// Maximum unacknowledged tx IDs (the window). Haskell's `maxUnacknowledgedTxIds` is 10
/// (`Inbound/V2/Policy.hs` L94, "must be the same as txSubmissionMaxUnacked"), and the outbound
/// side raises `ProtocolErrorRequestedTooManyTxids` when `unacked - ack + req` exceeds it
/// (`Outbound.hs` of ouroboros-network 2.1.1.0 L116-122). This server acknowledges everything
/// it holds in each request, so `unacked` is empty when it asks and a request of
/// [`MAX_TX_IDS_PER_REQUEST`] sits exactly on the limit.
const MAX_UNACKED: usize = 10;

/// How long the peer has to answer a non-blocking `MsgRequestTxIds`, and a
/// `MsgRequestTxs`: `shortWait` in `timeLimitsTxSubmission2` (ouroboros-network
/// 2.1.1.0 `TxSubmission2/Codec.hs` L78-88). `StInit` and a blocking `StTxIds`
/// have no limit.
const REPLY_TIME_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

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
    ///   limit, [`check_message_size`], applied before decoding.
    ///
    /// `known` says whether the mempool already holds a txid. An announced txid it knows is
    /// acknowledged and its tx is not requested (see the comment where it is read).
    ///
    /// `on_tx` may wait (a mempool with no room makes the submitter wait for it). The server
    /// does nothing else for that peer meanwhile, exactly as the Haskell inbound does while
    /// `mempoolAddTxs` blocks (ouroboros-network-2.0.0.0 `TxSubmission/Inbound/V1.hs` L314,
    /// V2 `Inbound/V2.hs` L233): it sends no further request, and the txs and tx ids of the
    /// batch stay unacknowledged until every tx of the reply has been handled, so the peer
    /// stays in the idle state, which has no time limit (`timeLimitsTxSubmission2`,
    /// `TxSubmission2/Codec.hs` L83-87), and offers nothing again.
    pub async fn run<K, I, F, Fut>(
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
        let init_bytes = channel.recv().await.map_err(ProtocolError::from)?;
        check_message_size(TxSubmissionState::StInit, init_bytes.len())?;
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

        // FIFO queue of unacknowledged tx IDs
        let mut unacked: VecDeque<TxIdAndSize> = VecDeque::new();
        // Set of tx IDs currently in-flight (requested but not yet received)
        let mut inflight: HashSet<[u8; 32]> = HashSet::new();
        loop {
            // Acknowledge all tx IDs that have been fully processed.
            // On the first iteration unacked is empty, so ack_count is 0.
            let ack_count = unacked.len().min(u16::MAX as usize) as u16;
            for _ in 0..ack_count {
                unacked.pop_front();
            }

            // Blocking mode rules (enforced by Haskell txSubmissionOutbound):
            //
            // - blocking=true when unacked is empty (including the FIRST request).
            //   The client uses STM retry to wait for mempool txs.
            // - blocking=false when unacked has items (pipelining more requests
            //   while waiting for tx bodies of previously announced IDs).
            //
            // Violating these invariants causes the Haskell peer to throw:
            // - ProtocolErrorRequestNonBlocking: non-blocking when unacked is empty
            // - ProtocolErrorRequestBlocking: blocking when unacked is non-empty
            let blocking = unacked.is_empty();

            // Dynamic request count: never request more IDs than the unacked
            // capacity allows, capping at MAX_TX_IDS_PER_REQUEST per round.
            let remaining_capacity = MAX_UNACKED.saturating_sub(unacked.len());
            let req_count = (remaining_capacity as u16).min(MAX_TX_IDS_PER_REQUEST);

            // Request more tx IDs
            tracing::debug!(
                blocking,
                ack_count,
                req_count,
                unacked = unacked.len(),
                inflight = inflight.len(),
                "txsubmission2 server: sending MsgRequestTxIds"
            );
            let req = encode_message(&TxSubmissionMessage::MsgRequestTxIds {
                blocking,
                ack_count,
                req_count,
            });
            channel.send(req).await.map_err(ProtocolError::from)?;

            // Receive reply
            let reply_bytes = if blocking {
                channel.recv().await.map_err(ProtocolError::from)?
            } else {
                recv_within(channel, "TxSubmission2", "StTxIds", REPLY_TIME_LIMIT).await?
            };
            check_message_size(TxSubmissionState::StTxIds { blocking }, reply_bytes.len())?;
            let reply = decode_message(&reply_bytes).map_err(|e| ProtocolError::CborDecode {
                protocol: "TxSubmission2",
                reason: e,
            })?;

            match reply {
                TxSubmissionMessage::MsgReplyTxIds(ids) => {
                    if ids.is_empty() {
                        if blocking {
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
                        // Non-blocking with empty reply — peer has no txs right now
                        continue;
                    }

                    // ── Bounds check 1: reply must not exceed the requested count ──
                    // A well-behaved peer never sends more IDs than were requested.
                    if ids.len() > req_count as usize {
                        return Err(ProtocolError::BoundsExceeded {
                            protocol: "TxSubmission2",
                            reason: format!(
                                "peer sent {} tx IDs but only {} were requested",
                                ids.len(),
                                req_count
                            ),
                        });
                    }

                    // ── Bounds check 2: unacked queue must not overflow ──
                    // Defense-in-depth (unreachable while every request acknowledges the whole
                    // window and `req_count <= MAX_UNACKED`): the total unacked count must stay
                    // within MAX_UNACKED.
                    if unacked.len() + ids.len() > MAX_UNACKED {
                        return Err(ProtocolError::BoundsExceeded {
                            protocol: "TxSubmission2",
                            reason: format!(
                                "unacked count would reach {} (max {})",
                                unacked.len() + ids.len(),
                                MAX_UNACKED
                            ),
                        });
                    }

                    // Read the mempool once the ids have ARRIVED and passed the count check,
                    // as the Haskell inbound side does: `handleReply` (`CollectTxIds`) checks
                    // `length txidsSeq <= reqNo`, then `mpSnapshot <- atomically
                    // mempoolGetSnapshot` (ouroboros-network-2.0.0.0 `TxSubmission/Inbound/
                    // V1.hs` L238-252) and calls `acknowledgeTxIds`, which partitions the ids
                    // by `mempoolHasTx` (L365-368): the known ones are "pre-emptively
                    // acknowledged" (`bufferedTxs' = bufferedTxs st <> Map.map (const Nothing)
                    // ignoredTxids`, L383) and never join `availableTxids`, so their txs are
                    // never requested. Every id joins `unacknowledgedTxIds` either way
                    // (L385). Here every announced id is acknowledged in the next
                    // `MsgRequestTxIds` once its tx, if any, has been handled, and a known id
                    // simply has no tx to handle. (Each id is looked up in turn; Haskell's
                    // snapshot is one atomic view. A tx that enters the pool in between is
                    // then fetched or not by a race that is harmless: the mempool refuses a
                    // duplicate.)
                    let known_ids: Vec<bool> = ids.iter().map(|id| known(&id.tx_id)).collect();

                    // Track new tx IDs, dedup against inflight.
                    // to_fetch carries the (era_id, tx_hash) pairs of MsgRequestTxs, in
                    // announcement order. An id already in flight is not requested again
                    // (this also collapses a repeat inside one reply).
                    let mut to_fetch: Vec<(u8, [u8; 32])> = Vec::new();
                    for (id, is_known) in ids.iter().zip(known_ids) {
                        if !is_known && !inflight.contains(&id.tx_id) {
                            inflight.insert(id.tx_id);
                            to_fetch.push((id.era_id, id.tx_id));
                        }
                        unacked.push_back(id.clone());
                    }
                    stats.tx_ids_received += ids.len() as u64;

                    if to_fetch.is_empty() {
                        continue;
                    }

                    // Request full tx bodies — MsgRequestTxs carries (era_id, tx_hash) pairs.
                    let req_txs =
                        encode_message(&TxSubmissionMessage::MsgRequestTxs(to_fetch.clone()));
                    channel.send(req_txs).await.map_err(ProtocolError::from)?;

                    let txs_bytes =
                        recv_within(channel, "TxSubmission2", "StTxs", REPLY_TIME_LIMIT).await?;
                    check_message_size(TxSubmissionState::StTxs, txs_bytes.len())?;
                    let txs_reply =
                        decode_message(&txs_bytes).map_err(|e| ProtocolError::CborDecode {
                            protocol: "TxSubmission2",
                            reason: e,
                        })?;

                    // B8: Use exhaustive match instead of `if let`.
                    // An `if let` silently falls through when the peer sends any
                    // message other than MsgReplyTxs (e.g. MsgReplyTxIds or garbage
                    // that decodes to a wrong variant).  The inflight entries for the
                    // requested tx IDs are never removed, eventually hitting the
                    // MAX_INFLIGHT_TX_IDS cap and permanently stalling the pipeline.
                    match txs_reply {
                        TxSubmissionMessage::MsgReplyTxs(txs) => {
                            // Every requested id leaves flight with the reply, delivered or
                            // not: an omitted id is acknowledged with the rest in the next
                            // `MsgRequestTxIds` and is not requested again (the txs left in
                            // `unacked` are all acknowledged there, and `inflight` only guards
                            // an id against a second request while its reply is outstanding).
                            for (_, id) in &to_fetch {
                                inflight.remove(id);
                            }

                            // Match the bodies to the requested ids by the id COMPUTED from
                            // each body, and check them ALL before anything is admitted.
                            let mut received: HashMap<[u8; 32], (u8, Vec<u8>)> =
                                HashMap::with_capacity(txs.len());
                            // The ids in reply order, so the offending id reported is the
                            // first unrequested one of the reply, not a hash-order accident.
                            let mut reply_order: Vec<[u8; 32]> = Vec::with_capacity(txs.len());
                            for (era_id, body) in txs {
                                let id = txid_of(era_id, &body).map_err(|reason| {
                                    ProtocolError::CborDecode {
                                        protocol: "TxSubmission2",
                                        reason: format!(
                                            "MsgReplyTxs: GenTx of era {era_id} does not decode: \
                                             {reason}"
                                        ),
                                    }
                                })?;
                                reply_order.push(id);
                                received.insert(id, (era_id, body));
                            }
                            let requested: HashSet<[u8; 32]> =
                                to_fetch.iter().map(|(_, id)| *id).collect();
                            if let Some(id) = reply_order.iter().find(|id| !requested.contains(*id))
                            {
                                return Err(ProtocolError::TxNotRequested {
                                    protocol: "TxSubmission2",
                                    tx_id: *id,
                                });
                            }
                            stats.txs_received += received.len() as u64;

                            // Admit in announcement order. The era is the one the peer tagged
                            // the `GenTx` with.
                            for (_, id) in &to_fetch {
                                let Some((era_id, tx_bytes)) = received.remove(id) else {
                                    continue; // omitted: legal, acknowledged, never re-requested
                                };
                                match on_tx(era_id, *id, tx_bytes).await {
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
                        }
                        other => {
                            return Err(ProtocolError::StateViolation {
                                protocol: "TxSubmission2",
                                expected: "MsgReplyTxs".to_string(),
                                actual: format!("{other:?}"),
                            });
                        }
                    }
                }
                TxSubmissionMessage::MsgDone => {
                    tracing::debug!(?stats, "txsubmission: client sent MsgDone");
                    return Ok(stats);
                }
                other => {
                    return Err(ProtocolError::StateViolation {
                        protocol: "TxSubmission2",
                        expected: "MsgReplyTxIds or MsgDone".to_string(),
                        actual: format!("{other:?}"),
                    });
                }
            }
        }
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

    /// `timeLimitsTxSubmission2` (ouroboros-network 2.1.1.0
    /// `TxSubmission2/Codec.hs` L83-87): `StTxs` has 10 s, a blocking
    /// `StTxIds` no limit. (A non-blocking request is never sent while
    /// everything held is acknowledged at once.)
    #[tokio::test(start_paused = true)]
    async fn a_peer_that_withholds_requested_txs_is_given_10_seconds() {
        let ids = TxSubmissionMessage::MsgReplyTxIds(vec![TxIdAndSize {
            era_id: 6,
            tx_id: padded(b"tx"),
            size_in_bytes: 2,
        }]);
        assert_eq!(
            silence_after(vec![TxSubmissionMessage::MsgInit, ids]).await,
            Some(10)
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

        // Read next request (should have ack_count > 0)
        let (_, _, req2) = egress_rx.recv().await.unwrap();
        if let TxSubmissionMessage::MsgRequestTxIds { ack_count, .. } =
            decode_message(&req2).unwrap()
        {
            assert!(ack_count > 0, "should acknowledge received tx IDs");
        }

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
        // Peer sends 11 tx IDs when only MAX_TX_IDS_PER_REQUEST (10) were requested.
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

        // Reply with 11 tx IDs (exceeds the 10 requested)
        let too_many = make_tx_ids(11, 0xBB);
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

        // Reply with exactly 10 tx IDs (within bounds)
        let ids = make_tx_ids(MAX_TX_IDS_PER_REQUEST as usize, 0xCC);
        let reply = encode_message(&TxSubmissionMessage::MsgReplyTxIds(ids.clone()));
        ingress_tx.send(Bytes::from(reply)).await.unwrap();

        // Read MsgRequestTxs
        let (_, _, req_txs) = egress_rx.recv().await.unwrap();
        let req = decode_message(&req_txs).unwrap();
        let fetch_ids = match req {
            TxSubmissionMessage::MsgRequestTxs(ref f) => f.clone(),
            _ => panic!("expected MsgRequestTxs"),
        };
        assert_eq!(fetch_ids.len(), MAX_TX_IDS_PER_REQUEST as usize);

        // Reply with tx bodies
        let txs: Vec<(u8, Vec<u8>)> = fetch_ids
            .iter()
            .map(|(era, id)| (*era, id[..3].to_vec()))
            .collect();
        let reply_txs = encode_message(&TxSubmissionMessage::MsgReplyTxs(txs));
        ingress_tx.send(Bytes::from(reply_txs)).await.unwrap();

        // Read next request (should ack the 10 IDs)
        let (_, _, req2) = egress_rx.recv().await.unwrap();
        if let TxSubmissionMessage::MsgRequestTxIds { ack_count, .. } =
            decode_message(&req2).unwrap()
        {
            assert_eq!(ack_count, MAX_TX_IDS_PER_REQUEST);
        } else {
            panic!("expected MsgRequestTxIds");
        }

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

        // An honest session goes on to ask for more ids; end it with MsgDone.
        if let Some((_, _, next)) = egress_rx.recv().await {
            assert!(matches!(
                decode_message(&next).unwrap(),
                TxSubmissionMessage::MsgRequestTxIds { .. }
            ));
            ingress_tx
                .send(Bytes::from(encode_message(&TxSubmissionMessage::MsgDone)))
                .await
                .unwrap();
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
        ingress_tx
            .send(Bytes::from(encode_message(
                &TxSubmissionMessage::MsgReplyTxs(vec![(6u8, vec![0x01])]),
            )))
            .await
            .unwrap();
        let (_, _, next) = egress_rx.recv().await.unwrap();
        match decode_message(&next).unwrap() {
            TxSubmissionMessage::MsgRequestTxIds { ack_count, .. } => assert_eq!(ack_count, 2),
            other => panic!("expected MsgRequestTxIds acknowledging 2, got {other:?}"),
        }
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

    /// Drive one session: announce `bodies` (ids computed from them), let the server request,
    /// reply with `reply`, and return the admitted `(id, body)` list in admission order, the
    /// ack count of the next `MsgRequestTxIds`, and the session result once ended.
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
        let send = |m: TxSubmissionMessage| {
            let ingress_tx = ingress_tx.clone();
            async move {
                ingress_tx
                    .send(Bytes::from(encode_message(&m)))
                    .await
                    .unwrap()
            }
        };
        send(TxSubmissionMessage::MsgInit).await;
        let _ = egress_rx.recv().await.unwrap();
        send(TxSubmissionMessage::MsgReplyTxIds(
            bodies
                .iter()
                .map(|b| TxIdAndSize {
                    era_id: 6,
                    tx_id: padded(b),
                    size_in_bytes: 100,
                })
                .collect(),
        ))
        .await;
        let (_, _, req) = egress_rx.recv().await.unwrap();
        assert!(matches!(
            decode_message(&req).unwrap(),
            TxSubmissionMessage::MsgRequestTxs(_)
        ));
        send(TxSubmissionMessage::MsgReplyTxs(
            reply.into_iter().map(|b| (6u8, b)).collect(),
        ))
        .await;
        let mut ack = None;
        if let Some((_, _, next)) = egress_rx.recv().await {
            if let TxSubmissionMessage::MsgRequestTxIds { ack_count, .. } =
                decode_message(&next).unwrap()
            {
                ack = Some(ack_count);
            }
            send(TxSubmissionMessage::MsgDone).await;
        }
        let result = handle.await.unwrap();
        let admitted = admitted.lock().unwrap().clone();
        (admitted, ack, result)
    }

    /// A reply is matched to the requested ids by the id computed from each body: the first of
    /// three omitted and the rest out of order, the two delivered are admitted under their own
    /// ids, in announcement order, and all three are acknowledged.
    #[tokio::test]
    async fn a_subset_reply_in_any_order_is_matched_by_computed_id() {
        let (a, b, c) = (vec![0x0A], vec![0x0B], vec![0x0C]);
        let (admitted, ack, result) =
            session(&[&a, &b, &c], vec![c.clone(), b.clone()], id_of).await;
        result.expect("no conviction");
        assert_eq!(ack, Some(3));
        assert_eq!(
            admitted,
            vec![(padded(&b), b.clone()), (padded(&c), c.clone())],
            "announcement order, own ids"
        );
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
}
