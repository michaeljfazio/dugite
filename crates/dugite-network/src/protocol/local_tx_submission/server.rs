//! LocalTxSubmission server — validates and accepts transactions from N2C clients.
//!
//! Receives `MsgSubmitTx` with era ID and raw tx CBOR, validates via `TxValidator`,
//! and responds with `MsgAcceptTx` or `MsgRejectTx`.

use minicbor::{Decoder, Encoder};

use crate::error::{MuxError, ProtocolError};
use crate::mux::channel::MuxChannel;
use crate::{MempoolCharge, TxValidator};

// CBOR message tags for LocalTxSubmission
const TAG_SUBMIT_TX: u64 = 0;
const TAG_ACCEPT_TX: u64 = 1;
const TAG_REJECT_TX: u64 = 2;
const TAG_DONE: u64 = 3;

/// LocalTxSubmission server statistics.
#[derive(Debug, Clone, Default)]
pub struct LocalTxSubmissionStats {
    /// Number of transactions submitted.
    pub submitted: u64,
    /// Number of transactions accepted.
    pub accepted: u64,
    /// Number of transactions rejected.
    pub rejected: u64,
}

/// LocalTxSubmission server that validates transactions from N2C clients.
pub struct LocalTxSubmissionServer;

/// The era a rejection is wrapped in when the validator named none
/// ([`crate::TimedJudgement::judged_era`]): the one the client tagged its tx with.
///
/// A validator over a ledger names the LEDGER's era, as it was when the tx was judged. Haskell's
/// `matchTx` turns a tx of another era, older or newer, into one of the ledger's era when that
/// era's decoder reads it (ouroboros-consensus 5.5.0.0 `HardFork/Combinator/InjectTxs.hs`
/// L215-247), and `applyHelper` injects its failures at the index of the era it was applied in
/// (`HardFork/Combinator/Mempool.hs` L490-558). A `ConwayMempoolFailure` goes there too
/// (`mkMempoolApplyTxError`, L296-305). A tx the ledger's era cannot read gets the wrong-era
/// error, which carries both eras itself. The era is the judgement's own: it is not asked for
/// again when the reply is written, when a hard fork may have passed.
fn rejection_era(judged_era: Option<u16>, tagged_era: u16) -> u16 {
    judged_era.unwrap_or(tagged_era)
}

