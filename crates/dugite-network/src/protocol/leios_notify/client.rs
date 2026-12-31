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
    if !stop.is_cancelled() {
        channel.send(request.repeat(MAX_OPEN_REQUESTS)).await?;
        loop {
            let message = tokio::select! {
                biased;
                () = stop.cancelled() => break,
                message = next(channel) => message?,
            };
            let LeiosNotifyMessage::Notify(notification) = message else {
                // Only MsgCanceled is left in StBusy.
                return Err(ProtocolError::StateViolation {
                    protocol: PROTOCOL,
                    expected: "a notification".into(),
                    actual: "MsgCanceled before MsgQuit".into(),
                });
            };
            tokio::select! {
                biased;
                // The reply to that request is taken, so one fewer is open.
                () = stop.cancelled() => return quit(channel, MAX_OPEN_REQUESTS - 1).await,
                judged = handler.notified(notification) => judged?,
            }
            channel.send(request.clone()).await?;
        }
        return quit(channel, MAX_OPEN_REQUESTS).await;
    }
    quit(channel, 0).await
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
