//! KeepAlive client — periodic ping with RTT measurement.
//!
//! Sends `MsgKeepAlive(cookie)` at a configurable interval, receives
//! `MsgKeepAliveResponse(cookie)`, verifies cookie match, and measures
//! round-trip time. On cancellation, sends `MsgDone` for graceful shutdown.

use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

use crate::error::ProtocolError;
use crate::mux::channel::MuxChannel;
use crate::protocol::{recv_in_state, SMALL_BYTE_LIMIT};

use super::{decode_message, encode_message, KeepAliveMessage};

/// Default keepalive ping interval.
///
/// Must be well under the 30-second `SDU_READ_TIMEOUT` to ensure pings (and
/// their pong responses) keep the bearer alive on both sides of the connection
/// when the node is at tip and no ChainSync/BlockFetch data is flowing.
/// cardano-node: `KeepAliveInterval 10` (ouroboros-consensus 5.5.0.0
/// `Consensus/Network/NodeToNode.hs`).
pub const DEFAULT_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);

/// How long the peer may take to answer a ping: `timeLimitsKeepAlive`'s
/// `SingServer = Just 60` (ouroboros-network 2.1.1.0
/// `Protocol/KeepAlive/Codec.hs` L108-116). The first ping that is not answered
/// in time ends the connection.
const SERVER_TIME_LIMIT: Duration = Duration::from_secs(60);

/// KeepAlive client that periodically pings the remote peer.
pub struct KeepAliveClient {
    /// Interval between pings.
    interval: Duration,
    /// Cancellation token for graceful shutdown.
    cancel: CancellationToken,
    /// See [`Self::ended_by`].
    end: CancellationToken,
    /// Optional sender for reporting each RTT measurement (in milliseconds).
    /// Fires on every successful pong so the caller can track current peer latency.
    rtt_tx: Option<tokio::sync::mpsc::Sender<f64>>,
}

impl KeepAliveClient {
    /// Create a new KeepAlive client with the given ping interval.
    pub fn new(interval: Duration, cancel: CancellationToken) -> Self {
        Self {
            interval,
            cancel,
            end: CancellationToken::new(),
            rtt_tx: None,
        }
    }

    /// `end` ends the client as `Terminate` does in `keepAliveClient` (ouroboros-network
    /// 2.1.1.0 `KeepAlive.hs` L61-103): with `MsgDone` when it is the client's turn, so
    /// after the answer to a ping under way. The connection can then be used for another
    /// run. The other token is for a connection that is closed: it waits for nothing.
    pub fn ended_by(mut self, end: CancellationToken) -> Self {
        self.end = end;
        self
    }

    /// Attach an RTT reporting channel. Each successful pong will send the
    /// round-trip time in milliseconds on this channel (non-blocking).
    pub fn with_rtt_sender(mut self, tx: tokio::sync::mpsc::Sender<f64>) -> Self {
        self.rtt_tx = Some(tx);
        self
    }