impl LocalTxSubmissionServer {
    /// Run the LocalTxSubmission server loop.
    ///
    /// Each submission is judged by [`TxValidator::validate_tx_for_admission`] (the mempool's
    /// capacity, then the ledger), and `on_accepted` is called with
    /// `(era_id, tx_bytes, charge, stamp)` for each tx it accepts (`stamp` is
    /// [`TxValidator::admission_stamp`], read before validation). It must return `Ok(())` if
    /// the tx was successfully added to the mempool, or `Err(error)` if the mempool refused it
    /// (e.g. an input conflict); the server then sends `MsgRejectTx` carrying the error rather
    /// than `MsgAcceptTx`, preventing the protocol violation of claiming acceptance for an
    /// un-propagated transaction (C12). A tx the mempool has no room for is not refused: the
    /// submission waits until it fits (`on_accepted` reports [`crate::AdmitError::NoRoom`]).
    pub async fn run<V, F>(
        channel: &mut MuxChannel,
        validator: &V,
        mut on_accepted: F,
    ) -> Result<LocalTxSubmissionStats, ProtocolError>
    where
        V: TxValidator,
        F: FnMut(u16, Vec<u8>, MempoolCharge, Option<u64>) -> Result<(), crate::AdmitError> + Send,
    {
        let mut stats = LocalTxSubmissionStats::default();

        loop {
            let msg_bytes = match channel.recv().await {
                Ok(b) => b,
                // Client closed the connection without sending MsgDone — treat as
                // a graceful disconnect and return the accumulated stats so that
                // the node can update its metrics correctly.
                Err(MuxError::BearerClosed | MuxError::ChannelClosed) => {
                    tracing::debug!(?stats, "local tx submission: client disconnected");
                    return Ok(stats);
                }
                Err(e) => return Err(ProtocolError::from(e)),
            };
            let mut dec = Decoder::new(&msg_bytes);

            let _arr_len = dec.array().map_err(|e| ProtocolError::CborDecode {
                protocol: "LocalTxSubmission",
                reason: e.to_string(),
            })?;
            let tag = dec.u64().map_err(|e| ProtocolError::CborDecode {
                protocol: "LocalTxSubmission",
                reason: e.to_string(),
            })?;

            match tag {
                TAG_SUBMIT_TX => {
                    stats.submitted += 1;

                    // Decode [era_id, tx_bytes]
                    let _inner_arr = dec.array().map_err(|e| ProtocolError::CborDecode {
                        protocol: "LocalTxSubmission",
                        reason: e.to_string(),
                    })?;
                    let era_id = dec.u16().map_err(|e| ProtocolError::CborDecode {
                        protocol: "LocalTxSubmission",
                        reason: e.to_string(),
                    })?;
                    // The tx is `#6.24(bytes)`: the `GenTx` of every Shelley-based era is
                    // `wrapCBORinCBOR` (ouroboros-consensus release-5.4.0.1
                    // `Shelley/Ledger/Mempool.hs` L285-290, `unwrapCBORinCBOR` on decode,
                    // reached through the HFC `dispatchDecoder`). A bare byte string, or any
                    // other tag, is a decoding failure, which ends the mini-protocol; the node
                    // used to read the bare form and answer a structured `MsgRejectTx` to a
                    // wrong tag.
                    let tx_bytes = {
                        use minicbor::data::Type;
                        let malformed = |reason: String| ProtocolError::CborDecode {
                            protocol: "LocalTxSubmission",
                            reason,
                        };
                        match dec.datatype() {
                            Ok(Type::Tag) => {
                                let tag = dec.tag().map_err(|e| malformed(e.to_string()))?;
                                if tag.as_u64() != 24 {
                                    return Err(malformed(format!(
                                        "GenTx must be #6.24(bytes), got tag {}",
                                        tag.as_u64()
                                    )));
                                }
                                dec.bytes().map_err(|e| malformed(e.to_string()))?.to_vec()
                            }
                            // Byron's `GenTx` is `[0, [tag, payload]]`, with no tag-24 wrapper
                            // (ouroboros-consensus `Byron/Node/Serialisation.hs` L177-179;
                            // golden `GenTx_Byron`). Its raw CBOR value goes to the validator,
                            // which answers `WrongEra` for any ledger past Byron, as consensus
                            // does after `matchTx` fails to re-decode it.
                            Ok(Type::Array) if era_id == 0 => {
                                let start = dec.position();
                                dec.skip().map_err(|e| malformed(e.to_string()))?;
                                msg_bytes[start..dec.position()].to_vec()
                            }
                            Ok(other) => {
                                return Err(malformed(format!(
                                    "GenTx must be #6.24(bytes), got {other:?}"
                                )));
                            }
                            Err(e) => return Err(malformed(e.to_string())),
                        }
                    };

                    // Queue behind the other submitters, judge the tx (the mempool's capacity,
                    // then the ledger) and insert it. A tx the pool has no room for makes the
                    // client WAIT, as `cardano-node`'s `addLocalTxs` does (no timeout of ours:
                    // `localTxSubmissionServer`, ouroboros-consensus release-5.4.0.1
                    // `MiniProtocol/LocalTxSubmission/Server.hs` L31-36, and no time limit on
                    // the local protocol), and is judged again, against the ledger as it then
                    // is, once there is room. The admission stamp is read BEFORE each
                    // validation reads the ledger, so an insert after a Phase-2 basis change is
                    // refused and the tx validated again rather than kept with a stale verdict.
                    //
                    // The era a rejection goes out under comes back with the verdict: it is
                    // the one the validator judged the tx in.
                    let (verdict, judged_era) = crate::admit_when_room_in_era(
                        "n2c",
                        validator,
                        false,
                        era_id,
                        &tx_bytes,
                        |charge, stamp| on_accepted(era_id, tx_bytes.clone(), charge, stamp),
                    )
                    .await;
                    let judged_era = rejection_era(judged_era, era_id);
                    match verdict {
                        // `ExnMempoolTimeout` out of `addLocalTxs`: the server's thread dies, and
                        // with it this connection. No reply is sent.
                        Ok(Err(crate::AdmitError::TimedOut { elapsed })) => {
                            return Err(ProtocolError::MempoolTimeout {
                                protocol: "LocalTxSubmission",
                                elapsed,
                            });
                        }
                        Ok(admitted) => {
                            // C12 fix: the `on_accepted` closure must return Ok(()) if the
                            // transaction was successfully added to the mempool, or Err(reason)
                            // if the mempool rejected it (e.g. capacity exceeded). We MUST NOT
                            // send MsgAcceptTx if the tx was not actually admitted, as that is a
                            // protocol violation — the client believes the tx will be propagated.
                            match admitted {
                                Ok(()) => {
                                    stats.accepted += 1;

                                    // Send MsgAcceptTx
                                    let mut buf = Vec::new();
                                    let mut enc = Encoder::new(&mut buf);
                                    enc.array(1).expect("infallible");
                                    enc.u64(TAG_ACCEPT_TX).expect("infallible");
                                    channel.send(buf).await.map_err(ProtocolError::from)?;
                                }
                                Err(error) => {
                                    // The mempool refused the tx after the validator accepted it.
                                    stats.rejected += 1;
                                    let refusal = match error {
                                        // `admit_when_room` judges the tx again on this and
                                        // never returns it: no client is told to resubmit.
                                        crate::AdmitError::StaleBasis => {
                                            tracing::warn!(
                                                era_id,
                                                "N2C tx NOT admitted: the ledger or the mempool \
                                                 changed under every validation attempt — client \
                                                 may resubmit"
                                            );
                                            crate::TxValidationError::Other(
                                                "ledger changed during validation, resubmit"
                                                    .to_string(),
                                            )
                                        }
                                        // `admit_when_room` waits on this and never returns it.
                                        crate::AdmitError::NoRoom => {
                                            crate::TxValidationError::ConwayMempoolFailure {
                                                text: crate::MEMPOOL_FULL_TEXT.to_string(),
                                            }
                                        }
                                        crate::AdmitError::Other(refusal) => {
                                            tracing::warn!(era_id, reason = ?refusal, "N2C tx rejected: mempool add failed after validator Ok");
                                            *refusal
                                        }
                                        // Handled above, before the reply is built.
                                        crate::AdmitError::TimedOut { elapsed } => {
                                            return Err(ProtocolError::MempoolTimeout {
                                                protocol: "LocalTxSubmission",
                                                elapsed,
                                            });
                                        }
                                    };
                                    let apply_tx_err =
                                        super::encode::encode_apply_tx_err(&refusal, judged_era);
                                    let mut buf = Vec::new();
                                    let mut enc = Encoder::new(&mut buf);
                                    enc.array(2).expect("infallible");
                                    enc.u64(TAG_REJECT_TX).expect("infallible");
                                    let writer = enc.writer_mut();
                                    writer.extend_from_slice(&apply_tx_err);
                                    channel.send(buf).await.map_err(ProtocolError::from)?;
                                }
                            }
                        }
                        // The tx does not decode in the era its envelope names (or names
                        // no era): a codec failure in cardano-node, which ends the
                        // mini-protocol rather than answering `MsgRejectTx`.
                        Err(crate::TxValidationError::DecodeFailed { reason }) => {
                            return Err(ProtocolError::CborDecode {
                                protocol: "LocalTxSubmission",
                                reason: format!("GenTx of era {era_id} does not decode: {reason}"),
                            });
                        }
                        Err(e) => {
                            stats.rejected += 1;
                            tracing::warn!(era_id, reason = %format!("{e:?}"), "N2C tx rejected: validation failed");

                            // Send MsgRejectTx = [2, ApplyTxErr]
                            // where ApplyTxErr = [[era_id, [failure_0, ...]]]
                            // encoded as structured CBOR matching Haskell cardano-node.
                            let apply_tx_err = super::encode::encode_apply_tx_err(&e, judged_era);
                            let mut buf = Vec::new();
                            let mut enc = Encoder::new(&mut buf);
                            enc.array(2).expect("infallible");
                            enc.u64(TAG_REJECT_TX).expect("infallible");
                            let writer = enc.writer_mut();
                            writer.extend_from_slice(&apply_tx_err);
                            channel.send(buf).await.map_err(ProtocolError::from)?;
                        }
                    }
                }
                TAG_DONE => {
                    tracing::debug!(?stats, "local tx submission: client done");
                    return Ok(stats);
                }
                _ => {
                    return Err(ProtocolError::InvalidMessage {
                        protocol: "LocalTxSubmission",
                        tag: tag as u8,
                        reason: format!("unexpected message tag: {tag}"),
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TxValidationError;
    use bytes::Bytes;
    use tokio::sync::mpsc;

    struct AcceptAllValidator;
    impl TxValidator for AcceptAllValidator {
        // No mempool, so no queue of submitters: an explicit empty turn.
        fn admission_state(&self) -> crate::BoxFuture<'_, crate::AdmissionState> {
            Box::pin(std::future::ready(crate::AdmissionState::default()))
        }
        fn admission_turn(&self, _remote: bool) -> crate::BoxFuture<'_, crate::AdmissionTurn> {
            Box::pin(std::future::ready(crate::AdmissionTurn::default()))
        }
        // No mempool, so no room that changes: a test double never reports "no room".
        fn room_version(&self) -> u64 {
            0
        }
        // No pool, and `room_changed` never resolves: the pair is never consulted.
        fn room_size(&self) -> (usize, usize) {
            (0, 0)
        }
        fn room_changed(&self, _seen: u64) -> crate::BoxFuture<'_, ()> {
            Box::pin(std::future::pending())
        }
        fn validate_tx(&self, _era_id: u16, _tx_bytes: &[u8]) -> Result<(), TxValidationError> {
            Ok(())
        }
    }

    struct RejectAllValidator;
    impl TxValidator for RejectAllValidator {
        // No mempool, so no queue of submitters: an explicit empty turn.
        fn admission_state(&self) -> crate::BoxFuture<'_, crate::AdmissionState> {
            Box::pin(std::future::ready(crate::AdmissionState::default()))
        }
        fn admission_turn(&self, _remote: bool) -> crate::BoxFuture<'_, crate::AdmissionTurn> {
            Box::pin(std::future::ready(crate::AdmissionTurn::default()))
        }
        // No mempool, so no room that changes: a test double never reports "no room".
        fn room_version(&self) -> u64 {
            0
        }
        // No pool, and `room_changed` never resolves: the pair is never consulted.
        fn room_size(&self) -> (usize, usize) {
            (0, 0)
        }
        fn room_changed(&self, _seen: u64) -> crate::BoxFuture<'_, ()> {
            Box::pin(std::future::pending())
        }
        fn validate_tx(&self, _era_id: u16, _tx_bytes: &[u8]) -> Result<(), TxValidationError> {
            Err(TxValidationError::Other("test rejection".to_string()))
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
            6,
            crate::mux::Direction::ResponderDir,
            egress_tx,
            ingress_rx,
            1_000_000,
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        (channel, egress_rx, ingress_tx)
    }

    /// Encode a MsgSubmitTx for testing.
    fn encode_submit_tx(era_id: u16, tx_bytes: &[u8]) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(2).expect("infallible");
        enc.u64(TAG_SUBMIT_TX).expect("infallible");
        enc.array(2).expect("infallible");
        enc.u16(era_id).expect("infallible");
        // `GenTx` = `[era, #6.24(bytes)]`
        enc.tag(minicbor::data::Tag::new(24)).expect("infallible");
        enc.bytes(tx_bytes).expect("infallible");
        buf
    }

