//! The client of LeiosNotify: keeps [`MAX_OPEN_REQUESTS`] requests open and hands what comes to
//! a [`NotificationHandler`].

use std::future::Future;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::{
    decode_message, encode_message, LeiosNotifyMessage, LeiosNotifyState, Notification,
    BUSY_BYTE_LIMIT, MAX_OPEN_REQUESTS,
};
use crate::error::ProtocolError;
use crate::mux::channel::MuxChannel;
use crate::protocol::{recv_in_state, recv_within, SMALL_BYTE_LIMIT};

const PROTOCOL: &str = "LeiosNotify";

/// `longWait`, for the server's MsgDone.
const QUIT_TIME_LIMIT: Duration = Duration::from_secs(60);

pub trait NotificationHandler: Send {
    /// Returns when a request may be sent. It is asked before every request, and dropped when a
    /// notification comes meanwhile (`awaitImmTipCanForecastNow`, ouroboros-consensus 12.0.1
    /// `MiniProtocol/LeiosNotify/Client.hs`).
    fn may_ask(&self) -> impl Future<Output = ()> + Send;

    /// Judges and takes a notification. An error ends the connection. While this waits, no
    /// further notification is read.
    fn notified(
        &mut self,
        notification: Notification,
    ) -> impl Future<Output = Result<(), ProtocolError>> + Send;
}

/// Runs until `stop`, and then ends the protocol: quits, takes what the server still owes for the
/// open requests without looking at it, and waits for the server's MsgDone.
pub async fn run(
    channel: &mut MuxChannel,
    handler: &mut impl NotificationHandler,
    stop: &CancellationToken,
) -> Result<(), ProtocolError> {
    let request = encode_message(&LeiosNotifyMessage::RequestNext);
    let mut open = 0;
    loop {
        let message = tokio::select! {
            biased;
            () = stop.cancelled() => return quit(channel, open).await,
            () = handler.may_ask(), if open < MAX_OPEN_REQUESTS => None,
            message = next_of(channel, open) => Some(message?),
        };
        let Some(message) = message else {
            let more = MAX_OPEN_REQUESTS - open;
            channel.send(request.repeat(more)).await?;
            open += more;
            continue;
        };
        let LeiosNotifyMessage::Notify(notification) = message else {
            // Only MsgCanceled is left in StBusy.
            return Err(ProtocolError::StateViolation {
                protocol: PROTOCOL,
                expected: "a notification".into(),
                actual: "MsgCanceled before MsgQuit".into(),
            });
        };
        open -= 1;
        tokio::select! {
            biased;
            () = stop.cancelled() => return quit(channel, open).await,
            judged = handler.notified(notification) => judged?,
        }
    }
}

/// Without an open request nothing can come, except the end of the connection.
async fn next_of(
    channel: &mut MuxChannel,
    open: usize,
) -> Result<LeiosNotifyMessage, ProtocolError> {
    if open == 0 {
        channel.closed().await;
        return Err(crate::error::MuxError::BearerClosed.into());
    }
    next(channel).await
}

async fn next(channel: &mut MuxChannel) -> Result<LeiosNotifyMessage, ProtocolError> {
    let bytes = recv_in_state(channel, PROTOCOL, "StBusy", BUSY_BYTE_LIMIT).await?;
    decode(LeiosNotifyState::Busy, &bytes)
}

async fn quit(channel: &mut MuxChannel, open: usize) -> Result<(), ProtocolError> {
    channel
        .send(encode_message(&LeiosNotifyMessage::Quit))
        .await?;
    for _ in 0..open {
        next(channel).await?;
    }
    let done = recv_within(
        channel,
        PROTOCOL,
        "StQuit",
        SMALL_BYTE_LIMIT,
        QUIT_TIME_LIMIT,
    );
    decode(LeiosNotifyState::Quit, &done.await?).map(|_done| ())
}

fn decode(state: LeiosNotifyState, bytes: &[u8]) -> Result<LeiosNotifyMessage, ProtocolError> {
    decode_message(state, bytes).map_err(|reason| ProtocolError::CborDecode {
        protocol: PROTOCOL,
        reason,
    })
}
