//! TxSubmission2 client — announces and serves transactions to remote peers.
//!
//! In TxSubmission2, the "client" is the side that has transactions to offer.
//! The server drives the protocol by requesting tx IDs and tx bodies.
//!
//! The client:
//! 1. Sends `MsgInit` to initialize
//! 2. Waits for `MsgRequestTxIds` from the server
//! 3. Replies with tx IDs from the mempool
//! 4. Waits for `MsgRequestTxs` to send full tx bodies
//! 5. Sends `MsgDone` when in blocking state with no transactions

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::error::ProtocolError;
use crate::mux::channel::MuxChannel;

use super::{decode_message, encode_message, TxIdAndSize, TxSubmissionMessage, TxSubmissionState};

/// Trait for providing transactions to the TxSubmission2 client.
///
/// Implemented by the mempool layer.
pub trait TxSource: Send + Sync {
    /// Get pending transaction IDs with their sizes.
    /// Returns up to `max_count` tx IDs, acknowledging `ack_count` previously returned.
    fn get_tx_ids(&self, ack_count: u16, max_count: u16) -> Vec<TxIdAndSize>;

    /// Get full transaction CBOR by their IDs.
    ///
    /// Each element in `tx_ids` is `(era_id, tx_hash)` matching the HFC GenTxId
    /// envelope from `MsgRequestTxs`.  Returns `(era_id, tx_cbor)` pairs for
    /// `MsgReplyTxs`, preserving the era for the HFC GenTx envelope.
    fn get_txs(&self, tx_ids: &[(u8, [u8; 32])]) -> Vec<(u8, Vec<u8>)>;

    /// Check if there are any pending transactions.
    fn has_pending(&self) -> bool;

    /// Optional notification handle for event-driven wakeup.
    ///
    /// When `Some`, the client awaits this instead of polling every 500ms.
    /// The mempool fires `notify_waiters()` on each successful tx admission,
    /// providing zero-CPU-waste blocking behavior matching Haskell's STM retry.
    fn tx_notify(&self) -> Option<Arc<tokio::sync::Notify>> {
        None
    }
}

/// `maxNumUnacknowledgedTxIds`, below NodeToNodeV_16 a constant of the protocol and from then on
/// a setting of cardano-node with this default.
const MAX_UNACKNOWLEDGED: usize = 10;

/// What becomes of a request for more txids than the limit leaves room for
/// (`TxOutboundVersion`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxWindow {
    /// Both sides know the limit, below NodeToNodeV_16: the peer broke the protocol.
    OfTheProtocol,
    /// The peer does not know our limit. It gets as many as fit, which can be none.
    Ours,
}

/// The txids that the peer has not acknowledged, in order, and whether it has requested the
/// transaction. (`txSubmissionOutbound`, ouroboros-network 12.0.1 `TxSubmission/Outbound.hs`)
struct Unacknowledged {
    window: TxWindow,
    txids: VecDeque<([u8; 32], bool)>,
}

fn violation(reason: String) -> ProtocolError {
    ProtocolError::IntegrityViolation {
        protocol: "TxSubmission2",
        reason,
    }
}

impl Unacknowledged {
    /// Takes a `MsgRequestTxIds`. How many txids may be sent now, the error is a violation.
    fn requested_ids(
        &mut self,
        blocking: bool,
        ack: u16,
        request: u16,
    ) -> Result<u16, ProtocolError> {
        let left = self.txids.len().checked_sub(ack.into()).ok_or_else(|| {
            let sent = self.txids.len();
            violation(format!("it acknowledged {ack} txids of {sent}"))
        })?;
        let room = MAX_UNACKNOWLEDGED.saturating_sub(left);
        let granted = match self.window {
            TxWindow::Ours => usize::from(request).min(room),
            TxWindow::OfTheProtocol if usize::from(request) <= room => request.into(),
            TxWindow::OfTheProtocol => {
                return Err(violation(format!(
                    "it requested {request} txids, with {left} unacknowledged of at most \
                     {MAX_UNACKNOWLEDGED}"
                )))
            }
        };
        if request == 0 && (blocking || ack == 0) {
            return Err(violation("it requested zero txids".into()));
        }
        if blocking && left > 0 {
            return Err(violation(format!(
                "a blocking request with {left} txids unacknowledged"
            )));
        }
        if !blocking && left == 0 {
            return Err(violation(
                "a request that does not block, with no txid unacknowledged".into(),
            ));
        }
        self.txids.drain(..usize::from(ack));
        Ok(granted as u16)
    }

    fn sent(&mut self, txids: &[TxIdAndSize]) {
        let sent = txids.iter().map(|txid| (txid.tx_id, false));
        self.txids.extend(sent);
    }

