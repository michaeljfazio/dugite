use std::time::Duration;

use dugite_primitives::hash::Hash32;
use dugite_primitives::leios::LeiosPoint;
use dugite_primitives::time::SlotNo;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::client::{ReplyHandler, Request};
use super::server::EndorserBlockSource;
use super::*;
use crate::error::ProtocolError;
use crate::mux::channel::MuxChannel;
use crate::protocol::leios::joined;

fn point(slot: u64) -> LeiosPoint {
    LeiosPoint {
        slot: SlotNo(slot),
        hash: Hash32::from_bytes([1; 32]),
    }
}

/// Has every endorser block before slot 1,000.
struct Store;

impl EndorserBlockSource for Store {
    async fn body(&self, point: LeiosPoint) -> Result<Vec<u8>, String> {
        if point.slot.0 >= 1_000 {
            return Err("no such endorser block".into());
        }
        Ok(vec![point.slot.0 as u8; 70_000])
    }

    async fn transactions(&self, _: LeiosPoint, asked: Bitmap) -> Result<Vec<Vec<u8>>, String> {
        Ok(asked.indices().map(|index| vec![index as u8; 3]).collect())
    }
}

#[derive(Debug, PartialEq)]
enum Reply {
    Body(LeiosPoint, usize),
    Transactions(LeiosPoint, Bitmap, usize),
}

struct Forward(mpsc::UnboundedSender<Reply>);

impl ReplyHandler for Forward {
    async fn body(&mut self, point: LeiosPoint, body: Vec<u8>) -> Result<(), ProtocolError> {
        self.0.send(Reply::Body(point, body.len())).unwrap();
        Ok(())
    }

    async fn transactions(
        &mut self,
        point: LeiosPoint,
        asked: Bitmap,
        transactions: Vec<Vec<u8>>,
    ) -> Result<(), ProtocolError> {
        let reply = Reply::Transactions(point, asked, transactions.len());
        self.0.send(reply).unwrap();
        Ok(())
    }
}

type Running = tokio::task::JoinHandle<Result<(), ProtocolError>>;

fn start(
    mut client: MuxChannel,
) -> (
    mpsc::Sender<Request>,
    mpsc::UnboundedReceiver<Reply>,
    CancellationToken,
    Running,
) {
    let (ask, mut requests) = mpsc::channel(1_000);
    let (seen, replies) = mpsc::unbounded_channel();
    let stop = CancellationToken::new();
    let stopped = stop.clone();
    let running = tokio::spawn(async move {
        client::run(&mut client, &mut requests, &mut Forward(seen), &stopped).await
    });
    (ask, replies, stop, running)
}

#[tokio::test]
async fn client_and_server_agree_until_the_client_is_done() {
    let (client, mut server) = joined();
    let (ask, mut replies, stop, client) = start(client);
    let server = tokio::spawn(async move { server::run(&mut server, &Store).await });
    let asked = Bitmap::new([5, 700]).unwrap();
    for slot in 0..200 {
        ask.send(Request::Body(point(slot))).await.unwrap();
        let request = Request::Transactions(point(slot), asked.clone());
        ask.send(request).await.unwrap();
    }
    for slot in 0..200 {
        assert_eq!(replies.recv().await, Some(Reply::Body(point(slot), 70_000)));
        let expected = Reply::Transactions(point(slot), asked.clone(), 2);
        assert_eq!(replies.recv().await, Some(expected));
    }
    stop.cancel();
    client.await.unwrap().unwrap();
    server.await.unwrap().unwrap();
}

/// No message says that the server does not have it.
#[tokio::test]
async fn the_server_ends_with_a_client_that_asks_for_what_is_not_there() {
    let (client, mut server) = joined();
    let (ask, _replies, _stop, _client) = start(client);
    ask.send(Request::Body(point(1_000))).await.unwrap();
    let error = server::run(&mut server, &Store).await.unwrap_err();
    assert!(
        matches!(error, ProtocolError::BoundsExceeded { .. }),
        "{error}"
    );
}

/// 150 requests are open at most, and once it is to stop the client takes what is owed, without
/// handing it on, before it is done.
#[tokio::test(start_paused = true)]
async fn at_most_150_requests_are_open() {
    let (client, mut server) = joined();
    let (ask, mut replies, stop, client) = start(client);
    for slot in 0..200 {
        ask.send(Request::Body(point(slot))).await.unwrap();
    }
    for _ in 0..150 {
        server.recv().await.unwrap();
    }
    let more = tokio::time::timeout(Duration::from_secs(1), server.recv()).await;
    assert!(more.is_err());
    let body = encode_message(&LeiosFetchMessage::Block(vec![0xa0]));
    server.send(body.clone()).await.unwrap();
    assert_eq!(replies.recv().await, Some(Reply::Body(point(0), 1)));
    server.recv().await.unwrap();
    stop.cancel();
    tokio::time::sleep(Duration::from_secs(1)).await;
    for _ in 0..150 {
        server.send(body.clone()).await.unwrap();
    }
    assert_eq!(server.recv().await.unwrap(), [0x81, 0]);
    client.await.unwrap().unwrap();
    assert_eq!(replies.recv().await, None);
}

/// Each reply has 60 s from when it is the next one, and a request in between does not give the
/// server more time.
#[tokio::test(start_paused = true)]
async fn a_server_that_does_not_answer_is_given_up_after_60_seconds() {
    let (client, mut server) = joined();
    let (ask, mut replies, _stop, client) = start(client);
    let began = Instant::now();
    ask.send(Request::Body(point(0))).await.unwrap();
    server.recv().await.unwrap();
    tokio::time::sleep(Duration::from_secs(50)).await;
    ask.send(Request::Body(point(1))).await.unwrap();
    let body = encode_message(&LeiosFetchMessage::Block(vec![0xa0]));
    server.send(body).await.unwrap();
    replies.recv().await.unwrap();
    tokio::time::sleep(Duration::from_secs(30)).await;
    ask.send(Request::Body(point(2))).await.unwrap();
    let error = client.await.unwrap().unwrap_err();
    assert!(
        matches!(error, ProtocolError::ExceededTimeLimit { .. }),
        "{error}"
    );
    assert_eq!(began.elapsed().as_secs(), 110);
}

/// A client that has nothing open waits without a limit, and the time starts with the request.
#[tokio::test(start_paused = true)]
async fn an_idle_client_waits_for_ever() {
    let (client, _server) = joined();
    let (ask, _replies, _stop, client) = start(client);
    tokio::time::sleep(Duration::from_secs(10_000)).await;
    assert!(!client.is_finished());
    let began = Instant::now();
    ask.send(Request::Body(point(0))).await.unwrap();
    client.await.unwrap().unwrap_err();
    assert_eq!(began.elapsed().as_secs(), 60);
}