    /// Run the keepalive loop. Returns the last measured RTT on clean shutdown.
    ///
    /// Sends `MsgKeepAlive(cookie)`, waits for `MsgKeepAliveResponse(cookie)`,
    /// verifies the cookie matches, measures RTT, then sleeps for `interval`.
    /// On cancellation, sends `MsgDone` and returns.
    pub async fn run(&self, channel: &mut MuxChannel) -> Result<Option<Duration>, ProtocolError> {
        let mut last_rtt: Option<Duration> = None;

        tracing::info!(
            protocol_id = channel.protocol_id(),
            direction = ?channel.direction(),
            "keepalive client: started"
        );

        loop {
            // Check for cancellation before sending
            if self.cancel.is_cancelled() || self.end.is_cancelled() {
                // Send MsgDone for graceful shutdown
                let msg = encode_message(&KeepAliveMessage::MsgDone);
                channel.send(msg).await.map_err(ProtocolError::from)?;
                return Ok(last_rtt);
            }

            // A cookie drawn anew for each ping, as `keepAliveClient` does.
            let cookie: u16 = rand::random();
            let start = Instant::now();
            let ping = encode_message(&KeepAliveMessage::MsgKeepAlive(cookie));
            channel.send(ping).await.map_err(ProtocolError::from)?;

            // Wait for response, cancellation, or timeout. An answer that has come
            // is taken, however late we look.
            tokio::select! {
                biased;
                result = recv_in_state(channel, "KeepAlive", "StServer", SMALL_BYTE_LIMIT) => {
                    let response_bytes = result?;
                    let response = decode_message(&response_bytes).map_err(|e| {
                        ProtocolError::CborDecode {
                            protocol: "KeepAlive",
                            reason: e,
                        }
                    })?;

                    match response {
                        KeepAliveMessage::MsgKeepAliveResponse(response_cookie) => {
                            if response_cookie != cookie {
                                return Err(ProtocolError::InvalidMessage {
                                    protocol: "KeepAlive",
                                    tag: 1,
                                    reason: format!(
                                        "cookie mismatch: sent {cookie}, received {response_cookie}"
                                    ),
                                });
                            }
                            let elapsed = start.elapsed();
                            last_rtt = Some(elapsed);
                            let rtt_ms = elapsed.as_secs_f64() * 1000.0;
                            tracing::debug!(
                                cookie,
                                rtt_ms = rtt_ms as u64,
                                "keepalive: pong received"
                            );
                            // Report RTT to the caller for live latency tracking.
                            if let Some(ref tx) = self.rtt_tx {
                                let _ = tx.try_send(rtt_ms);
                            }
                        }
                        other => {
                            return Err(ProtocolError::StateViolation {
                                protocol: "KeepAlive",
                                expected: "MsgKeepAliveResponse".to_string(),
                                actual: format!("{other:?}"),
                            });
                        }
                    }
                }
                _ = self.cancel.cancelled() => {
                    // Cancelled while waiting for response — send MsgDone
                    let msg = encode_message(&KeepAliveMessage::MsgDone);
                    let _ = channel.send(msg).await;
                    return Ok(last_rtt);
                }
                _ = tokio::time::sleep(SERVER_TIME_LIMIT) => {
                    return Err(ProtocolError::ExceededTimeLimit {
                        protocol: "KeepAlive",
                        state: "StServer",
                        limit: SERVER_TIME_LIMIT,
                    });
                }
            }

            // Sleep for the interval, or exit if cancelled
            tokio::select! {
                _ = tokio::time::sleep(self.interval) => {}
                _ = self.cancel.cancelled() => {
                    let msg = encode_message(&KeepAliveMessage::MsgDone);
                    let _ = channel.send(msg).await;
                    return Ok(last_rtt);
                }
                // `MsgDone` is sent above.
                _ = self.end.cancelled() => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use tokio::sync::mpsc;

    /// Create a test MuxChannel with controlled ingress/egress.
    fn make_test_channel() -> (
        MuxChannel,
        mpsc::Receiver<(u16, crate::mux::Direction, Bytes)>,
        mpsc::Sender<Bytes>,
    ) {
        let (egress_tx, egress_rx) = mpsc::channel(32);
        let (ingress_tx, ingress_rx) = mpsc::channel(32);
        let channel = MuxChannel::new(
            8, // KeepAlive protocol ID
            crate::mux::Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            65536,
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        (channel, egress_rx, ingress_tx)
    }

    #[tokio::test]
    async fn ping_pong_with_matching_cookie() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let cancel = CancellationToken::new();
        let client = KeepAliveClient::new(Duration::from_millis(10), cancel.clone());

        // Spawn the client
        let cancel_clone = cancel.clone();
        let handle = tokio::spawn(async move { client.run(&mut channel).await });

        // The cookie is random, so it is read from the first ping.
        let (_, _, ping_bytes) = egress_rx.recv().await.unwrap();
        let ping = decode_message(&ping_bytes).unwrap();
        let initial_cookie = match ping {
            KeepAliveMessage::MsgKeepAlive(c) => c,
            other => panic!("expected MsgKeepAlive, got {other:?}"),
        };

        // Send matching pong via ingress using the actual initial cookie
        let pong = encode_message(&KeepAliveMessage::MsgKeepAliveResponse(initial_cookie));
        ingress_tx.send(Bytes::from(pong)).await.unwrap();

        // Wait a bit then cancel
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel_clone.cancel();

        let result = handle.await.unwrap();
        assert!(result.is_ok());
        // Should have measured an RTT
        assert!(result.unwrap().is_some());
    }

    #[tokio::test]
    async fn cancelled_before_first_ping() {
        let (mut channel, _egress_rx, _ingress_tx) = make_test_channel();
        let cancel = CancellationToken::new();
        cancel.cancel(); // Cancel immediately

        let client = KeepAliveClient::new(Duration::from_secs(30), cancel);
        let result = client.run(&mut channel).await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), None); // No RTT measured
    }

    /// The next message of the client, and the cookie if it is a ping.
    async fn ping(egress: &mut mpsc::Receiver<(u16, crate::mux::Direction, Bytes)>) -> u16 {
        let (_, _, bytes) = egress.recv().await.expect("the client runs");
        match decode_message(&bytes).unwrap() {
            KeepAliveMessage::MsgKeepAlive(cookie) => cookie,
            other => panic!("expected MsgKeepAlive, got {other:?}"),
        }
    }

    /// `StServer` has 60 s (`timeLimitsKeepAlive`): one ping without an answer ends
    /// the connection then, and no second one is sent.
    #[tokio::test(start_paused = true)]
    async fn a_silent_peer_is_given_60_seconds() {
        let (mut channel, mut egress_rx, _ingress_tx) = make_test_channel();
        let client = KeepAliveClient::new(DEFAULT_KEEPALIVE_INTERVAL, CancellationToken::new());
        let client = tokio::spawn(async move { client.run(&mut channel).await });
        ping(&mut egress_rx).await;
        let asked = tokio::time::Instant::now();
        let error = tokio::time::timeout(Duration::from_secs(600), client)
            .await
            .expect("the client gives up")
            .unwrap()
            .unwrap_err();
        assert_eq!(asked.elapsed().as_secs(), 60, "{error}");
        assert!(egress_rx.recv().await.is_none(), "one ping only");
        assert!(
            matches!(
                error,
                ProtocolError::ExceededTimeLimit {
                    protocol: "KeepAlive",
                    state: "StServer",
                    limit,
                } if limit == Duration::from_secs(60)
            ),
            "{error}"
        );
    }

    /// An answer in the 60th second is in time, every ping has 60 s of its own, and
    /// the next one follows 10 s after an answer.
    #[tokio::test(start_paused = true)]
    async fn a_slow_peer_is_kept() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let cancel = CancellationToken::new();
        let client = KeepAliveClient::new(DEFAULT_KEEPALIVE_INTERVAL, cancel.clone());
        let client = tokio::spawn(async move { client.run(&mut channel).await });
        let mut cookies = vec![ping(&mut egress_rx).await];
        for _ in 0..4 {
            tokio::time::sleep(Duration::from_millis(59_900)).await;
            let answer = KeepAliveMessage::MsgKeepAliveResponse(cookies[cookies.len() - 1]);
            ingress_tx
                .send(Bytes::from(encode_message(&answer)))
                .await
                .unwrap();
            let answered = tokio::time::Instant::now();
            cookies.push(ping(&mut egress_rx).await);
            assert_eq!(answered.elapsed().as_secs(), 10);
        }
        // Drawn anew for each ping (`Ouroboros.Network.KeepAlive`), not counted up.
        let counted_up = cookies.windows(2).all(|c| c[1] == c[0].wrapping_add(1));
        assert!(!counted_up, "{cookies:?}");
        cancel.cancel();
        assert!(client.await.unwrap().is_ok());
    }

