use std::time::Duration;

use dugite_primitives::hash::Hash32;
use dugite_primitives::leios::LeiosPoint;
use dugite_primitives::time::SlotNo;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use super::client::NotificationHandler;
use super::server::NotificationSource;
use super::*;
use crate::error::ProtocolError;
use crate::mux::channel::MuxChannel;
use crate::protocol::leios::joined;

struct Queue(mpsc::UnboundedReceiver<Notification>);

impl NotificationSource for Queue {
    async fn next(&mut self) -> Notification {
        match self.0.recv().await {
            Some(notification) => notification,
            None => std::future::pending().await,
        }
    }
}

struct Forward(mpsc::UnboundedSender<Notification>);

impl NotificationHandler for Forward {
    async fn may_ask(&self) {}

    async fn notified(&mut self, notification: Notification) -> Result<(), ProtocolError> {
        self.0.send(notification).unwrap();
        Ok(())
    }
}

fn offer(slot: u64) -> Notification {
    Notification::Transactions(LeiosPoint {
        slot: SlotNo(slot),
        hash: Hash32::from_bytes([1; 32]),
    })
}

/// More notifications than requests can be open arrive in order, and both sides end cleanly.
#[tokio::test]
async fn client_and_server_agree_until_the_client_quits() {
    let (mut client, mut server) = joined();
    let (log, source) = mpsc::unbounded_channel();
    let (seen, mut arrived) = mpsc::unbounded_channel();
    let stop = CancellationToken::new();
    let stopped = stop.clone();
    let client =
        tokio::spawn(async move { client::run(&mut client, &mut Forward(seen), &stopped).await });
    let server = tokio::spawn(async move { server::run(&mut server, &mut Queue(source)).await });
    for slot in 0..2_500 {
        log.send(offer(slot)).unwrap();
    }
    for slot in 0..2_500 {
        assert_eq!(arrived.recv().await, Some(offer(slot)));
    }
    stop.cancel();
    client.await.unwrap().unwrap();
    server.await.unwrap().unwrap();
}

/// Asks only while the gate is open.
struct Gated(mpsc::UnboundedSender<Notification>, watch::Receiver<bool>);

impl NotificationHandler for Gated {
    async fn may_ask(&self) {
        let _ = self.1.clone().wait_for(|open| *open).await;
    }

    async fn notified(&mut self, notification: Notification) -> Result<(), ProtocolError> {
        self.0.send(notification).unwrap();
        Ok(())
    }
}

/// How many requests come within a second.
async fn requests(server: &mut MuxChannel) -> usize {
    let mut requests = 0;
    let second = Duration::from_secs(1);
    while let Ok(request) = tokio::time::timeout(second, server.recv()).await {
        assert_eq!(request.unwrap(), [0x81, 3]);
        requests += 1;
    }
    requests
}

/// Our chain can fall behind at any time, and what comes for the open requests is still taken.
#[tokio::test(start_paused = true)]
async fn nothing_is_asked_for_while_the_client_may_not_ask() {
    let (mut client, mut server) = joined();
    let (seen, mut arrived) = mpsc::unbounded_channel();
    let (gate, open) = watch::channel(false);
    let stop = CancellationToken::new();
    let stopped = stop.clone();
    let mut handler = Gated(seen, open);
    let client =
        tokio::spawn(async move { client::run(&mut client, &mut handler, &stopped).await });
    assert_eq!(requests(&mut server).await, 0);
    gate.send_replace(true);
    assert_eq!(requests(&mut server).await, MAX_OPEN_REQUESTS);
    gate.send_replace(false);
    for slot in 0..3 {
        let offer = encode_message(&LeiosNotifyMessage::Notify(offer(slot)));
        // One comes in two parts.
        let (one, two) = offer.split_at(9);
        server.send(one.to_vec()).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        server.send(two.to_vec()).await.unwrap();
        assert!(arrived.recv().await.is_some());
    }
    assert_eq!(requests(&mut server).await, 0);
    gate.send_replace(true);
    assert_eq!(requests(&mut server).await, 3);
    stop.cancel();
    assert_eq!(server.recv().await.unwrap(), [0x81, 1]);
    server
        .send([0x81, 2].repeat(MAX_OPEN_REQUESTS))
        .await
        .unwrap();
    server.send(vec![0x81, 0]).await.unwrap();
    client.await.unwrap().unwrap();
}

