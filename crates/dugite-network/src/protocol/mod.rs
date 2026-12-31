//! Ouroboros mini-protocol implementations.
//!
//! Each mini-protocol runs over a [`MuxChannel`] and follows the Ouroboros
//! state machine model with typed agency (client vs server turns).
//!
//! ## Protocol ID constants
//! These match the Haskell `MiniProtocolNum` assignments from
//! `ouroboros-network/network-mux/src/Network/Mux/Types.hs`.

pub mod blockfetch;
pub mod chainsync;
pub mod keepalive;
mod leios;
pub mod leios_fetch;
pub mod leios_notify;

pub mod peersharing;
pub mod txsubmission;

pub mod local_chainsync;
pub mod local_tx_submission;

pub mod local_tx_monitor;

pub mod local_state_query;

// All protocol modules are now implemented.

/// `smallByteLimit` (65 535 bytes): the longest message of a state that carries only small
/// ones. All of ChainSync and KeepAlive, BlockFetch up to `MsgStartBatch`, and `StInit` and
/// `StIdle` of TxSubmission2 (ouroboros-network 2.1.1.0 `Protocol/Limits.hs`).
pub const SMALL_BYTE_LIMIT: usize = 0xffff;

/// `largeByteLimit` (2 500 000 bytes): the longest message of a state that carries blocks
/// (`BFStreaming`), tx ids or txs (`StTxIds`, `StTxs`). `Protocol/Limits.hs`, as above.
pub const LARGE_BYTE_LIMIT: usize = 2_500_000;

/// Receive the peer's next message, of at most `byte_limit` bytes.
///
/// Haskell runs every N2N mini-protocol with a byte limit for each state in which the peer
/// has the turn (`ProtocolSizeLimits`). Its driver counts the bytes of a message while they
/// come and throws `ExceededSizeLimit` once they exceed the limit, before the message is
/// complete (`runDecoderWithLimit`, ouroboros-network 2.1.1.0 `Driver/Limits.hs`); a message
/// of exactly the limit is accepted. The exception ends the connection, and so does the
/// `ProtocolError::BoundsExceeded` here, from a client as from a server.
pub(crate) async fn recv_in_state(
    channel: &mut crate::mux::channel::MuxChannel,
    protocol: &'static str,
    state: &'static str,
    byte_limit: usize,
) -> Result<Vec<u8>, crate::error::ProtocolError> {
    let received = channel.recv_at_most(byte_limit).await;
    received.map_err(|e| in_state(protocol, state, e))
}

/// Names the protocol and the state in which a message was too long or malformed.
pub(crate) fn in_state(
    protocol: &'static str,
    state: &'static str,
    error: crate::error::MuxError,
) -> crate::error::ProtocolError {
    match error {
        crate::error::MuxError::MessageTooLong { bytes, limit, .. } => {
            crate::error::ProtocolError::BoundsExceeded {
                protocol,
                reason: format!(
                    "a message in {state}, {bytes} bytes so far, exceeds the {limit}-byte \
                     protocol limit (ExceededSizeLimit)"
                ),
            }
        }
        crate::error::MuxError::MalformedMessage { reason, .. } => {
            crate::error::ProtocolError::CborDecode {
                protocol,
                reason: format!("a message in {state} is malformed: {reason}"),
            }
        }
        error => error.into(),
    }
}

/// As [`recv_in_state`], and the message has to be complete within `limit`.
///
/// Haskell runs every N2N responder with a time limit for each state in which
/// the peer has the turn (`runPeerWithLimits`, `ProtocolTimeLimits`); a state
/// that is `waitForever` there uses [`recv_in_state`].
pub(crate) async fn recv_within(
    channel: &mut crate::mux::channel::MuxChannel,
    protocol: &'static str,
    state: &'static str,
    byte_limit: usize,
    limit: std::time::Duration,
) -> Result<Vec<u8>, crate::error::ProtocolError> {
    let received = recv_in_state(channel, protocol, state, byte_limit);
    match tokio::time::timeout(limit, received).await {
        Ok(message) => message,
        Err(_) => Err(crate::error::ProtocolError::ExceededTimeLimit {
            protocol,
            state,
            limit,
        }),
    }
}

// ─── Shared HFC helpers ───

/// CBOR tag number for embedded CBOR (RFC 7049 §2.4.4.1 / RFC 8949 §3.4.5.1).
pub(crate) const CBOR_TAG_EMBEDDED: u64 = 24;

