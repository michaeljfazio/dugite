//! The server of LeiosFetch.

use std::future::Future;

use dugite_primitives::leios::LeiosPoint;

use super::{decode_message, encode_message, Bitmap, LeiosFetchMessage, LeiosFetchState};
use crate::error::ProtocolError;
use crate::mux::channel::MuxChannel;
use crate::protocol::{recv_in_state, SMALL_BYTE_LIMIT};

const PROTOCOL: &str = "LeiosFetch";

pub trait EndorserBlockSource: Send + Sync {
    /// The body, or why this client may not have it.
    fn body(&self, point: LeiosPoint) -> impl Future<Output = Result<Vec<u8>, String>> + Send;

    /// All of these transactions by ascending index, or why this client may not have them.
    fn transactions(
        &self,
        point: LeiosPoint,
        asked: Bitmap,
    ) -> impl Future<Output = Result<Vec<Vec<u8>>, String>> + Send;
}

/// Runs until the client is done. Answers one request after the other, the next one once the
/// connection has taken the reply.
pub async fn run(
    channel: &mut MuxChannel,
    source: &impl EndorserBlockSource,
) -> Result<(), ProtocolError> {
    loop {
        let bytes = recv_in_state(channel, PROTOCOL, "StIdle", SMALL_BYTE_LIMIT).await?;
        let message = decode_message(LeiosFetchState::Idle, &bytes);
        let message = message.map_err(|reason| ProtocolError::CborDecode {
            protocol: PROTOCOL,
            reason,
        })?;
        // There is no message that says no: the connection ends.
        let refused = |reason| ProtocolError::BoundsExceeded {
            protocol: PROTOCOL,
            reason,
        };
        let reply = match message {
            LeiosFetchMessage::BlockRequest(point) => {
                LeiosFetchMessage::Block(source.body(point).await.map_err(refused)?)
            }
            LeiosFetchMessage::TransactionsRequest(point, asked) => {
                let transactions = source.transactions(point, asked).await;
                LeiosFetchMessage::Transactions(transactions.map_err(refused)?)
            }
            // Only MsgDone is left in StIdle.
            _done => return Ok(()),
        };
        let reply = encode_message(&reply);
        channel.send_and_wait(reply).await?;
    }
}