    /// Asked to end while a ping is under way, the client takes the answer first: a
    /// `MsgDone` in the server's turn is a protocol error, and the answer would be left
    /// for the next run, with a cookie that this one did not send.
    #[tokio::test(start_paused = true)]
    async fn a_client_asked_to_end_waits_for_the_answer_under_way() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let end = CancellationToken::new();
        let client = KeepAliveClient::new(DEFAULT_KEEPALIVE_INTERVAL, CancellationToken::new())
            .ended_by(end.clone());
        let client = tokio::spawn(async move {
            let result = client.run(&mut channel).await;
            (result, channel.has_unread())
        });
        let cookie = ping(&mut egress_rx).await;
        end.cancel();
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert!(egress_rx.try_recv().is_err(), "it is the server's turn");
        assert!(!client.is_finished());

        let answer = encode_message(&KeepAliveMessage::MsgKeepAliveResponse(cookie));
        ingress_tx.send(Bytes::from(answer)).await.unwrap();
        let (_, _, last) = egress_rx.recv().await.unwrap();
        assert_eq!(decode_message(&last).unwrap(), KeepAliveMessage::MsgDone);
        let (result, unread) = client.await.unwrap();
        assert!(result.unwrap().is_some());
        assert!(!unread, "nothing is left for the next run");
    }

    /// Between two pings it is the client's turn.
    #[tokio::test(start_paused = true)]
    async fn a_client_asked_to_end_between_two_pings_ends_at_once() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let end = CancellationToken::new();
        let client = KeepAliveClient::new(DEFAULT_KEEPALIVE_INTERVAL, CancellationToken::new())
            .ended_by(end.clone());
        let client = tokio::spawn(async move { client.run(&mut channel).await });
        let cookie = ping(&mut egress_rx).await;
        let answer = encode_message(&KeepAliveMessage::MsgKeepAliveResponse(cookie));
        ingress_tx.send(Bytes::from(answer)).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let asked = tokio::time::Instant::now();
        end.cancel();
        let (_, _, last) = egress_rx.recv().await.unwrap();
        assert_eq!(decode_message(&last).unwrap(), KeepAliveMessage::MsgDone);
        assert!(client.await.unwrap().is_ok());
        assert_eq!(asked.elapsed(), Duration::ZERO);
    }
}