    /// Encode a MsgDone for testing.
    fn encode_done() -> Vec<u8> {
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(1).expect("infallible");
        enc.u64(TAG_DONE).expect("infallible");
        buf
    }

    #[tokio::test]
    async fn accepts_valid_tx() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let validator = AcceptAllValidator;
        let accepted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let accepted_clone = accepted.clone();

        let handle = tokio::spawn(async move {
            LocalTxSubmissionServer::run(&mut channel, &validator, move |era, tx, _, _| {
                accepted_clone.lock().unwrap().push((era, tx));
                Ok(())
            })
            .await
        });

        // Submit a tx
        let submit = encode_submit_tx(6, &[0xDE, 0xAD]);
        ingress_tx.send(Bytes::from(submit)).await.unwrap();

        // Should get MsgAcceptTx
        let (_, _, resp) = egress_rx.recv().await.unwrap();
        let mut dec = Decoder::new(&resp);
        dec.array().unwrap();
        assert_eq!(dec.u64().unwrap(), TAG_ACCEPT_TX);

        // Send MsgDone
        ingress_tx.send(Bytes::from(encode_done())).await.unwrap();

        let stats = handle.await.unwrap().unwrap();
        assert_eq!(stats.submitted, 1);
        assert_eq!(stats.accepted, 1);
        assert_eq!(stats.rejected, 0);