/// Convert a on-disk/ImmutableDB block storage era tag to the HFC NS index used
/// in the N2N wire format.
///
/// | Era      | Storage tag (legacy) | HFC NS index |
/// |----------|----------------------|--------------|
/// | Byron    | 0 or 1               | 0            |
/// | Shelley  | 2                    | 1            |
/// | Allegra  | 3                    | 2            |
/// | Mary     | 4                    | 3            |
/// | Alonzo   | 5                    | 4            |
/// | Babbage  | 6                    | 5            |
/// | Conway   | 7                    | 6            |
/// | Dijkstra | 8                    | 7            |
pub(crate) fn storage_era_tag_to_hfc_index(storage_era_tag: u64) -> Result<u8, String> {
    match storage_era_tag {
        // Byron: cardano-node uses both 0 and 1 depending on context; both map to HFC index 0.
        0 | 1 => Ok(0),
        2 => Ok(1), // Shelley
        3 => Ok(2), // Allegra
        4 => Ok(3), // Mary
        5 => Ok(4), // Alonzo
        6 => Ok(5), // Babbage
        7 => Ok(6), // Conway
        8 => Ok(7), // Dijkstra (protocol version 12+, preview testnet activated 2026-05-07)
        other => Err(format!(
            "unknown storage era tag {other}: cannot convert to HFC index"
        )),
    }
}

// ─── N2N Protocol IDs ───

/// Handshake protocol (both N2N and N2C, always protocol 0).
pub const PROTOCOL_HANDSHAKE: u16 = 0;
// Protocol ID 1 is reserved (unused, silently discarded by ingress).

/// N2N ChainSync — header-only chain synchronization.
pub const PROTOCOL_N2N_CHAINSYNC: u16 = 2;
/// N2N BlockFetch — download full blocks by range.
pub const PROTOCOL_N2N_BLOCKFETCH: u16 = 3;
/// N2N TxSubmission2 — pull-based transaction exchange.
pub const PROTOCOL_N2N_TXSUBMISSION: u16 = 4;
/// N2N KeepAlive — periodic ping/pong with RTT measurement.
pub const PROTOCOL_N2N_KEEPALIVE: u16 = 8;
/// N2N PeerSharing — peer address exchange.
pub const PROTOCOL_N2N_PEERSHARING: u16 = 10;
/// N2N LeiosNotify, from NodeToNodeV_16 — announcements, offers and votes of endorser blocks.
pub const PROTOCOL_N2N_LEIOSNOTIFY: u16 = 18;
/// N2N LeiosFetch, from NodeToNodeV_16 — endorser blocks and their transactions.
pub const PROTOCOL_N2N_LEIOSFETCH: u16 = 19;

// ─── N2C Protocol IDs ───

/// N2C LocalChainSync — full-block chain synchronization.
pub const PROTOCOL_N2C_CHAINSYNC: u16 = 5;
/// N2C LocalTxSubmission — submit transactions for validation.
pub const PROTOCOL_N2C_TXSUBMISSION: u16 = 6;
/// N2C LocalStateQuery — query ledger state.
pub const PROTOCOL_N2C_STATEQUERY: u16 = 7;
/// N2C LocalTxMonitor — monitor mempool state.
pub const PROTOCOL_N2C_TXMONITOR: u16 = 9;

#[cfg(test)]
mod byte_limit_tests {
    use super::*;
    use crate::error::{BlockLookupError, ProtocolError};
    use crate::mux::channel::MuxChannel;
    use crate::{BlockProvider, Direction, ServedBlock, TipInfo};
    use bytes::Bytes;
    use std::time::Duration;
    use tokio::sync::{broadcast, mpsc};
    use tokio_util::sync::CancellationToken;

    struct NoBlocks;

    impl BlockProvider for NoBlocks {
        fn get_block(&self, _hash: &[u8; 32]) -> Option<Vec<u8>> {
            None
        }
        fn has_block(&self, _hash: &[u8; 32]) -> bool {
            false
        }
        fn get_tip(&self) -> TipInfo {
            TipInfo {
                slot: 0,
                hash: [0; 32],
                block_number: 0,
            }
        }
        fn get_next_block_after_slot(
            &self,
            _after_slot: u64,
        ) -> Result<Option<ServedBlock>, BlockLookupError> {
            Ok(None)
        }
    }

    struct NoLeios;

    impl leios_notify::client::NotificationHandler for NoLeios {
        async fn may_ask(&self) {}

        async fn notified(&mut self, _: leios_notify::Notification) -> Result<(), ProtocolError> {
            Ok(())
        }
    }