    /// Takes a `MsgRequestTxs`: each txid that was sent can be requested once.
    fn requested(&mut self, txids: &[(u8, [u8; 32])]) -> Result<(), ProtocolError> {
        let mut seen = HashSet::new();
        for (_, txid) in txids {
            let mut same = self.txids.iter_mut().filter(|(sent, _)| sent == txid);
            let is_new = seen.insert(txid);
            let entry = same.find(|(_, requested)| is_new && !requested);
            let Some((_, requested)) = entry else {
                return Err(violation(
                    "it requested a transaction twice, or one that was not offered".into(),
                ));
            };
            *requested = true;
        }
        Ok(())
    }
}

/// TxSubmission2 client that announces transactions to a remote peer.
pub struct TxSubmissionClient;

impl TxSubmissionClient {
    /// End the protocol, in answer to a blocking `MsgRequestTxIds`.
    async fn done(channel: &mut MuxChannel) -> Result<(), ProtocolError> {
        let msg = encode_message(&TxSubmissionMessage::MsgDone);
        channel.send(msg).await.map_err(ProtocolError::from)
    }

    /// Run the TxSubmission2 client protocol.
    ///
    /// Sends `MsgInit`, then responds to server requests until `MsgDone`.
    ///
    /// `cancel` is Haskell's `Terminate` control message (ouroboros-network
    /// 2.1.1.0 `TxSubmission/Outbound.hs` L158-172). The client can end the
    /// protocol only where it has agency to: `MsgDone` answers a BLOCKING
    /// `MsgRequestTxIds`, whether or not there are transactions to announce.
    /// Until the server sends one, its other requests are answered as before.
    /// `Ok(())` means `MsgDone` was sent. A caller that is closing the
    /// connection drops this future instead.
    pub async fn run<S: TxSource>(
        channel: &mut MuxChannel,
        source: &S,
        window: TxWindow,
        cancel: &CancellationToken,
    ) -> Result<(), ProtocolError> {
        let mut unacknowledged = Unacknowledged {
            window,
            txids: VecDeque::new(),
        };
        // Send MsgInit
        let init = encode_message(&TxSubmissionMessage::MsgInit);
        channel.send(init).await.map_err(ProtocolError::from)?;
        tracing::debug!("txsubmission2 client: MsgInit sent, awaiting server requests");

        loop {
            let msg_bytes = TxSubmissionState::StIdle.recv(channel, None).await?;
            let msg = decode_message(&msg_bytes).map_err(|e| ProtocolError::CborDecode {
                protocol: "TxSubmission2",
                reason: e,
            })?;

            match msg {
                TxSubmissionMessage::MsgRequestTxIds {
                    blocking,
                    ack_count,
                    req_count,
                } => {
                    let req_count = unacknowledged.requested_ids(blocking, ack_count, req_count)?;
                    if blocking && cancel.is_cancelled() {
                        return Self::done(channel).await;
                    }
                    let mut tx_ids = source.get_tx_ids(ack_count, req_count);
                    tracing::debug!(
                        blocking,
                        ack_count,
                        req_count,
                        yielded = tx_ids.len(),
                        "txsubmission2 client: MsgRequestTxIds received"
                    );

                    if tx_ids.is_empty() && blocking {
                        // Blocking mode with empty mempool: wait for txs to appear.
                        //
                        // The initial get_tx_ids(ack_count, req_count) already
                        // acknowledged previously-outstanding tx IDs.  Subsequent
                        // polls must NOT re-acknowledge (ack_count=0) but the
                        // outstanding set was already drained by the first call.
                        //
                        // Race-free ordering:
                        //   1. Create the `Notified` future BEFORE re-querying.
                        //   2. Re-query the mempool.
                        //   3. Await the pre-armed `Notified` only if still empty.
                        //
                        // tokio's `Notify::notify_waiters()` does NOT buffer — it
                        // only wakes futures that already exist when it fires. If
                        // we re-queried first and then created the Notified, a
                        // `notify_waiters` fired in between would be lost and the
                        // task would block until the next tx admission happens
                        // by chance. That's exactly the symptom seen with Conway
                        // cert-bearing txs in #521: the tx sat in the upstream
                        // mempool for ~60 s waiting for an unrelated wakeup.
                        //
                        // Creating and `enable()`-ing the `Notified` before the
                        // re-check guarantees any `notify_waiters` that fires
                        // after this point wakes us, as Haskell's STM retry
                        // over the mempool snapshot cannot miss a tx added
                        // between its check and its block (see #1814). And the
                        // re-check immediately afterwards picks up txs that were
                        // already in the mempool when we entered the loop, so
                        // we never block indefinitely on a tx that's already there.
                        tracing::debug!("txsubmission2 client: blocking — waiting for mempool txs");
                        loop {
                            // Step 1: arm the wakeup BEFORE checking state.
                            // `notified_owned()` takes its snapshot of the
                            // `notify_waiters` generation when it is CREATED,
                            // and `enable()` registers the waiter now, so a
                            // `notify_waiters` fired during the re-query below
                            // wakes the later await. (An `async { n.notified()
                            // .await }` block would not create the `Notified`
                            // until first polled, after the re-query.)
                            let notified = source.tx_notify().map(|n| {
                                let mut fut = Box::pin(n.notified_owned());
                                fut.as_mut().enable();
                                fut
                            });

                            // Step 2: re-query the mempool. ack_count=0: the
                            // first call already acknowledged; req_count stays
                            // the same — peer wants up to this many.
                            tx_ids = source.get_tx_ids(0, req_count);
                            if !tx_ids.is_empty() {
                                tracing::info!(
                                    count = tx_ids.len(),
                                    "txsubmission2 client: mempool txs available, resuming"
                                );
                                break;
                            }

                            // Step 3: wait for next notify, with a 500 ms
                            // fallback so we still re-poll periodically if a
                            // TxSource impl doesn't provide a Notify (test
                            // mocks) or to provide defence-in-depth.
                            //
                            // CANCELLATION: both branches guard against cancel so
                            // that hot→warm demotion exits this inner loop
                            // immediately rather than waiting up to 500 ms.
                            match notified {
                                Some(fut) => {
                                    tokio::select! {
                                        biased;
                                        _ = cancel.cancelled() => {
                                            tracing::debug!(
                                                "txsubmission2 client: cancelled while waiting for mempool txs (notify path)"
                                            );
                                            return Self::done(channel).await;
                                        }
                                        _ = fut => {}
                                        _ = tokio::time::sleep(
                                            std::time::Duration::from_millis(500),
                                        ) => {}
                                    }
                                }
                                None => {
                                    tokio::select! {
                                        biased;
                                        _ = cancel.cancelled() => {
                                            tracing::debug!(
                                                "txsubmission2 client: cancelled while waiting for mempool txs (sleep path)"
                                            );
                                            return Self::done(channel).await;
                                        }
                                        _ = tokio::time::sleep(
                                            std::time::Duration::from_millis(500),
                                        ) => {}
                                    }
                                }
                            }
                        }
                    }

                    unacknowledged.sent(&tx_ids);
                    let reply = encode_message(&TxSubmissionMessage::MsgReplyTxIds(tx_ids));
                    channel.send(reply).await.map_err(ProtocolError::from)?;
                }
                TxSubmissionMessage::MsgRequestTxs(tx_ids) => {
                    unacknowledged.requested(&tx_ids)?;
                    let txs = source.get_txs(&tx_ids);
                    tracing::debug!(
                        requested = tx_ids.len(),
                        returned = txs.len(),
                        "txsubmission2 client: MsgRequestTxs received"
                    );
                    let reply = encode_message(&TxSubmissionMessage::MsgReplyTxs(txs));
                    channel.send(reply).await.map_err(ProtocolError::from)?;
                }
                other => {
                    return Err(ProtocolError::StateViolation {
                        protocol: "TxSubmission2",
                        expected: "MsgRequestTxIds or MsgRequestTxs".to_string(),
                        actual: format!("{other:?}"),
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use tokio::sync::mpsc;

    struct MockTxSource {
        tx_ids: Vec<TxIdAndSize>,
        txs: Vec<([u8; 32], Vec<u8>)>,
    }

    impl TxSource for MockTxSource {
        fn get_tx_ids(&self, _ack_count: u16, max_count: u16) -> Vec<TxIdAndSize> {
            self.tx_ids
                .iter()
                .take(max_count as usize)
                .cloned()
                .collect()
        }

        fn get_txs(&self, tx_ids: &[(u8, [u8; 32])]) -> Vec<(u8, Vec<u8>)> {
            tx_ids
                .iter()
                .filter_map(|(era_id, id)| {
                    self.txs
                        .iter()
                        .find(|(tid, _)| tid == id)
                        .map(|(_, data)| (*era_id, data.clone()))
                })
                .collect()
        }

        fn has_pending(&self) -> bool {
            !self.tx_ids.is_empty()
        }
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
            crate::mux::Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            1_000_000,
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        (channel, egress_rx, ingress_tx)
    }

    fn unacknowledged(window: TxWindow, sent: u8) -> Unacknowledged {
        let txids = (0..sent).map(|n| ([n; 32], false)).collect();
        Unacknowledged { window, txids }
    }

    /// The requests that `txSubmissionOutbound` refuses, for each version of the protocol.
    #[test]
    fn a_request_for_txids_is_held_to_the_window() {
        use TxWindow::{OfTheProtocol, Ours};
        // Sent before, blocking, acknowledged, requested, and how many each version may send.
        let cases = [
            ((0, true, 0, 10), Some(10), Some(10)),
            ((0, true, 0, 11), None, Some(10)),
            ((0, true, 0, 0), None, None),
            ((0, true, 1, 1), None, None),
            ((0, false, 0, 1), None, None),
            ((3, true, 3, 10), Some(10), Some(10)),
            ((3, true, 2, 1), None, None),
            ((3, false, 0, 7), Some(7), Some(7)),
            ((3, false, 0, 8), None, Some(7)),
            ((3, false, 2, u16::MAX), None, Some(9)),
            ((3, false, 3, 1), None, None),
            ((3, false, 4, 1), None, None),
            ((3, false, 0, 0), None, None),
            ((3, false, 1, 0), Some(0), Some(0)),
            ((10, false, 0, 1), None, Some(0)),
        ];
        for ((sent, blocking, ack, request), old, new) in cases {
            for (window, granted) in [(OfTheProtocol, old), (Ours, new)] {
                let mut state = unacknowledged(window, sent);
                let got = state.requested_ids(blocking, ack, request).ok();
                let case = (sent, blocking, ack, request, window);
                assert_eq!(got, granted, "{case:?}");
                if got.is_some() {
                    assert_eq!(state.txids.len(), usize::from(sent) - usize::from(ack));
                }
            }
        }
    }

    #[test]
    fn a_transaction_is_requested_once_for_each_time_it_was_offered() {
        let ask = |state: &mut Unacknowledged, txids: &[u8]| {
            let txids: Vec<_> = txids.iter().map(|n| (6, [*n; 32])).collect();
            state.requested(&txids).is_ok()
        };
        let mut state = unacknowledged(TxWindow::Ours, 3);
        assert!(ask(&mut state, &[2, 0]));
        assert!(!ask(&mut state, &[2]), "again");
        assert!(!ask(&mut state, &[1, 1]), "twice in one request");
        assert!(!ask(&mut state, &[3]), "never offered");
        // It left the mempool, came back, and was offered again.
        let mut state = unacknowledged(TxWindow::Ours, 1);
        state.txids.push_back(([0; 32], false));
        assert!(!ask(&mut state, &[0, 0]));
        let mut state = unacknowledged(TxWindow::Ours, 1);
        state.txids.push_back(([0; 32], false));
        assert!(ask(&mut state, &[0]));
        assert!(ask(&mut state, &[0]));
        assert!(!ask(&mut state, &[0]));
    }

    #[tokio::test]
    async fn client_sends_init_and_replies() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let source = MockTxSource {
            tx_ids: vec![TxIdAndSize {
                era_id: 6,
                tx_id: [0xAA; 32],
                size_in_bytes: 200,
            }],
            txs: vec![([0xAA; 32], vec![0x01, 0x02])],
        };

        let handle = tokio::spawn(async move {
            let cancel = CancellationToken::new();
            TxSubmissionClient::run(&mut channel, &source, TxWindow::OfTheProtocol, &cancel).await
        });

        // Read MsgInit
        let (_, _, init) = egress_rx.recv().await.unwrap();
        assert!(matches!(
            decode_message(&init).unwrap(),
            TxSubmissionMessage::MsgInit
        ));

        // Send MsgRequestTxIds (blocking, first request)
        let req = encode_message(&TxSubmissionMessage::MsgRequestTxIds {
            blocking: true,
            ack_count: 0,
            req_count: 10,
        });
        ingress_tx.send(Bytes::from(req)).await.unwrap();

        // Read MsgReplyTxIds
        let (_, _, reply) = egress_rx.recv().await.unwrap();
        if let TxSubmissionMessage::MsgReplyTxIds(ids) = decode_message(&reply).unwrap() {
            assert_eq!(ids.len(), 1);
            assert_eq!(ids[0].tx_id, [0xAA; 32]);
        } else {
            panic!("expected MsgReplyTxIds");
        }

        // Send MsgRequestTxs — each element is (era_id, tx_hash)
        let req_txs = encode_message(&TxSubmissionMessage::MsgRequestTxs(vec![(6u8, [0xAA; 32])]));
        ingress_tx.send(Bytes::from(req_txs)).await.unwrap();

        // Read MsgReplyTxs — each element is (era_id, tx_cbor)
        let (_, _, reply_txs) = egress_rx.recv().await.unwrap();
        if let TxSubmissionMessage::MsgReplyTxs(txs) = decode_message(&reply_txs).unwrap() {
            assert_eq!(txs, vec![(6u8, vec![0x01, 0x02])]);
        } else {
            panic!("expected MsgReplyTxs");
        }

        // We can't change the source mid-test, so just drop the channel to end
        drop(ingress_tx);
        let _ = handle.await;
    }

    #[tokio::test]
    async fn client_blocks_when_blocking_with_no_txs() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let source = MockTxSource {
            tx_ids: vec![],
            txs: vec![],
        };

        let handle = tokio::spawn(async move {
            let cancel = CancellationToken::new();
            TxSubmissionClient::run(&mut channel, &source, TxWindow::OfTheProtocol, &cancel).await
        });

        // Read MsgInit
        let _ = egress_rx.recv().await.unwrap();

        // Send blocking MsgRequestTxIds
        let req = encode_message(&TxSubmissionMessage::MsgRequestTxIds {
            blocking: true,
            ack_count: 0,
            req_count: 10,
        });
        ingress_tx.send(Bytes::from(req)).await.unwrap();

        // Client should block (polling mempool) rather than sending MsgDone.
        // Verify no message arrives within 200ms.
        let result =
            tokio::time::timeout(std::time::Duration::from_millis(200), egress_rx.recv()).await;
        assert!(result.is_err(), "client should block, not send MsgDone");

        // Abort the client task (it's polling forever with empty mempool).
        handle.abort();
        let _ = handle.await;
    }

    /// Mock TxSource that supports Notify-based wakeup with shared tx_ids
    /// that can be populated externally after construction.
    struct NotifyMockTxSource {
        notify: Arc<tokio::sync::Notify>,
        /// Shared so the test can inject tx IDs while the source is in use.
        tx_ids: std::sync::Arc<std::sync::Mutex<Vec<TxIdAndSize>>>,
        txs: Vec<([u8; 32], Vec<u8>)>,
    }

    impl TxSource for NotifyMockTxSource {
        fn get_tx_ids(&self, _ack_count: u16, max_count: u16) -> Vec<TxIdAndSize> {
            self.tx_ids
                .lock()
                .unwrap()
                .iter()
                .take(max_count as usize)
                .cloned()
                .collect()
        }

        fn get_txs(&self, tx_ids: &[(u8, [u8; 32])]) -> Vec<(u8, Vec<u8>)> {
            tx_ids
                .iter()
                .filter_map(|(era_id, id)| {
                    self.txs
                        .iter()
                        .find(|(tid, _)| tid == id)
                        .map(|(_, data)| (*era_id, data.clone()))
                })
                .collect()
        }

        fn has_pending(&self) -> bool {
            !self.tx_ids.lock().unwrap().is_empty()
        }

        fn tx_notify(&self) -> Option<Arc<tokio::sync::Notify>> {
            Some(self.notify.clone())
        }
    }

    /// The reply after a notify must not depend on the 500 ms fallback poll. On a paused
    /// clock a 1 ms timeout fires as soon as the runtime has nothing left to run, so only a
    /// wakeup by the notify itself can deliver the reply in time; CPU load cannot change that.
    const REPLY_WITHOUT_THE_FALLBACK_POLL: std::time::Duration =
        std::time::Duration::from_millis(1);

    #[tokio::test(start_paused = true)]
    async fn client_wakes_on_notify_instead_of_polling() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let notify = Arc::new(tokio::sync::Notify::new());
        let shared_tx_ids: std::sync::Arc<std::sync::Mutex<Vec<TxIdAndSize>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let tx_ids_handle = shared_tx_ids.clone();

        let source = NotifyMockTxSource {
            notify: notify.clone(),
            tx_ids: shared_tx_ids,
            txs: vec![([0xDD; 32], vec![0x99])],
        };

        let handle = tokio::spawn(async move {
            let cancel = CancellationToken::new();
            TxSubmissionClient::run(&mut channel, &source, TxWindow::OfTheProtocol, &cancel).await
        });

        // Read MsgInit
        let _ = egress_rx.recv().await.unwrap();

        // Send blocking MsgRequestTxIds
        let req = encode_message(&TxSubmissionMessage::MsgRequestTxIds {
            blocking: true,
            ack_count: 0,
            req_count: 10,
        });
        ingress_tx.send(Bytes::from(req)).await.unwrap();

        // Client should be waiting on the notify (not polling).
        // Verify no message within 100ms.
        let timeout_result =
            tokio::time::timeout(std::time::Duration::from_millis(100), egress_rx.recv()).await;
        assert!(
            timeout_result.is_err(),
            "client should be waiting on notify"
        );

        // "Add a tx to the mempool" via the shared handle, then fire notify.
        tx_ids_handle.lock().unwrap().push(TxIdAndSize {
            era_id: 6,
            tx_id: [0xDD; 32],
            size_in_bytes: 200,
        });
        notify.notify_waiters();

        // The client must wake on the notify and reply before the paused clock moves
        // (proving it used Notify, not the 500 ms polling).
        let reply_result =
            tokio::time::timeout(REPLY_WITHOUT_THE_FALLBACK_POLL, egress_rx.recv()).await;
        assert!(
            reply_result.is_ok(),
            "client should wake from notify and reply promptly"
        );
        let (_, _, reply_bytes) = reply_result.unwrap().unwrap();
        if let TxSubmissionMessage::MsgReplyTxIds(ids) = decode_message(&reply_bytes).unwrap() {
            assert_eq!(ids.len(), 1);
            assert_eq!(ids[0].tx_id, [0xDD; 32]);
        } else {
            panic!("expected MsgReplyTxIds");
        }

        // Clean up
        handle.abort();
        let _ = handle.await;
    }

    /// Regression test for #521: cert-bearing txs sat in the relay's mempool
    /// for ~60 s before propagating to the BP.
    ///
    /// Root cause: a race between `get_tx_ids` returning empty and the
    /// `Notify::notified()` future being created. `Notify::notify_waiters()`
    /// does NOT buffer; if it fires before a `Notified` is created, the
    /// wake is lost and the client blocks until the next admission.
    ///
    /// This test simulates the race: it adds a tx and fires `notify_waiters`
    /// BEFORE the client enters its inner wait loop. The fixed client must
    /// re-query the mempool before awaiting (so it picks up the tx without
    /// needing a second notify). That the `Notified` is armed before the
    /// re-query is pinned by `client_notify_fired_inside_the_requery_is_not_lost`.
    #[tokio::test(start_paused = true)]
    async fn client_does_not_miss_notify_fired_before_blocking_wait() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let notify = Arc::new(tokio::sync::Notify::new());
        let shared_tx_ids: std::sync::Arc<std::sync::Mutex<Vec<TxIdAndSize>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let tx_ids_handle = shared_tx_ids.clone();

        let source = NotifyMockTxSource {
            notify: notify.clone(),
            tx_ids: shared_tx_ids,
            txs: vec![([0xEE; 32], vec![0x77])],
        };

        let handle = tokio::spawn(async move {
            let cancel = CancellationToken::new();
            TxSubmissionClient::run(&mut channel, &source, TxWindow::OfTheProtocol, &cancel).await
        });

        // Drain MsgInit (sent immediately on startup).
        let _ = egress_rx.recv().await.unwrap();

        // Inject the tx and fire notify_waiters() BEFORE sending
        // MsgRequestTxIds. This reproduces the race where notify_waiters
        // fires while no Notified is yet listening:
        //
        //   - In the buggy code, the client would call get_tx_ids (empty
        //     because we haven't sent the request yet — wait, actually
        //     the request hasn't been received yet, so the client is
        //     blocked on channel.recv()).
        //
        // Actually, the more direct repro is: send MsgRequestTxIds first,
        // then BEFORE the client wakes from recv to call get_tx_ids, push
        // the tx and fire notify. The client's get_tx_ids will then return
        // [tx] on first call — no race. That's not the bug.
        //
        // The real bug is: send MsgRequestTxIds, client's get_tx_ids
        // returns empty (mempool empty), client enters inner wait loop.
        // Between get_tx_ids returning empty and Notified being created,
        // a tx is added and notify_waiters fires.
        //
        // We can't deterministically schedule that micro-window in a test,
        // but we CAN guarantee Notified-first ordering by: registering the
        // mempool tx + firing notify_waiters AFTER MsgRequestTxIds arrives
        // but BEFORE the inner wait sleep completes. We use a longer sleep
        // before sending MsgRequestTxIds to give the test predictable
        // timing.
        //
        // Easier deterministic repro: do the "add + notify_waiters" at the
        // same time as sending MsgRequestTxIds. With the fix, the client's
        // re-query inside the inner loop picks up the tx without needing
        // another notify. With the buggy await-first code, the client
        // would block until the 500ms fallback elapses (or forever if no
        // fallback).

        // Add the tx and fire notify_waiters (this is the "stale" notify
        // that the buggy code misses).
        tx_ids_handle.lock().unwrap().push(TxIdAndSize {
            era_id: 6,
            tx_id: [0xEE; 32],
            size_in_bytes: 200,
        });
        notify.notify_waiters();

        // Now send the blocking MsgRequestTxIds. The client will call
        // get_tx_ids inside the outer match arm and find the tx
        // immediately (no inner-loop entry needed for this exact path).
        let req = encode_message(&TxSubmissionMessage::MsgRequestTxIds {
            blocking: true,
            ack_count: 0,
            req_count: 10,
        });
        ingress_tx.send(Bytes::from(req)).await.unwrap();

        // Expect MsgReplyTxIds before the paused clock moves (no 500 ms fallback).
        let reply_result =
            tokio::time::timeout(REPLY_WITHOUT_THE_FALLBACK_POLL, egress_rx.recv()).await;
        assert!(
            reply_result.is_ok(),
            "client should respond promptly: the tx is found by the re-query"
        );
        let (_, _, reply_bytes) = reply_result.unwrap().unwrap();
        if let TxSubmissionMessage::MsgReplyTxIds(ids) = decode_message(&reply_bytes).unwrap() {
            assert_eq!(ids.len(), 1);
            assert_eq!(ids[0].tx_id, [0xEE; 32]);
        } else {
            panic!("expected MsgReplyTxIds");
        }

        handle.abort();
        let _ = handle.await;
    }

    /// Regression test for #521 — the harder race variant.
    ///
    /// The client receives a blocking MsgRequestTxIds when the mempool is
    /// empty. It enters the inner wait loop. After get_tx_ids returns empty
    /// inside the loop (or, in the buggy code, after `notify.notified()`
    /// has not yet been created), a tx is admitted and notify_waiters
    /// fires. With the fix, the re-query inside the loop sees the tx
    /// without requiring a second wake-up. With the buggy code, the loop
    /// would block on Notified until either (a) the 500 ms fallback fires
    /// (current code) or (b) a subsequent admission, whichever came first.
    #[tokio::test(start_paused = true)]
    async fn client_inner_loop_picks_up_tx_added_just_before_wait() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let notify = Arc::new(tokio::sync::Notify::new());
        let shared_tx_ids: std::sync::Arc<std::sync::Mutex<Vec<TxIdAndSize>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let tx_ids_handle = shared_tx_ids.clone();

        let source = NotifyMockTxSource {
            notify: notify.clone(),
            tx_ids: shared_tx_ids,
            txs: vec![([0xCC; 32], vec![0x44])],
        };

        let handle = tokio::spawn(async move {
            let cancel = CancellationToken::new();
            TxSubmissionClient::run(&mut channel, &source, TxWindow::OfTheProtocol, &cancel).await
        });

        // Drain MsgInit.
        let _ = egress_rx.recv().await.unwrap();

        // Send blocking MsgRequestTxIds with empty mempool — client enters
        // the inner wait loop.
        let req = encode_message(&TxSubmissionMessage::MsgRequestTxIds {
            blocking: true,
            ack_count: 0,
            req_count: 10,
        });
        ingress_tx.send(Bytes::from(req)).await.unwrap();

        // Yield briefly so the client task gets a chance to run, hit the
        // empty get_tx_ids, and enter the inner wait loop.
        tokio::task::yield_now().await;

        // Now add a tx and fire notify_waiters after the client has parked on
        // its armed `Notified`, so the wake is observed. (The window between
        // the re-query and the park is staged by
        // `client_notify_fired_inside_the_requery_is_not_lost`.)
        tx_ids_handle.lock().unwrap().push(TxIdAndSize {
            era_id: 6,
            tx_id: [0xCC; 32],
            size_in_bytes: 250,
        });
        notify.notify_waiters();

        // The client must respond before the paused clock moves, so before
        // the 500 ms fallback could fire — proving it observed the wake-up
        // (not just the polling fallback).
        let reply_result =
            tokio::time::timeout(REPLY_WITHOUT_THE_FALLBACK_POLL, egress_rx.recv()).await;
        assert!(
            reply_result.is_ok(),
            "fixed client must observe notify_waiters fired right before await"
        );
        let (_, _, reply_bytes) = reply_result.unwrap().unwrap();
        if let TxSubmissionMessage::MsgReplyTxIds(ids) = decode_message(&reply_bytes).unwrap() {
            assert_eq!(ids.len(), 1);
            assert_eq!(ids[0].tx_id, [0xCC; 32]);
        } else {
            panic!("expected MsgReplyTxIds");
        }

        handle.abort();
        let _ = handle.await;
    }

    /// A `TxSource` whose mempool snapshot is empty when the client re-queries it, and whose
    /// tx is admitted (with `notify_waiters`) while that re-query is still running. This is
    /// the window Haskell's STM retry cannot miss: a tx added between the check and the block.
    struct AdmitDuringRequerySource {
        notify: Arc<tokio::sync::Notify>,
        calls: std::sync::atomic::AtomicUsize,
        admitted: std::sync::Mutex<Vec<TxIdAndSize>>,
    }

    impl TxSource for AdmitDuringRequerySource {
        fn get_tx_ids(&self, _ack_count: u16, max_count: u16) -> Vec<TxIdAndSize> {
            use std::sync::atomic::Ordering;
            match self.calls.fetch_add(1, Ordering::SeqCst) {
                // The request handler's own query: empty, so the client blocks.
                0 => Vec::new(),
                // The re-query inside the wait loop: it reads the empty snapshot, then the
                // tx is admitted and the mempool notifies before the query returns.
                1 => {
                    self.admitted.lock().unwrap().push(TxIdAndSize {
                        era_id: 6,
                        tx_id: [0xAB; 32],
                        size_in_bytes: 100,
                    });
                    self.notify.notify_waiters();
                    Vec::new()
                }
                _ => self
                    .admitted
                    .lock()
                    .unwrap()
                    .iter()
                    .take(max_count as usize)
                    .cloned()
                    .collect(),
            }
        }

        fn get_txs(&self, _tx_ids: &[(u8, [u8; 32])]) -> Vec<(u8, Vec<u8>)> {
            Vec::new()
        }

        fn has_pending(&self) -> bool {
            !self.admitted.lock().unwrap().is_empty()
        }

        fn tx_notify(&self) -> Option<Arc<tokio::sync::Notify>> {
            Some(self.notify.clone())
        }
    }

    /// For #1814: a `notify_waiters` fired from inside the re-query must wake the client. The
    /// wake-up has to be armed before the re-query, because `notify_waiters` stores no permit.
    /// On the paused clock the reply arrives at virtual time zero if the notify woke the
    /// client, and at 500 ms if only the fallback poll found the tx.
    #[tokio::test(start_paused = true)]
    async fn client_notify_fired_inside_the_requery_is_not_lost() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let source = AdmitDuringRequerySource {
            notify: Arc::new(tokio::sync::Notify::new()),
            calls: std::sync::atomic::AtomicUsize::new(0),
            admitted: std::sync::Mutex::new(Vec::new()),
        };
        let handle = tokio::spawn(async move {
            let cancel = CancellationToken::new();
            TxSubmissionClient::run(&mut channel, &source, TxWindow::OfTheProtocol, &cancel).await
        });

        let _ = egress_rx.recv().await.unwrap();
        let req = encode_message(&TxSubmissionMessage::MsgRequestTxIds {
            blocking: true,
            ack_count: 0,
            req_count: 10,
        });
        ingress_tx.send(Bytes::from(req)).await.unwrap();

        let started = tokio::time::Instant::now();
        let (_, _, reply_bytes) = egress_rx.recv().await.unwrap();
        let waited = started.elapsed();
        assert!(
            waited < std::time::Duration::from_millis(500),
            "the notify fired inside the re-query was lost: the reply came from the fallback \
             poll after {waited:?}"
        );
        match decode_message(&reply_bytes).unwrap() {
            TxSubmissionMessage::MsgReplyTxIds(ids) => {
                assert_eq!(ids.len(), 1);
                assert_eq!(ids[0].tx_id, [0xAB; 32]);
            }
            other => panic!("expected MsgReplyTxIds, got {other:?}"),
        }

        handle.abort();
        let _ = handle.await;
    }