/// It waits to ask, and the connection ends.
#[tokio::test]
async fn a_client_that_may_not_ask_ends_with_the_connection() {
    let ((out, wire), (_from_server, inn)) = (mpsc::channel(8), mpsc::channel(8));
    let direction = crate::Direction::InitiatorDir;
    let mut client = MuxChannel::new(0, direction, out, inn, 1 << 20, Default::default());
    let (seen, _arrived) = mpsc::unbounded_channel();
    let (_gate, open) = watch::channel(false);
    let mut handler = Gated(seen, open);
    drop(wire);
    let stop = CancellationToken::new();
    let ended = client::run(&mut client, &mut handler, &stop);
    let ended = tokio::time::timeout(Duration::from_secs(5), ended).await;
    assert!(ended.expect("it ends").is_err());
}

/// A client that is stopped before it has begun only quits.
#[tokio::test]
async fn a_client_that_never_began_only_quits() {
    let (mut client, mut server) = joined();
    let stop = CancellationToken::new();
    stop.cancel();
    let (seen, _arrived) = mpsc::unbounded_channel();
    let client =
        tokio::spawn(async move { client::run(&mut client, &mut Forward(seen), &stop).await });
    assert_eq!(server.recv().await.unwrap(), [0x81, 1]);
    server.send(vec![0x81, 0]).await.unwrap();
    client.await.unwrap().unwrap();
}

/// 1,000 requests may be open and not one more.
#[tokio::test]
async fn the_server_ends_with_a_client_that_asks_too_much() {
    let (client, mut server) = joined();
    let (_log, source) = mpsc::unbounded_channel();
    client.send([0x81, 3].repeat(1_000)).await.unwrap();
    let mut source = Queue(source);
    let mut running = std::pin::pin!(server::run(&mut server, &mut source));
    let waiting = tokio::time::timeout(Duration::from_millis(200), &mut running).await;
    assert!(waiting.is_err(), "{waiting:?}");
    client.send(vec![0x81, 3]).await.unwrap();
    let error = running.await.unwrap_err();
    assert!(
        matches!(error, ProtocolError::BoundsExceeded { .. }),
        "{error}"
    );
}

/// MsgCanceled comes only after MsgQuit.
#[tokio::test]
async fn the_client_ends_with_a_server_that_cancels_unasked() {
    let (mut client, server) = joined();
    let (seen, _arrived) = mpsc::unbounded_channel();
    server.send(vec![0x81, 2]).await.unwrap();
    let stop = CancellationToken::new();
    let error = client::run(&mut client, &mut Forward(seen), &stop).await;
    let error = error.unwrap_err();
    assert!(
        matches!(error, ProtocolError::StateViolation { .. }),
        "{error}"
    );
}

/// A server that does not say MsgDone is given up after 60 s. Before that, replies to the open
/// requests are awaited without a limit.
#[tokio::test(start_paused = true)]
async fn the_client_waits_60_seconds_for_the_end() {
    let (mut client, server) = joined();
    let (seen, _arrived) = mpsc::unbounded_channel();
    let stop = CancellationToken::new();
    let stopped = stop.clone();
    let client =
        tokio::spawn(async move { client::run(&mut client, &mut Forward(seen), &stopped).await });
    tokio::time::sleep(Duration::from_secs(1)).await;
    stop.cancel();
    tokio::time::sleep(Duration::from_secs(10_000)).await;
    assert!(!client.is_finished());
    let began = tokio::time::Instant::now();
    server
        .send([0x81, 2].repeat(MAX_OPEN_REQUESTS))
        .await
        .unwrap();
    let error = client.await.unwrap().unwrap_err();
    assert!(
        matches!(error, ProtocolError::ExceededTimeLimit { .. }),
        "{error}"
    );
    assert_eq!(began.elapsed().as_secs(), 60);
}