    impl leios_notify::server::NotificationSource for NoLeios {
        async fn next(&mut self) -> leios_notify::Notification {
            std::future::pending().await
        }
    }

    impl leios_fetch::client::ReplyHandler for NoLeios {
        async fn body(
            &mut self,
            _: dugite_primitives::leios::LeiosPoint,
            _: Vec<u8>,
        ) -> Result<(), ProtocolError> {
            Ok(())
        }

        async fn transactions(
            &mut self,
            _: dugite_primitives::leios::LeiosPoint,
            _: leios_fetch::Bitmap,
            _: Vec<Vec<u8>>,
        ) -> Result<(), ProtocolError> {
            Ok(())
        }
    }

    impl leios_fetch::server::EndorserBlockSource for NoLeios {
        async fn body(&self, _: dugite_primitives::leios::LeiosPoint) -> Result<Vec<u8>, String> {
            Err(String::new())
        }

        async fn transactions(
            &self,
            _: dugite_primitives::leios::LeiosPoint,
            _: leios_fetch::Bitmap,
        ) -> Result<Vec<Vec<u8>>, String> {
            Err(String::new())
        }
    }

    /// The protocol waits for the rest of a message while `limit` bytes of it have come, and
    /// fails with the next one. It fails with the first byte that makes a message malformed.
    async fn refuses_more_than(
        limit: usize,
        state: &str,
        before: &[Vec<u8>],
        run: impl AsyncFn(&mut MuxChannel) -> ProtocolError,
    ) {
        // A byte string of 4 GiB.
        let mut message = vec![0x5a, 0xff, 0xff, 0xff, 0xff];
        message.resize(limit, 0);
        match fails_with(state, before, message, 0x00, &run).await {
            ProtocolError::BoundsExceeded { reason, .. } => assert!(
                reason.contains(state) && reason.contains(&format!("the {limit}-byte")),
                "{state} at {limit}: {reason}"
            ),
            other => panic!("{state} at {limit}: {other:?}"),
        }
        // `[0, ` and a head that CBOR reserves.
        match fails_with(state, before, vec![0x82, 0x00], 0x1c, &run).await {
            ProtocolError::CborDecode { reason, .. } => assert!(
                reason.contains(state) && reason.contains("malformed"),
                "{state}: {reason}"
            ),
            other => panic!("{state}, malformed: {other:?}"),
        }
    }

    /// Sends `before` and then `message`, for the rest of which the protocol has to wait, and
    /// returns the error it ends with once `last` has come.
    async fn fails_with(
        state: &str,
        before: &[Vec<u8>],
        message: Vec<u8>,
        last: u8,
        run: &impl AsyncFn(&mut MuxChannel) -> ProtocolError,
    ) -> ProtocolError {
        // What the protocol sends is taken, as the egress task takes it. Left unread, the queue
        // fills and a protocol that sends more than it holds before it reads never gets to
        // read: the pipelined ChainSync client sends its 300 requests first. It then waits in
        // `send`, which the first check below takes for waiting for the rest of the message.
        let (egress_tx, mut egress_rx) = mpsc::channel(64);
        let sent = tokio::spawn(async move { while egress_rx.recv().await.is_some() {} });
        let (ingress_tx, ingress_rx) = mpsc::channel(64);
        let mut channel = MuxChannel::new(
            2,
            Direction::ResponderDir,
            egress_tx,
            ingress_rx,
            // Only for what is not read yet: a message may be longer.
            100,
            Default::default(),
        );
        for message in before {
            ingress_tx.try_send(Bytes::from(message.clone())).unwrap();
        }
        ingress_tx.try_send(Bytes::from(message)).unwrap();

        let mut running = std::pin::pin!(run(&mut channel));
        let waiting = tokio::time::timeout(Duration::from_millis(100), &mut running).await;
        assert!(waiting.is_err(), "{state}: {waiting:?}");
        ingress_tx.try_send(Bytes::from(vec![last])).unwrap();
        let error = tokio::time::timeout(Duration::from_secs(5), running).await;
        sent.abort();
        error.expect("refused at once")
    }

