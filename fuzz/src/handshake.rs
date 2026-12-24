//! The handshake functions of `dugite-network` over the bytes of a peer.

use crate::peer;
use dugite_network::error::HandshakeError;
use dugite_network::handshake::{
    query_n2c_versions, query_n2n_versions, run_n2c_handshake_client, run_n2c_handshake_server,
    run_n2n_handshake_client, run_n2n_handshake_server, HandshakeResult, N2CVersionData,
    N2NVersionData,
};
use dugite_network::{Direction, MuxChannel};
use std::future::Future;

/// The magic of the seeds.
const MAGIC: u64 = 42;
/// `PROTOCOL_HANDSHAKE`.
const HANDSHAKE: u16 = 0;

/// [`peer::with_peer`] on the handshake's channel. No side sends more than one message.
fn with_peer<R, F: Future<Output = R>>(
    data: &[u8],
    direction: Direction,
    f: impl FnOnce(MuxChannel) -> F,
) -> (R, Option<Vec<u8>>) {
    let (result, mut sent) = peer::with_peer(HANDSHAKE, data, direction, f);
    assert!(sent.len() <= 1, "more than one message sent");
    (result, sent.pop())
}

/// A server answers what its result says, and does not answer what it cannot read.
fn check_answer(result: &Result<HandshakeResult, HandshakeError>, sent: Option<Vec<u8>>) {
    let head = sent.as_deref().map(|message| &message[..2]);
    let expected: Option<&[u8]> = match result {
        Ok(result) if result.query => Some(&[0x82, 0x03]),
        Ok(_) => Some(&[0x83, 0x01]),
        Err(e) if e.refused_the_peer() => Some(&[0x82, 0x02]),
        Err(_) => None,
    };
    assert_eq!(head, expected, "{result:?}");
}

/// `data` as what the peer of each handshake function sends: a proposal to the two servers,
/// an answer (accept, refuse, query reply or a proposal of its own) to the clients.
pub fn check_handshake(data: &[u8]) {
    for (initiator_only, peer_sharing) in [(false, true), (true, false)] {
        let ours = N2NVersionData::new(MAGIC, initiator_only, peer_sharing);
        let (result, sent) = with_peer(data, Direction::ResponderDir, |mut channel| async move {
            run_n2n_handshake_server(&mut channel, &ours).await
        });
        check_answer(&result, sent);
    }
    let (result, sent) = with_peer(data, Direction::ResponderDir, |mut channel| async move {
        run_n2c_handshake_server(&mut channel, &N2CVersionData::new(MAGIC)).await
    });
    check_answer(&result, sent);

    let client = Direction::InitiatorDir;
    let _ = with_peer(data, client, |mut channel| async move {
        let ours = N2NVersionData::new(MAGIC, false, true);
        run_n2n_handshake_client(&mut channel, &ours).await
    });
    let _ = with_peer(data, client, |mut channel| async move {
        run_n2c_handshake_client(&mut channel, &N2CVersionData::new(MAGIC)).await
    });
    let _ = with_peer(data, client, |mut channel| async move {
        query_n2n_versions(&mut channel, MAGIC).await
    });
    let _ = with_peer(data, client, |mut channel| async move {
        query_n2c_versions(&mut channel, MAGIC).await
    });
}