    /// In `StIdle` the client accepts at most `smallByteLimit` (65 535) bytes per message: a
    /// `MsgRequestTxs` past it ends the session with a protocol error (`ExceededSizeLimit`).
    #[tokio::test]
    async fn client_refuses_a_request_over_the_small_byte_limit() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let source = MockTxSource {
            tx_ids: vec![],
            txs: vec![],
        };
        let handle = tokio::spawn(async move {
            let cancel = CancellationToken::new();
            TxSubmissionClient::run(&mut channel, &source, TxWindow::OfTheProtocol, &cancel).await
        });
        let _ = egress_rx.recv().await.unwrap();
        let ids: Vec<(u8, [u8; 32])> = (0..2_000u32)
            .map(|i| {
                let mut h = [0u8; 32];
                h[..4].copy_from_slice(&i.to_be_bytes());
                (6u8, h)
            })
            .collect();
        let req = encode_message(&TxSubmissionMessage::MsgRequestTxs(ids));
        assert!(req.len() > 65_535);
        ingress_tx.send(Bytes::from(req)).await.unwrap();
        let result = handle.await.unwrap();
        assert!(
            matches!(result, Err(ProtocolError::BoundsExceeded { .. })),
            "{result:?}"
        );
    }

    /// Told to terminate, the client still answers what it is asked, and ends
    /// the protocol on the next blocking `MsgRequestTxIds`, the only state in
    /// which it may (`TxSubmission/Outbound.hs` L158-172).
    #[tokio::test]
    async fn a_terminated_client_ends_on_a_blocking_request() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let source = MockTxSource {
            tx_ids: vec![TxIdAndSize {
                era_id: 6,
                tx_id: [0xAA; 32],
                size_in_bytes: 200,
            }],
            txs: vec![],
        };
        let cancel = CancellationToken::new();
        let request = |blocking, ack_count| {
            Bytes::from(encode_message(&TxSubmissionMessage::MsgRequestTxIds {
                blocking,
                ack_count,
                req_count: 3,
            }))
        };
        let remote = async {
            let mut next = async || {
                let (_, _, msg) = egress_rx.recv().await.expect("egress open");
                decode_message(&msg).unwrap()
            };
            assert!(matches!(next().await, TxSubmissionMessage::MsgInit));
            for blocking in [true, false] {
                ingress_tx.send(request(blocking, 0)).await.unwrap();
                assert!(matches!(
                    next().await,
                    TxSubmissionMessage::MsgReplyTxIds(ids) if ids.len() == 1
                ));
                cancel.cancel();
            }
            ingress_tx.send(request(true, 2)).await.unwrap();
            assert!(matches!(next().await, TxSubmissionMessage::MsgDone));
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                TxSubmissionClient::run(&mut channel, &source, TxWindow::OfTheProtocol, &cancel),
                remote
            )
        })
        .await
        .expect("the client ends");
        result.unwrap();
    }
}