    /// The limits of the servers, `byteLimits*` of ouroboros-network 2.1.1.0.
    #[tokio::test]
    async fn servers_refuse_a_message_too_long_for_its_state() {
        refuses_more_than(65_535, "StIdle", &[], async |channel| {
            let (_blocks, blocks) = broadcast::channel(1);
            let (_rollbacks, rollbacks) = broadcast::channel(1);
            let mut server = chainsync::server::ChainSyncServer::new();
            let run = server.run(channel, &NoBlocks, blocks, rollbacks);
            run.await.unwrap_err()
        })
        .await;
        refuses_more_than(65_535, "BFIdle", &[], async |channel| {
            let run = blockfetch::server::BlockFetchServer::run(channel, &NoBlocks);
            run.await.unwrap_err()
        })
        .await;
        refuses_more_than(65_535, "StClient", &[], async |channel| {
            let run = keepalive::server::KeepAliveServer::run(channel);
            run.await.unwrap_err()
        })
        .await;
        refuses_more_than(5_752, "StIdle", &[], async |channel| {
            let run =
                peersharing::server::PeerSharingServer::run(channel, |_| async { Vec::new() });
            run.await.unwrap_err()
        })
        .await;
        refuses_more_than(65_535, "StIdle", &[], async |channel| {
            let mut none = NoLeios;
            leios_notify::server::run(channel, &mut none)
                .await
                .unwrap_err()
        })
        .await;
        refuses_more_than(65_535, "StIdle", &[], async |channel| {
            let run = leios_fetch::server::run(channel, &NoLeios);
            run.await.unwrap_err()
        })
        .await;
        let init = txsubmission::encode_message(&txsubmission::TxSubmissionMessage::MsgInit);
        for (limit, state, before) in [
            (65_535, "StInit", vec![]),
            (2_500_000, "StTxIds", vec![init]),
        ] {
            refuses_more_than(limit, state, &before, async |channel| {
                let run = txsubmission::server::TxSubmissionServer::run(
                    channel,
                    |_| false,
                    |_, _| Ok([0; 32]),
                    |_, _, _| async { txsubmission::TxAdmission::Accepted },
                );
                run.await.unwrap_err()
            })
            .await;
        }
    }

    /// The limits of the clients.
    #[tokio::test]
    async fn clients_refuse_a_message_too_long_for_its_state() {
        refuses_more_than(65_535, "StIntersect", &[], async |channel| {
            let cancel = CancellationToken::new();
            let mut client = chainsync::client::PipelinedChainSyncClient::new(cancel);
            let find = client.find_intersection(channel, vec![crate::codec::Point::Origin]);
            find.await.unwrap_err()
        })
        .await;
        refuses_more_than(65_535, "StNext", &[], async |channel| {
            let cancel = CancellationToken::new();
            let mut client = chainsync::client::PipelinedChainSyncClient::new(cancel);
            client.run(channel, |_| Ok(())).await.unwrap_err()
        })
        .await;
        let start = blockfetch::encode_message(&blockfetch::BlockFetchMessage::MsgStartBatch);
        for (limit, state, before) in [
            (65_535, "BFBusy", vec![]),
            (2_500_000, "BFStreaming", vec![start]),
        ] {
            refuses_more_than(limit, state, &before, async |channel| {
                let run = blockfetch::client::BlockFetchClient::recv_batch(channel, |_| Ok(()));
                run.await.unwrap_err()
            })
            .await;
        }
        refuses_more_than(65_535, "StServer", &[], async |channel| {
            let client = keepalive::client::KeepAliveClient::new(
                Duration::from_millis(1),
                CancellationToken::new(),
            );
            client.run(channel).await.unwrap_err()
        })
        .await;
        refuses_more_than(1_536, "StBusy", &[], async |channel| {
            let (mut none, stop) = (NoLeios, CancellationToken::new());
            let run = leios_notify::client::run(channel, &mut none, &stop);
            run.await.unwrap_err()
        })
        .await;
        let point = dugite_primitives::leios::LeiosPoint {
            slot: dugite_primitives::time::SlotNo(1),
            hash: dugite_primitives::hash::Hash32::ZERO,
        };
        let some = leios_fetch::Bitmap::new([0]).unwrap();
        for (limit, state, request) in [
            (
                600_010,
                "StBlock",
                leios_fetch::client::Request::Body(point),
            ),
            (
                550_000,
                "StBlockTxs",
                leios_fetch::client::Request::Transactions(point, some),
            ),
        ] {
            refuses_more_than(limit, state, &[], async |channel| {
                let (ask, mut requests) = mpsc::channel(1);
                ask.send(request.clone()).await.unwrap();
                let (mut none, stop) = (NoLeios, CancellationToken::new());
                let run = leios_fetch::client::run(channel, &mut requests, &mut none, &stop);
                run.await.unwrap_err()
            })
            .await;
        }
        refuses_more_than(5_752, "StBusy", &[], async |channel| {
            let ask = peersharing::client::PeerSharingClient::request_peers(channel, 8);
            ask.await.unwrap_err()
        })
        .await;
    }
}
