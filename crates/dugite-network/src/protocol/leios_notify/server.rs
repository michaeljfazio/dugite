//! The server of LeiosNotify.

use std::future::Future;

use super::{
    decode_message, encode_message, LeiosNotifyMessage, LeiosNotifyState, Notification,
    MAX_OPEN_REQUESTS,
};
use crate::error::ProtocolError;
use crate::mux::channel::MuxChannel;
use crate::protocol::{recv_in_state, SMALL_BYTE_LIMIT};

const PROTOCOL: &str = "LeiosNotify";

pub trait NotificationSource: Send {
    /// Waits for the next notification for this client. Nothing is lost if it is dropped before
    /// it returns.
    fn next(&mut self) -> impl Future<Output = Notification> + Send;
}

/// Runs until the client quits.
pub async fn run(
    channel: &mut MuxChannel,
    source: &mut impl NotificationSource,
) -> Result<(), ProtocolError> {
    let mut open = 0;
    loop {
        tokio::select! {
            biased;
            bytes = recv_in_state(channel, PROTOCOL, "StIdle", SMALL_BYTE_LIMIT) => {
                let message = decode_message(LeiosNotifyState::Idle, &bytes?);
                match message.map_err(|reason| ProtocolError::CborDecode { protocol: PROTOCOL, reason })? {
                    LeiosNotifyMessage::RequestNext if open == MAX_OPEN_REQUESTS => {
                        return Err(ProtocolError::BoundsExceeded {
                            protocol: PROTOCOL,
                            reason: format!("more than {MAX_OPEN_REQUESTS} open requests (ExcessiveRequests)"),
                        });
                    }
                    LeiosNotifyMessage::RequestNext => open += 1,
                    // Only MsgQuit is left in StIdle.
                    _quit => break,
                }
            }
            notification = source.next(), if open > 0 => {
                channel.send(encode_message(&notification.into())).await?;
                open -= 1;
            }
        }
    }
    let mut end = encode_message(&LeiosNotifyMessage::Canceled).repeat(open);
    end.extend(encode_message(&LeiosNotifyMessage::Done));
    channel.send(end).await?;
    Ok(())
}
