//! A peer that sends some bytes on one mini-protocol, and closes.

use dugite_network::{Direction, MuxChannel};
use std::future::Future;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use tokio::sync::mpsc;

/// Run `f` on a channel on which the peer has sent `data` and closed, so that nothing waits
/// for it. Returns the result, and what was sent to the peer.
pub fn with_peer<R, F: Future<Output = R>>(
    protocol: u16,
    data: &[u8],
    direction: Direction,
    f: impl FnOnce(MuxChannel) -> F,
) -> (R, Vec<Vec<u8>>) {
    thread_local! {
        static RUNTIME: tokio::runtime::Runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a runtime");
    }
    let (egress_tx, mut egress_rx) = mpsc::channel(8);
    let (ingress_tx, ingress_rx) = mpsc::channel(1);
    ingress_tx
        .try_send(data.to_vec().into())
        .expect("room for one");
    drop(ingress_tx);
    let in_flight = Arc::new(AtomicUsize::new(data.len()));
    let channel = MuxChannel::new(
        protocol,
        direction,
        egress_tx,
        ingress_rx,
        1 << 20,
        in_flight,
    );
    // The peer reads while the protocol runs: a server answers many messages.
    RUNTIME.with(|runtime| {
        runtime.block_on(async {
            let mut sent = Vec::new();
            let run = f(channel);
            tokio::pin!(run);
            let result = loop {
                tokio::select! {
                    biased;
                    Some((_, _, message)) = egress_rx.recv() => sent.push(message.to_vec()),
                    result = &mut run => break result,
                }
            };
            while let Ok((_, _, message)) = egress_rx.try_recv() {
                sent.push(message.to_vec());
            }
            (result, sent)
        })
    })
}
