//! The servers of LocalTxSubmission and LocalStateQuery over the bytes of a client.

use crate::peer::with_peer;
use dugite_network::codec::Point;
use dugite_network::error::ProtocolError;
use dugite_network::protocol::local_state_query::server::{LocalStateQueryServer, QueryHandler};
use dugite_network::protocol::local_state_query::{AcquireFailure, AcquireTarget};
use dugite_network::protocol::local_tx_submission::server::LocalTxSubmissionServer;
use dugite_network::{
    AdmissionState, AdmissionTurn, BoxFuture, Direction, TxValidationError, TxValidator,
};
use std::sync::{Arc, Mutex};

/// `PROTOCOL_LOCAL_TX_SUBMISSION` and `PROTOCOL_LOCAL_STATE_QUERY`.
const TX_SUBMISSION: u16 = 6;
const STATE_QUERY: u16 = 7;

/// Takes the transactions of an even length, and refuses the others.
struct EvenLength(Arc<Mutex<usize>>);

impl TxValidator for EvenLength {
    fn validate_tx(&self, _era_id: u16, tx_bytes: &[u8]) -> Result<(), TxValidationError> {
        *self.0.lock().unwrap() += 1;
        if tx_bytes.len() % 2 == 0 {
            Ok(())
        } else {
            Err(TxValidationError::Other("odd".to_string()))
        }
    }
    fn admission_turn(&self, _remote: bool) -> BoxFuture<'_, AdmissionTurn> {
        Box::pin(std::future::ready(AdmissionTurn::default()))
    }
    fn admission_state(&self) -> BoxFuture<'_, AdmissionState> {
        Box::pin(std::future::ready(AdmissionState::default()))
    }
    fn room_version(&self) -> u64 {
        0
    }
    fn room_size(&self) -> (usize, usize) {
        (0, 0)
    }
    fn room_changed(&self, _seen: u64) -> BoxFuture<'_, ()> {
        Box::pin(std::future::pending())
    }
}

/// `data` as what a client sends on LocalTxSubmission: one message after the other. Each
/// transaction that was judged has one answer, and nothing else has.
pub fn check_tx_submission(data: &[u8]) {
    let judged = Arc::new(Mutex::new(0));
    let validator = EvenLength(judged.clone());
    let server = Direction::ResponderDir;
    let (result, sent) = with_peer(TX_SUBMISSION, data, server, |mut channel| async move {
        LocalTxSubmissionServer::run(&mut channel, &validator, |_, _, _, _| Ok(())).await
    });
    assert_eq!(sent.len(), *judged.lock().unwrap(), "{result:?}");
    for answer in &sent {
        // `MsgAcceptTx` or `MsgRejectTx`.
        assert!(
            matches!(answer[..], [0x81, 0x01] | [0x82, 0x02, ..]),
            "{answer:02x?}"
        );
    }
    if let Ok(stats) = result {
        assert_eq!(stats.accepted + stats.rejected, sent.len() as u64);
        assert_eq!(stats.submitted, sent.len() as u64);
    }
}

/// Has every point up to slot 1000, and answers a query with an empty list.
struct EmptyLists;

impl QueryHandler for EmptyLists {
    type Acquired = ();

    fn acquire(&self, target: &AcquireTarget) -> Result<(), AcquireFailure> {
        match target {
            AcquireTarget::SpecificPoint(Point::Specific(slot, _)) if *slot > 1000 => {
                Err(AcquireFailure::PointNotOnChain)
            }
            _ => Ok(()),
        }
    }
    fn handle_query(&self, _: &(), _query: &[u8]) -> Result<Vec<u8>, String> {
        Ok(vec![0x80])
    }
    fn handle_block_query(&self, _: &(), _tag: u64, _query: &[u8]) -> Result<Vec<u8>, String> {
        Ok(vec![0x80])
    }
    fn handle_query_anytime(&self, _: &(), _query: &[u8]) -> Result<Vec<u8>, String> {
        Ok(vec![0x80])
    }
    fn handle_query_hard_fork(&self, _: &(), _query: &[u8]) -> Result<Vec<u8>, String> {
        Ok(vec![0x80])
    }
}

/// `data` as what a client sends on LocalStateQuery: one message after the other. Every
/// answer is one the protocol has, and no query is answered before a state is acquired.
pub fn check_state_query(data: &[u8]) {
    let server = Direction::ResponderDir;
    let (result, sent): (Result<(), ProtocolError>, _) =
        with_peer(STATE_QUERY, data, server, |mut channel| async move {
            LocalStateQueryServer::run(&mut channel, &EmptyLists).await
        });
    let mut acquired = false;
    for answer in &sent {
        match answer[..] {
            // `MsgAcquired`, `MsgFailure`, `MsgResult`.
            [0x81, 0x01] => acquired = true,
            [0x82, 0x02, 0x81, 0x00 | 0x01] => {}
            [0x82, 0x04, 0x80] => assert!(acquired, "{result:?}"),
            _ => panic!("{answer:02x?}"),
        }
    }
}