        let accepted = accepted.lock().unwrap();
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].0, 6); // era
        assert_eq!(accepted[0].1, vec![0xDE, 0xAD]); // tx bytes
    }

    #[tokio::test]
    async fn rejects_invalid_tx() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let validator = RejectAllValidator;

        let handle = tokio::spawn(async move {
            LocalTxSubmissionServer::run(&mut channel, &validator, |_, _, _, _| Ok(())).await
        });

        let submit = encode_submit_tx(6, &[0xBA, 0xAD]);
        ingress_tx.send(Bytes::from(submit)).await.unwrap();

        // Should get MsgRejectTx with structured CBOR
        let (_, _, resp) = egress_rx.recv().await.unwrap();
        let mut dec = Decoder::new(&resp);
        dec.array().unwrap();
        assert_eq!(dec.u64().unwrap(), TAG_REJECT_TX);

        // Verify ApplyTxErr structure: [[era_id, [failure_0, ...]]]
        let outer_len = dec.array().unwrap().unwrap();
        assert_eq!(outer_len, 1, "outer HFC wrapper must be array(1)");
        let inner_len = dec.array().unwrap().unwrap();
        assert_eq!(inner_len, 2, "inner must be [era_id, failures]");
        let era_id = dec.u16().unwrap();
        assert_eq!(era_id, 6);
        let n_failures = dec.array().unwrap().unwrap();
        assert_eq!(n_failures, 1, "one rejection failure");

        // The failure should be ConwayMempoolFailure (tag 7) since RejectAllValidator
        // returns Other("test rejection") which falls through to mempool fallback.
        // C8 fix: the text must NOT contain internal Rust debug formatting.
        let failure_len = dec.array().unwrap().unwrap();
        assert_eq!(failure_len, 2);
        let ledger_tag = dec.u8().unwrap();
        assert_eq!(ledger_tag, 7, "ConwayMempoolFailure");
        let text = dec.str().unwrap();
        // The sanitized message must not contain Rust struct/field names.
        assert!(
            !text.contains('{') && !text.contains('}') && !text.contains("Other"),
            "rejection text must be sanitized: got {text:?}"
        );

        // Send MsgDone
        ingress_tx.send(Bytes::from(encode_done())).await.unwrap();

        let stats = handle.await.unwrap().unwrap();
        assert_eq!(stats.submitted, 1);
        assert_eq!(stats.accepted, 0);
        assert_eq!(stats.rejected, 1);
    }

    /// Every failure is wrapped in the era of the LEDGER, as Haskell's `injectApplyTxErr` does
    /// (see [`rejection_era`]), whether the client tagged its tx with an older or a newer era;
    /// with a validator that does not know the ledger's era the tagged one is kept.
    #[tokio::test]
    async fn a_rejection_is_wrapped_in_the_ledgers_era() {
        struct Refusing(Option<u16>, TxValidationError);
        impl TxValidator for Refusing {
            fn admission_state(&self) -> crate::BoxFuture<'_, crate::AdmissionState> {
                Box::pin(std::future::ready(crate::AdmissionState::default()))
            }
            fn admission_turn(&self, _remote: bool) -> crate::BoxFuture<'_, crate::AdmissionTurn> {
                Box::pin(std::future::ready(crate::AdmissionTurn::default()))
            }
            fn room_version(&self) -> u64 {
                0
            }
            fn room_size(&self) -> (usize, usize) {
                (0, 0)
            }
            fn room_changed(&self, _seen: u64) -> crate::BoxFuture<'_, ()> {
                Box::pin(std::future::pending())
            }
            fn ledger_era_id(&self) -> Option<u16> {
                self.0
            }
            fn validate_tx(&self, _: u16, _: &[u8]) -> Result<(), TxValidationError> {
                Err(self.1.clone())
            }
        }
        let mempool = TxValidationError::ConwayMempoolFailure {
            text: "MempoolTxTooSlow".to_string(),
        };
        let ledger = TxValidationError::OutsideValidityInterval {
            invalid_before: None,
            invalid_hereafter: Some(1),
            current_slot: 2,
        };
        for (failure, tagged, ledger_era, expected) in [
            (&mempool, 5, Some(6), 6),
            (&mempool, 5, None, 5),
            (&ledger, 5, Some(6), 6),
            (&ledger, 6, Some(5), 5),
            (&ledger, 6, Some(6), 6),
            (&ledger, 5, None, 5),
        ] {
            let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
            let validator = Refusing(ledger_era, failure.clone());
            let handle = tokio::spawn(async move {
                LocalTxSubmissionServer::run(&mut channel, &validator, |_, _, _, _| Ok(())).await
            });
            ingress_tx
                .send(Bytes::from(encode_submit_tx(tagged, &[0xBA, 0xAD])))
                .await
                .unwrap();
            let (_, _, resp) = egress_rx.recv().await.unwrap();
            let mut dec = Decoder::new(&resp);
            dec.array().unwrap();
            assert_eq!(dec.u64().unwrap(), TAG_REJECT_TX);
            dec.array().unwrap();
            dec.array().unwrap();
            assert_eq!(
                dec.u16().unwrap(),
                expected,
                "{failure:?} of a tx tagged {tagged}, ledger era {ledger_era:?}"
            );
            ingress_tx.send(Bytes::from(encode_done())).await.unwrap();
            handle.await.unwrap().unwrap();
        }
    }

    /// A rejection goes out under the era its tx was judged in, at a hard fork too. The ledger
    /// here crosses from era 5 to era 6 while the first tx is judged: its verdict is era 5's and
    /// goes out under index 5, though the ledger is in era 6 when the reply is written, and the
    /// tx is judged once. (`applyHelper` injects the error at the index of the era it applied
    /// the tx in, ouroboros-consensus 5.5.0.0 `HardFork/Combinator/Mempool.hs` L477-558.) After
    /// the fork a tx of the new era and one still tagged with the old era are both judged in
    /// era 6 and answered under 6.
    ///
    /// With `names_its_era` the validator returns the era with its verdict, as the node's does;
    /// without, the default asks the validator for the ledger's era before it judges.
    async fn rejections_at_a_hard_fork(names_its_era: bool) {
        use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
        use std::sync::Arc;
        struct Forking {
            era: AtomicU16,
            judged: Arc<AtomicUsize>,
            names_its_era: bool,
        }
        fn failure_of(era: u16) -> TxValidationError {
            TxValidationError::FeeTooSmall {
                minimum: u64::from(era) * 100_000,
                actual: 1,
            }
        }
        impl Forking {
            /// The verdict of the era the ledger is in; then the ledger moves on to era 6.
            fn judge(&self) -> (u16, TxValidationError) {
                let era = self.era.load(Ordering::SeqCst);
                self.judged.fetch_add(1, Ordering::SeqCst);
                self.era.store(6, Ordering::SeqCst);
                (era, failure_of(era))
            }
        }
        impl TxValidator for Forking {
            fn admission_state(&self) -> crate::BoxFuture<'_, crate::AdmissionState> {
                Box::pin(std::future::ready(crate::AdmissionState::default()))
            }
            fn admission_turn(&self, _remote: bool) -> crate::BoxFuture<'_, crate::AdmissionTurn> {
                Box::pin(std::future::ready(crate::AdmissionTurn::default()))
            }
            fn room_version(&self) -> u64 {
                0
            }
            fn room_size(&self) -> (usize, usize) {
                (0, 0)
            }
            fn room_changed(&self, _seen: u64) -> crate::BoxFuture<'_, ()> {
                Box::pin(std::future::pending())
            }
            fn ledger_era_id(&self) -> Option<u16> {
                Some(self.era.load(Ordering::SeqCst))
            }
            fn validate_tx(&self, _: u16, _: &[u8]) -> Result<(), TxValidationError> {
                Err(self.judge().1)
            }
            fn judge_for_admission(&self, era_id: u16, tx: &[u8]) -> crate::TimedJudgement {
                if !self.names_its_era {
                    // The trait's default.
                    let judged_era = self.ledger_era_id();
                    return crate::TimedJudgement {
                        verdict: self.validate_tx_for_admission(era_id, tx),
                        timing: None,
                        judged_era,
                    };
                }
                let (era, failure) = self.judge();
                crate::TimedJudgement {
                    verdict: Err(crate::AdmissionBlock::Rejected(failure)),
                    timing: None,
                    judged_era: Some(era),
                }
            }
        }

        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let judged = Arc::new(AtomicUsize::new(0));
        let validator = Forking {
            era: AtomicU16::new(5),
            judged: judged.clone(),
            names_its_era,
        };
        let handle = tokio::spawn(async move {
            LocalTxSubmissionServer::run(&mut channel, &validator, |_, _, _, _| Ok(())).await
        });
        let reply = |failure: &TxValidationError, era: u16| {
            let mut buf = Vec::new();
            let mut enc = Encoder::new(&mut buf);
            enc.array(2).unwrap();
            enc.u64(TAG_REJECT_TX).unwrap();
            buf.extend_from_slice(&super::super::encode::encode_apply_tx_err(failure, era));
            buf
        };
        // (the era the client tags its tx with, the era it is judged in)
        let submissions = [
            (5, 5), // of the old era, judged before the fork that passes under it
            (6, 6), // of the new era, after the fork
            (5, 6), // still tagged with the old era, after the fork
        ];
        for (nth, (tagged, judged_in)) in submissions.into_iter().enumerate() {
            ingress_tx
                .send(Bytes::from(encode_submit_tx(tagged, &[0xBA, 0xAD])))
                .await
                .unwrap();
            let (_, _, resp) = egress_rx.recv().await.unwrap();
            let case = format!("tx {nth} tagged {tagged}, names its era: {names_its_era}");
            assert_ne!(
                resp.to_vec(),
                reply(&failure_of(judged_in), 11 - judged_in),
                "{case}: the verdict went out under the other era"
            );
            assert_eq!(
                resp.to_vec(),
                reply(&failure_of(judged_in), judged_in),
                "{case}"
            );
            assert_eq!(
                judged.load(Ordering::SeqCst),
                nth + 1,
                "{case}: judged once"
            );
        }

        ingress_tx.send(Bytes::from(encode_done())).await.unwrap();
        let stats = handle.await.unwrap().unwrap();
        assert_eq!((stats.submitted, stats.rejected), (3, 3));
    }

    #[tokio::test]
    async fn a_rejection_at_a_hard_fork_names_the_era_the_validator_judged_in() {
        rejections_at_a_hard_fork(true).await;
    }

    #[tokio::test]
    async fn a_rejection_at_a_hard_fork_names_the_era_read_before_the_judgement() {
        rejections_at_a_hard_fork(false).await;
    }

    #[tokio::test]
    async fn rejects_with_structured_fee_error() {
        // Test that a specific validation error produces correct structured CBOR
        struct FeeTooSmallValidator;
        impl TxValidator for FeeTooSmallValidator {
            // No mempool, so no queue of submitters: an explicit empty turn.
            fn admission_state(&self) -> crate::BoxFuture<'_, crate::AdmissionState> {
                Box::pin(std::future::ready(crate::AdmissionState::default()))
            }
            fn admission_turn(&self, _remote: bool) -> crate::BoxFuture<'_, crate::AdmissionTurn> {
                Box::pin(std::future::ready(crate::AdmissionTurn::default()))
            }
            // No mempool, so no room that changes: a test double never reports "no room".
            fn room_version(&self) -> u64 {
                0
            }
            // No pool, and `room_changed` never resolves: the pair is never consulted.
            fn room_size(&self) -> (usize, usize) {
                (0, 0)
            }
            fn room_changed(&self, _seen: u64) -> crate::BoxFuture<'_, ()> {
                Box::pin(std::future::pending())
            }
            fn validate_tx(&self, _era_id: u16, _tx_bytes: &[u8]) -> Result<(), TxValidationError> {
                Err(TxValidationError::FeeTooSmall {
                    minimum: 200_000,
                    actual: 170_000,
                })
            }
        }

        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let validator = FeeTooSmallValidator;

        let handle = tokio::spawn(async move {
            LocalTxSubmissionServer::run(&mut channel, &validator, |_, _, _, _| Ok(())).await
        });

        let submit = encode_submit_tx(6, &[0xDE, 0xAD]);
        ingress_tx.send(Bytes::from(submit)).await.unwrap();

        let (_, _, resp) = egress_rx.recv().await.unwrap();
        let mut dec = Decoder::new(&resp);
        dec.array().unwrap(); // MsgRejectTx
        assert_eq!(dec.u64().unwrap(), TAG_REJECT_TX);

        // ApplyTxErr outer wrapper
        dec.array().unwrap(); // [[...]]
        dec.array().unwrap(); // [era_id, [...]]
        assert_eq!(dec.u16().unwrap(), 6);
        dec.array().unwrap(); // failures

        // ConwayLedgerPredFailure(1) → ConwayUtxowPredFailure(0) → ConwayUtxoPredFailure(5)
        dec.array().unwrap();
        assert_eq!(dec.u8().unwrap(), 1, "ConwayUtxowFailure");
        dec.array().unwrap();
        assert_eq!(dec.u8().unwrap(), 0, "UtxoFailure");
        let arr_len = dec.array().unwrap().unwrap();
        assert_eq!(arr_len, 3);
        assert_eq!(dec.u8().unwrap(), 5, "FeeTooSmallUTxO");
        assert_eq!(dec.u64().unwrap(), 200_000, "min fee first");
        assert_eq!(dec.u64().unwrap(), 170_000, "actual fee second");

        ingress_tx.send(Bytes::from(encode_done())).await.unwrap();
        let stats = handle.await.unwrap().unwrap();
        assert_eq!(stats.rejected, 1);
    }

    // ── C12 tests: mempool add failure after validator Ok ─────────────────────

    /// C12: when on_accepted returns an `Err` that is a refusal (not "no room", which waits, and
    /// not a stale basis, which validates again), server must send MsgRejectTx (not MsgAcceptTx).
    #[tokio::test]
    async fn c12_a_refused_admission_after_validation_sends_reject() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let validator = AcceptAllValidator;

        // on_accepted refuses the tx for a reason other than room.
        let handle = tokio::spawn(async move {
            LocalTxSubmissionServer::run(&mut channel, &validator, |_, _, _, _| {
                Err(crate::AdmitError::Other(Box::new(
                    TxValidationError::Other("the mempool refused the tx".to_string()),
                )))
            })
            .await
        });

        let submit = encode_submit_tx(6, &[0xDE, 0xAD]);
        ingress_tx.send(Bytes::from(submit)).await.unwrap();

        // Must receive MsgRejectTx, NOT MsgAcceptTx.
        let (_, _, resp) = egress_rx.recv().await.unwrap();
        let mut dec = Decoder::new(&resp);
        dec.array().unwrap();
        let tag = dec.u64().unwrap();
        assert_eq!(
            tag, TAG_REJECT_TX,
            "a refused admission after validation must send MsgRejectTx (got tag {tag})"
        );

        ingress_tx.send(Bytes::from(encode_done())).await.unwrap();
        let stats = handle.await.unwrap().unwrap();
        assert_eq!(stats.submitted, 1);
        assert_eq!(stats.accepted, 0, "accepted must be 0 when mempool rejects");
        assert_eq!(stats.rejected, 1, "rejected must be 1");
    }

    /// C12: when on_accepted returns Ok, server sends MsgAcceptTx as before.
    #[tokio::test]
    async fn c12_mempool_ok_sends_accept() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let validator = AcceptAllValidator;

        let handle = tokio::spawn(async move {
            LocalTxSubmissionServer::run(&mut channel, &validator, |_, _, _, _| Ok(())).await
        });

        let submit = encode_submit_tx(6, &[0xDE, 0xAD]);
        ingress_tx.send(Bytes::from(submit)).await.unwrap();

        let (_, _, resp) = egress_rx.recv().await.unwrap();
        let mut dec = Decoder::new(&resp);
        dec.array().unwrap();
        let tag = dec.u64().unwrap();
        assert_eq!(
            tag, TAG_ACCEPT_TX,
            "successful mempool add must send MsgAcceptTx"
        );

        ingress_tx.send(Bytes::from(encode_done())).await.unwrap();
        let stats = handle.await.unwrap().unwrap();
        assert_eq!(stats.accepted, 1);
        assert_eq!(stats.rejected, 0);
    }

    /// A validator over a stand-in "mempool generation": `admission_stamp` reads it, and
    /// `validate_tx` advances it for the first `advance_first` calls (the boundary block landing
    /// while the validation runs). The admission closure refuses a stamp that is not current.
    struct AdvancingValidator {
        generation: std::sync::atomic::AtomicU64,
        validations: std::sync::atomic::AtomicUsize,
        advance_first: usize,
    }
    impl TxValidator for AdvancingValidator {
        // No mempool, so no queue of submitters: an explicit empty turn.
        fn admission_state(&self) -> crate::BoxFuture<'_, crate::AdmissionState> {
            Box::pin(std::future::ready(crate::AdmissionState::default()))
        }
        fn admission_turn(&self, _remote: bool) -> crate::BoxFuture<'_, crate::AdmissionTurn> {
            Box::pin(std::future::ready(crate::AdmissionTurn::default()))
        }
        // No mempool, so no room that changes: a test double never reports "no room".
        fn room_version(&self) -> u64 {
            0
        }
        // No pool, and `room_changed` never resolves: the pair is never consulted.
        fn room_size(&self) -> (usize, usize) {
            (0, 0)
        }
        fn room_changed(&self, _seen: u64) -> crate::BoxFuture<'_, ()> {
            Box::pin(std::future::pending())
        }
        fn admission_stamp(&self) -> Option<u64> {
            Some(self.generation.load(std::sync::atomic::Ordering::SeqCst))
        }
        fn validate_tx(&self, _era_id: u16, _tx_bytes: &[u8]) -> Result<(), TxValidationError> {
            use std::sync::atomic::Ordering::SeqCst;
            if self.validations.fetch_add(1, SeqCst) < self.advance_first {
                self.generation.fetch_add(1, SeqCst);
            }
            Ok(())
        }
    }

    async fn submit_through_advancing_validator(
        advance_first: usize,
    ) -> (u64, usize, LocalTxSubmissionStats) {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let validator = std::sync::Arc::new(AdvancingValidator {
            generation: Default::default(),
            validations: Default::default(),
            advance_first,
        });
        let v = validator.clone();
        let handle = tokio::spawn(async move {
            LocalTxSubmissionServer::run(&mut channel, v.as_ref(), |_, _, _, stamp| {
                // The mempool's check: the stamp must still be the current generation.
                if stamp == Some(v.generation.load(std::sync::atomic::Ordering::SeqCst)) {
                    Ok(())
                } else {
                    Err(crate::AdmitError::StaleBasis)
                }
            })
            .await
        });
        ingress_tx
            .send(Bytes::from(encode_submit_tx(6, &[0xDE, 0xAD])))
            .await
            .unwrap();
        let (_, _, resp) = egress_rx.recv().await.unwrap();
        let mut dec = Decoder::new(&resp);
        dec.array().unwrap();
        let tag = dec.u64().unwrap();
        ingress_tx.send(Bytes::from(encode_done())).await.unwrap();
        let stats = handle.await.unwrap().unwrap();
        (
            tag,
            validator
                .validations
                .load(std::sync::atomic::Ordering::SeqCst),
            stats,
        )
    }

    /// The generation moves WHILE the validator runs, so the stamp read before it is stale at
    /// the insert: the server validates the tx again and then accepts it. Reading the stamp
    /// after `validate_tx` would see the new generation, insert at once, and validate once.
    #[tokio::test]
    async fn a_basis_change_during_validation_revalidates_instead_of_rejecting() {
        let (tag, validations, stats) = submit_through_advancing_validator(1).await;
        assert_eq!(tag, TAG_ACCEPT_TX, "a valid tx is not refused for the race");
        assert_eq!(validations, 2, "validated again after the stale insert");
        assert_eq!((stats.accepted, stats.rejected), (1, 0));
    }

    /// However often the basis moves under the validation, the tx is validated once more for
    /// each move and accepted: `MsgRejectTx` is never sent for it. Haskell's `doAddTx` has no
    /// such refusal (ouroboros-consensus 5.5.0.0 `Mempool/Update.hs` L207-317).
    #[tokio::test]
    async fn a_basis_that_moves_any_number_of_times_never_rejects_the_tx() {
        for moves in [
            crate::MAX_STALE_BASIS_RETRIES,
            crate::MAX_STALE_BASIS_RETRIES + 1,
            crate::MAX_STALE_BASIS_RETRIES + 2,
            17,
        ] {
            let (tag, validations, stats) = submit_through_advancing_validator(moves).await;
            assert_eq!(
                tag, TAG_ACCEPT_TX,
                "{moves} moves: a valid tx is not refused"
            );
            assert_eq!(validations, moves + 1, "{moves} moves");
            assert_eq!((stats.accepted, stats.rejected), (1, 0), "{moves} moves");
        }
    }

    // ── C9 test: non-24 CBOR tag in tx payload ────────────────────────────────

    /// A `GenTx` that is not `#6.24(bytes)` is a decoding failure in cardano-node
    /// (`unwrapCBORinCBOR`), which ends the mini-protocol: the server answers nothing and
    /// returns an error. Both a wrong tag and a bare byte string used to be tolerated (the
    /// first with a structured `MsgRejectTx`, the second silently read as the tx).
    #[tokio::test]
    async fn a_gentx_that_is_not_tag24_bytes_ends_the_session() {
        for (name, wrap) in [("tag 99", Some(99u64)), ("bare bytes", None)] {
            let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
            let validator = AcceptAllValidator;
            let accepted = std::sync::Arc::new(std::sync::Mutex::new(0u32));
            let counter = accepted.clone();
            let handle = tokio::spawn(async move {
                LocalTxSubmissionServer::run(&mut channel, &validator, move |_, _, _, _| {
                    *counter.lock().unwrap() += 1;
                    Ok(())
                })
                .await
            });

            let mut buf = Vec::new();
            let mut enc = Encoder::new(&mut buf);
            enc.array(2).expect("infallible");
            enc.u64(TAG_SUBMIT_TX).expect("infallible");
            enc.array(2).expect("infallible");
            enc.u16(6).expect("infallible"); // era_id
            if let Some(tag) = wrap {
                enc.tag(minicbor::data::Tag::new(tag)).expect("infallible");
            }
            enc.bytes(&[0xDE, 0xAD]).expect("infallible");
            ingress_tx.send(Bytes::from(buf)).await.unwrap();

            let result = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
                .await
                .unwrap_or_else(|_| panic!("{name}: the session did not end"))
                .unwrap();
            assert!(result.is_err(), "{name}: the session must end");
            assert!(egress_rx.try_recv().is_err(), "{name}: nothing is answered");
            assert_eq!(*accepted.lock().unwrap(), 0, "{name}: nothing is admitted");
        }
    }

    /// A tx the validator reports as undecodable in its tagged era (`DecodeFailed`: a decoder
    /// refusal, or an era index no era has) is a codec failure too.
    #[tokio::test]
    async fn a_tx_that_does_not_decode_in_its_tagged_era_ends_the_session() {
        struct Undecodable;
        impl TxValidator for Undecodable {
            // No mempool, so no queue of submitters: an explicit empty turn.
            fn admission_state(&self) -> crate::BoxFuture<'_, crate::AdmissionState> {
                Box::pin(std::future::ready(crate::AdmissionState::default()))
            }
            fn admission_turn(&self, _remote: bool) -> crate::BoxFuture<'_, crate::AdmissionTurn> {
                Box::pin(std::future::ready(crate::AdmissionTurn::default()))
            }
            // No mempool, so no room that changes: a test double never reports "no room".
            fn room_version(&self) -> u64 {
                0
            }
            // No pool, and `room_changed` never resolves: the pair is never consulted.
            fn room_size(&self) -> (usize, usize) {
                (0, 0)
            }
            fn room_changed(&self, _seen: u64) -> crate::BoxFuture<'_, ()> {
                Box::pin(std::future::pending())
            }
            fn validate_tx(&self, _era_id: u16, _tx: &[u8]) -> Result<(), TxValidationError> {
                Err(TxValidationError::DecodeFailed {
                    reason: "unknown era id".into(),
                })
            }
        }
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let handle = tokio::spawn(async move {
            LocalTxSubmissionServer::run(&mut channel, &Undecodable, |_, _, _, _| Ok(())).await
        });
        ingress_tx
            .send(Bytes::from(encode_submit_tx(200, &[0xDE, 0xAD])))
            .await
            .unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("the session must end")
            .unwrap();
        assert!(result.is_err());
        assert!(egress_rx.try_recv().is_err(), "no MsgRejectTx is sent");
    }

    /// A Byron `GenTx` is `[0, [tag, payload]]` with no tag-24 wrapper (golden `GenTx_Byron`):
    /// the server hands its raw value to the validator and answers its verdict
    /// (`MsgRejectTx`) instead of ending the session.
    #[tokio::test]
    async fn a_byron_gentx_without_tag24_reaches_the_validator() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let validator = RejectAllValidator;
        let handle = tokio::spawn(async move {
            LocalTxSubmissionServer::run(&mut channel, &validator, |_, _, _, _| Ok(())).await
        });
        // [0, [0, [0, [1, 2]]]]: MsgSubmitTx, GenTx = [era 0, [tag 0, payload]]
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u64(TAG_SUBMIT_TX).unwrap();
        enc.array(2).unwrap();
        enc.u16(0).unwrap();
        enc.array(2).unwrap();
        enc.u8(0).unwrap();
        enc.array(2).unwrap();
        enc.u8(1).unwrap();
        enc.u8(2).unwrap();
        ingress_tx.send(Bytes::from(buf)).await.unwrap();
        let (_, _, resp) = egress_rx.recv().await.unwrap();
        let mut dec = Decoder::new(&resp);
        dec.array().unwrap();
        assert_eq!(dec.u64().unwrap(), TAG_REJECT_TX);
        ingress_tx.send(Bytes::from(encode_done())).await.unwrap();
        let _ = handle.await;
    }
}
