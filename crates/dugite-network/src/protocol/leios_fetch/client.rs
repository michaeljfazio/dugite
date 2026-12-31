//! The client of LeiosFetch: sends the requests that it is given and hands each reply to a
//! [`ReplyHandler`]. What to ask of which peer is decided by the caller.

use std::collections::VecDeque;
use std::future::Future;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use dugite_primitives::leios::LeiosPoint;

use super::{
    decode_message, encode_message, Bitmap, LeiosFetchMessage, LeiosFetchState, BLOCK_BYTE_LIMIT,
    MAX_OPEN_REQUESTS, TRANSACTIONS_BYTE_LIMIT,
};
use crate::error::ProtocolError;
use crate::mux::channel::MuxChannel;
use crate::protocol::recv_in_state;

const PROTOCOL: &str = "LeiosFetch";

/// `longWait`, for each reply from when it is the next one.
pub const REPLY_TIME_LIMIT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Body(LeiosPoint),
    Transactions(LeiosPoint, Bitmap),
}

impl Request {
    /// The state in which the reply is awaited, its name and its longest message.
    fn awaited(&self) -> (LeiosFetchState, &'static str, usize) {
        match self {
            Self::Body(_) => (LeiosFetchState::Block, "StBlock", BLOCK_BYTE_LIMIT),
            Self::Transactions(..) => (
                LeiosFetchState::Transactions,
                "StBlockTxs",
                TRANSACTIONS_BYTE_LIMIT,
            ),
        }
    }

    fn message(self) -> LeiosFetchMessage {
        match self {
            Self::Body(point) => LeiosFetchMessage::BlockRequest(point),
            Self::Transactions(point, bitmap) => {
                LeiosFetchMessage::TransactionsRequest(point, bitmap)
            }
        }
    }
}

pub trait ReplyHandler: Send {
    /// Takes the body that was asked for. An error ends the connection.
    fn body(
        &mut self,
        point: LeiosPoint,
        body: Vec<u8>,
    ) -> impl Future<Output = Result<(), ProtocolError>> + Send;

    /// Takes the reply to a request for these transactions, whatever their number.
    fn transactions(
        &mut self,
        point: LeiosPoint,
        asked: Bitmap,
        transactions: Vec<Vec<u8>>,
    ) -> impl Future<Output = Result<(), ProtocolError>> + Send;
}

/// Runs until `stop` or the end of `requests`, and then ends the protocol: takes the replies that
/// are still owed without looking at them, and sends MsgDone.
pub async fn run(
    channel: &mut MuxChannel,
    requests: &mut mpsc::Receiver<Request>,
    handler: &mut impl ReplyHandler,
    stop: &CancellationToken,
) -> Result<(), ProtocolError> {
    let mut open = VecDeque::new();
    let mut deadline = Instant::now();
    let mut stopping = false;
    loop {
        if stopping && open.is_empty() {
            let done = encode_message(&LeiosFetchMessage::Done);
            return Ok(channel.send(done).await?);
        }
        tokio::select! {
            biased;
            () = stop.cancelled(), if !stopping => stopping = true,
            reply = reply(channel, open.front(), deadline), if !open.is_empty() => {
                let reply = reply?;
                let request = open.pop_front().expect("there is one");
                deadline = Instant::now() + REPLY_TIME_LIMIT;
                if !stopping {
                    match (request, reply) {
                        (Request::Body(point), LeiosFetchMessage::Block(body)) => {
                            handler.body(point, body).await?;
                        }
                        (
                            Request::Transactions(point, asked),
                            LeiosFetchMessage::Transactions(transactions),
                        ) => handler.transactions(point, asked, transactions).await?,
                        _ => unreachable!("each state has one message"),
                    }
                    // Not the time that the handler took.
                    deadline = Instant::now() + REPLY_TIME_LIMIT;
                }
            }
            request = requests.recv(), if !stopping && open.len() < MAX_OPEN_REQUESTS => {
                let Some(request) = request else {
                    stopping = true;
                    continue;
                };
                channel.send(encode_message(&request.clone().message())).await?;
                if open.is_empty() {
                    deadline = Instant::now() + REPLY_TIME_LIMIT;
                }
                open.push_back(request);
            }
        }
    }
}

/// The next reply, which answers `request`.
async fn reply(
    channel: &mut MuxChannel,
    request: Option<&Request>,
    deadline: Instant,
) -> Result<LeiosFetchMessage, ProtocolError> {
    let (state, name, byte_limit) = request.expect("only while one is open").awaited();
    let received = recv_in_state(channel, PROTOCOL, name, byte_limit);
    let bytes = match tokio::time::timeout_at(deadline, received).await {
        Ok(bytes) => bytes?,
        Err(_) => {
            return Err(ProtocolError::ExceededTimeLimit {
                protocol: PROTOCOL,
                state: name,
                limit: REPLY_TIME_LIMIT,
            })
        }
    };
    decode_message(state, &bytes).map_err(|reason| ProtocolError::CborDecode {
        protocol: PROTOCOL,
        reason,
    })
}
