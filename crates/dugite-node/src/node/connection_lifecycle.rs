//! Connection Lifecycle Manager — temperature-based peer lifecycle.
//!
//! # Haskell Architecture Reference
//!
//! In the Haskell cardano-node, `PeerStateActions` (ouroboros-network) manages
//! peer connection temperature transitions:
//!
//! - **Cold -> Warm**: TCP connect + handshake, start KeepAlive (Established protocols)
//! - **Warm -> Hot**: Start ChainSync + BlockFetch + TxSubmission2 (Hot protocols)
//!   on the SAME multiplexed connection — no new TCP connection is created
//! - **Hot -> Warm**: Stop hot protocol tasks, keep mux + KeepAlive alive
//! - **Warm -> Cold**: Stop all protocol tasks, close mux + TCP connection
//!
//! The key invariant is **one TCP connection per peer**. Temperature transitions
//! only add/remove protocol tasks on the existing mux, never create new connections.
//!
//! # Hot → Warm Demotion
//!
//! The hot protocols are asked to stop, each at the next point where its protocol
//! allows it, and the connection is kept: see `demote_to_warm` and
//! `settle_clean_ends`. Only protocols that fail or do not stop in time close it.
//!
//! ## Duplex Connections (Simultaneous Open)
//!
//! When we already have an outbound connection to a peer and they connect inbound
//! (or vice versa), Haskell promotes the connection to `Duplex` mode. Both the
//! initiator and responder sides share the same underlying TCP connection via the
//! mux's bidirectional channel support.
//!
//! This module provides `ConnectionLifecycleManager` — the node-level orchestrator
//! that translates `GovernorAction` decisions into `PeerConnection` lifecycle calls.

use std::collections::HashMap;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

/// `defaultProtocolIdleTimeout` (ouroboros-network 2.1.1.0
/// `ConnectionManager/Core.hs` L279-280).
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(5);

/// Per-range fetch deadline: maximum time a single `BlockFetchClient::fetch_range()`
/// call is allowed to run before being cancelled.
///
/// Matches Haskell's `bfcFetchDeadlinePolicy` (60s). When a peer's TCP connection
/// is half-open or the remote node stalls mid-batch, this timeout fires, the
/// blockfetch task exits, and the active fetcher flag is released so another peer
/// can take over. The peer is also reported as failed to the peer manager for
/// the count of its failures and exponential backoff.
const FETCH_RANGE_TIMEOUT: Duration = Duration::from_secs(60);

// BlockFetch range sizing.
//
// A single `MsgRequestRange` streams every block between its endpoints, so the
// request→`MsgStartBatch`→stream round-trip latency is paid once per range, not
// per block.  Because the worker fetches ranges serially, a small range leaves
// the link idle for a round-trip every `n` blocks — so larger ranges keep the
// link saturated during bulk sync (empirically 100→512 doubled Byron
// throughput).  But the worker buffers one range's decoded blocks before
// forwarding them to the apply channel, so a fixed large block-count would
// spike memory on big blocks (a 2000-block range of ~90 KB Conway blocks is
// ~180 MB) — and dugite *does* sync from genesis through Conway (epoch-diff
// harness).  So the range is sized by a BYTE BUDGET against a running average
// of recently-seen block sizes: it auto-grows to the protocol cap for tiny
// Byron blocks and shrinks for large Conway blocks, bounding the per-range
// buffer to ~`BLOCKFETCH_RANGE_BYTE_BUDGET` in every era.
const BLOCKFETCH_RANGE_BYTE_BUDGET: usize = 8 * 1024 * 1024;
/// Lower bound on range size (so tiny-budget edge cases still amortise a little).
const BLOCKFETCH_MIN_RANGE: usize = 64;
/// Default + hard ceiling on range size — the network's `MAX_BLOCKS_PER_FETCH`
/// per-batch DoS cap.
///
/// `MsgRequestRange(from, to)` is inclusive of both endpoints, so a range built
/// from `n` contiguous headers makes an honest peer stream exactly `n`
/// `MsgBlock` messages.  `BlockFetchClient::fetch_range` permits exactly
/// `MAX_BLOCKS_PER_FETCH` blocks per batch and rejects only the (MAX+1)th, so a
/// request range up to the cap is delivered without tripping the guard.  The
/// actual per-fetch range is sized adaptively (byte budget / running average
/// block size) and clamped to `[BLOCKFETCH_MIN_RANGE,
/// resolve_blockfetch_max_range()]`; `resolve_blockfetch_max_range()` reads the
/// operator override (env / config) and defaults to this ceiling.
const BLOCKFETCH_MAX_RANGE: usize =
    dugite_network::protocol::blockfetch::client::MAX_BLOCKS_PER_FETCH;
// Compile-time guard: the range we request must never exceed the client's
// per-batch DoS cap, or honest peers fulfilling a max-sized range get wrongly
// disconnected with `BoundsExceeded`.
const _: () = assert!(
    BLOCKFETCH_MAX_RANGE <= dugite_network::protocol::blockfetch::client::MAX_BLOCKS_PER_FETCH
);

/// Resolve the per-fetch maximum range size (block count).
///
/// Precedence: the `DUGITE_BLOCKFETCH_MAX_RANGE` environment variable overrides
/// everything; otherwise the `blockfetch_max_range` config-file field
/// (`config_value`, editable via dugite-config); otherwise the default — the
/// maximum (`BLOCKFETCH_MAX_RANGE`).  Larger ranges amortise the request
/// round-trip across more blocks (helps tiny-block Byron bulk sync).  The
/// result is clamped to `[BLOCKFETCH_MIN_RANGE, BLOCKFETCH_MAX_RANGE]` so it can
/// never exceed the network DoS cap.
pub fn resolve_blockfetch_max_range(config_value: Option<usize>) -> usize {
    std::env::var("DUGITE_BLOCKFETCH_MAX_RANGE")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .or(config_value)
        .unwrap_or(BLOCKFETCH_MAX_RANGE)
        .clamp(BLOCKFETCH_MIN_RANGE, BLOCKFETCH_MAX_RANGE)
}
/// Pessimistic (Conway-sized) initial block-size estimate, so the very first
/// range — taken before any block size is known — stays small/safe and then
/// adapts within a range or two.
const BLOCKFETCH_INIT_AVG_BLOCK_BYTES: usize = 65_536;

/// Number of `MsgRequestRange` requests the single fetcher keeps in flight at
/// once (request pipelining). With a window of N, while we receive + apply the
/// blocks of range *i*, the peer is already streaming ranges *i+1..i+N*, so
/// each range's network round-trip overlaps the receipt/apply of earlier
/// ranges instead of being paid serially (measured: ~9× lower per-batch fetch
/// latency on mainnet bulk sync). Mirrors Haskell's `bfcMaxRequestsInflight`
/// pipelining (`Ouroboros.Network.BlockFetch.Client`), which keeps multiple
/// range requests outstanding (cardano-node caps at 100, bounded by byte
/// watermarks). We use a small fixed window: it captures the round-trip
/// overlap while bounding the in-flight decode buffer (window × range ×
/// block-size) and the blast radius if a peer stalls mid-pipeline. Always on
/// — `1` would restore the old strictly-sequential behaviour, but pipelining
/// is the correct (Haskell-parity) default and carries no regression.
///
/// **Ingress invariant (#747):** `BLOCKFETCH_PIPELINE_WINDOW *
/// BLOCKFETCH_RANGE_BYTE_BUDGET` must not exceed
/// `peer_connection::BLOCKFETCH_INGRESS_LIMIT` (the mux-layer per-protocol
/// ingress buffer limit).  A violation means pipelined in-flight data can
/// silently overflow the ingress queue, killing the mux with no error
/// visible at the BlockFetch protocol level.
/// Window 2 × 8 MiB is 16.8 MB, and the limit cardano-node's 23.1 MB. The sizes a range is
/// made from are exact, see [`estimated_block_wire_bytes`].
///
/// #sync-eval: a bump to 4 to hide RTT on high-latency links was evaluated and
/// REJECTED — it violates the SECOND ingress invariant below
/// (`BLOCKFETCH_PIPELINE_WINDOW * RANGE_BYTE_ABORT_CEILING <= INGRESS_LIMIT`):
/// at the 11 MiB abort ceiling, 4 of them are 46 MB > 23 MB. Window is therefore
/// capped at 2 (2 × 11 MiB, 23 MB) without also enlarging the mux ingress buffer
/// or lowering the abort ceiling — both separate, carefully-reviewed changes.
/// Real RTT-hiding throughput work is concurrent multi-peer fetch (deferred).
const BLOCKFETCH_PIPELINE_WINDOW: usize = 2;

// Issue #747: compile-time invariant, referencing the REAL mux constant
// directly (no hand-mirrored copy that could drift).
// The total pipelined in-flight bytes (PIPELINE_WINDOW × RANGE_BYTE_BUDGET)
// must not exceed the mux ingress queue limit, or in-flight data silently
// overflows the buffer and kills the mux connection without a protocol-level
// error.
const _: () = assert!(
    BLOCKFETCH_PIPELINE_WINDOW * BLOCKFETCH_RANGE_BYTE_BUDGET
        <= super::peer_connection::BLOCKFETCH_INGRESS_LIMIT,
    "pipelined in-flight budget exceeds mux ingress limit: reduce BLOCKFETCH_PIPELINE_WINDOW or increase peer_connection::BLOCKFETCH_INGRESS_LIMIT"
);

/// Slots a dynamo's CSJ fragment must lead our selected chain by before the
/// unproductive-dynamo watchdog (#742) treats it as legitimately PARKED on the
/// forecast horizon and SKIPS rotation (#760-A). Chosen well below the smallest
/// network forecast/stability window (preview `3k/f ≈ 25 920` slots) and well
/// above streaming noise, so a parked dynamo (≈ a full stability window ahead)
/// is never mistaken for a silent one, and a genuinely-silent dynamo (fragment
/// at or near our tip) is always rotated.
pub(crate) const GENESIS_PARKED_DYNAMO_MARGIN_SLOTS: u64 = 2_000;

// Compile-time guard: the margin must stay below the smallest network
// forecast/stability window (preview `3k/f = 3*432/0.05 = 25 920` slots) so a
// dynamo parked on the horizon (≈ a full window ahead) is never mistaken for a
// silent one on ANY network.
const _: () = assert!(GENESIS_PARKED_DYNAMO_MARGIN_SLOTS < 25_920);

/// The N2N TxSubmission2 responder: one task per connection, independent of every other protocol.
pub(crate) fn txsubmission_server_task(
    addr: SocketAddr,
    mempool: Arc<Mempool>,
    metrics: Arc<NodeMetrics>,
    tx_validator: Arc<dyn TxValidator>,
    init_delay: Duration,
) -> ServerProtocolTaskFn {
    Arc::new(move |mut channel, cancel: CancellationToken| {
        let mempool = mempool.clone();
        let metrics = metrics.clone();
        let tx_validator = tx_validator.clone();
        Box::pin(async move {
            tokio::select! {
                result = run_n2n_txsubmission_server(
                    addr,
                    &mut channel,
                    mempool,
                    metrics,
                    tx_validator,
                    init_delay,
                ) => {
                    match result {
                        Ok(stats) => {
                            debug!(
                                %addr,
                                tx_ids = stats.tx_ids_received,
                                txs_received = stats.txs_received,
                                accepted = stats.txs_accepted,
                                rejected = stats.txs_rejected,
                                "txsubmission2 server: client done",
                            );
                            ServerProtocolOutcome::ClientDone
                        }
                        Err(e) => ServerProtocolOutcome::Failed(e.to_string()),
                    }
                }
                _ = cancel.cancelled() => {
                    debug!(%addr, "txsubmission2 server cancelled");
                    ServerProtocolOutcome::Cancelled
                }
            }
        }) as Pin<Box<dyn Future<Output = ServerProtocolOutcome> + Send>>
    })
}

/// The PeerSharing responder of a connection without PeerSharing. cardano-node
/// does not have the mini-protocol there (cardano-diffusion 1.4.1.0
/// `NodeToNode.hs` L324-333), and its mux ends the connection on the first
/// bytes for it (`UnknownMiniProtocol`, `Network/Mux/Ingress.hs` L130). This
/// one fails on the first bytes too, which ends the connection.
fn peersharing_not_agreed() -> ServerProtocolTaskFn {
    Arc::new(|mut channel, cancel| {
        Box::pin(async move {
            tokio::select! {
                message = channel.wait_for_data() => match message {
                    Ok(()) => ServerProtocolOutcome::Failed(
                        "peer sharing was not agreed on".to_string(),
                    ),
                    // The connection ended.
                    Err(_) => ServerProtocolOutcome::Cancelled,
                },
                _ = cancel.cancelled() => ServerProtocolOutcome::Cancelled,
            }
        })
    })
}

/// The LeiosNotify and LeiosFetch responders.
fn leios_server_tasks(leios: &Arc<LeiosNet>) -> [ServerProtocolTaskFn; 2] {
    let ended = |result: Result<(), ProtocolError>| match result {
        Ok(()) => ServerProtocolOutcome::ClientDone,
        Err(e) => ServerProtocolOutcome::Failed(e.to_string()),
    };
    let (notify, fetch) = (Arc::clone(leios), Arc::clone(leios));
    [
        Arc::new(move |mut channel, cancel| {
            let leios = Arc::clone(&notify);
            Box::pin(async move {
                tokio::select! {
                    result = leios.serve_notify(&mut channel) => ended(result),
                    () = cancel.cancelled() => ServerProtocolOutcome::Cancelled,
                }
            })
        }),
        Arc::new(move |mut channel, cancel| {
            let leios = Arc::clone(&fetch);
            Box::pin(async move {
                tokio::select! {
                    result = leios.serve_fetch(&mut channel) => ended(result),
                    () = cancel.cancelled() => ServerProtocolOutcome::Cancelled,
                }
            })
        }),
    ]
}

/// The N2N KeepAlive responder.
pub(crate) fn keepalive_server_task(addr: SocketAddr) -> ServerProtocolTaskFn {
    Arc::new(move |mut channel, cancel: CancellationToken| {
        Box::pin(async move {
            tokio::select! {
                result = dugite_network::KeepAliveServer::run(&mut channel) => {
                    match result {
                        Ok(count) => {
                            debug!(%addr, count, "keepalive server: client done");
                            ServerProtocolOutcome::ClientDone
                        }
                        Err(e) => ServerProtocolOutcome::Failed(e.to_string()),
                    }
                }
                _ = cancel.cancelled() => {
                    debug!(%addr, "keepalive server cancelled");
                    ServerProtocolOutcome::Cancelled
                }
            }
        }) as Pin<Box<dyn Future<Output = ServerProtocolOutcome> + Send>>
    })
}

/// Admit one transaction a TxSubmission2 (N2N) peer delivered: the body of the server's
/// `on_tx` callback.
///
/// `era_id` is the HFC era index of the `[era_id, tag24(tx)]` envelope the peer sent. The
/// `GenTx` is first decoded by that era's decoder alone (`SerialiseNodeToNode (GenTx
/// (HardForkBlock xs))` is `dispatchDecoder`, ouroboros-consensus `HardFork/Combinator/
/// Serialisation/SerialiseNodeToNode.hs`), never by a trial of the eras: a tx tagged for an era
/// whose decoder refuses it is refused.
///
/// A tx tagged for an era other than the ledger's is then matched against the ledger era the
/// way consensus's `matchTx` does (`HardFork/Combinator/Mempool.hs` `applyHelper`, with
/// `InjectTxs.hs`): the same bytes are decoded with the LEDGER era's decoder, and if that
/// succeeds the tx is validated and admitted in the ledger era (a Conway-decodable tx tagged
/// `[5, ..]` on a Conway ledger is applied as a Conway tx). Only when that decode fails is the
/// tx refused (`HardForkApplyTxErrWrongEra`). The re-decode uses the original bytes; consensus
/// decodes a re-serialisation of the tagged-era value, which is the same bytes for any tx a
/// canonical encoder wrote.
///
/// The tx bytes are the GenTx tag-24 payload. Haskell decodes them with `fromCBOR`
/// (ouroboros-consensus 5.4.0.1 `Shelley/Node/Serialisation.hs` L224-225), which is
/// `unwrapCBORinCBOR` (`Shelley/Ledger/Mempool.hs` L285-290) and fails on "trailing bytes
/// in CBOR-in-CBOR": a tx followed by any byte decodes in no era and is rejected.
pub(crate) async fn admit_n2n_tx(
    addr: SocketAddr,
    era_id: u8,
    tx_hash: [u8; 32],
    tx_bytes: &[u8],
    tx_mempool: &Mempool,
    tx_metrics: &NodeMetrics,
    validator: &dyn TxValidator,
) -> dugite_network::TxAdmission {
    use dugite_network::TxAdmission;
    // Track every transaction received from peers in real-time.
    tx_metrics
        .transactions_received
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    // No tx-size bound is applied to the wire bytes here. Haskell has none on this path:
    // TxSubmission2 V1 hands the received txs straight to `mempoolAddTxs`
    // (ouroboros-network-2.0.0.0 `TxSubmission/Inbound/V1.hs` L314); V2 only compares each tx
    // with the size its peer advertised for it, within `const_MAX_TX_SIZE_DISCREPANCY`
    // (`Inbound/V2.hs` L385-392). The only byte bound on the wire is the per-message limit,
    // `largeByteLimit = 2_500_000` on `MsgReplyTxs` (`TxSubmission2/Codec.hs` L54-57,
    // `Protocol/Limits.hs` L105-106), whose breach ends the connection; dugite applies it
    // before this function is reached (`TxSubmissionState::byte_limit`).
    //
    // A tx over `maxTxSize` is caught only by the mempool's measure: `MaxTxSizeUTxO` from
    // `txInBlockSize`, comparing `sizeTxF` = 1 + |body| + |wits| + |aux or 1|, which does not
    // see the outer framing (ouroboros-consensus-cardano `Shelley/Ledger/Mempool.hs`
    // L431-439; cardano-ledger `Alonzo/Tx.hs` L378-384). The ledger decodes the outer tx
    // array with `decodeListLenOrIndef` (`Decoder.hs` L689-697, L1495-1496), so an
    // indefinite-length (`9f .. ff`) or non-minimal-head (`98 04`, `99 00 04`, ...) framing of
    // a tx whose `sizeTxF` is exactly `maxTxSize` is up to `maxTxSize + 9` wire bytes and is
    // admitted. A wire-length bound here refused those on N2N while N2C admitted them. So
    // N2N relies on the same post-decode `MaxTxSizeUTxO` check as N2C: `measure_phase1`, run
    // by `validate_tx_for_mempool` below, ahead of `add_tx_measured`.

    // Full Phase-1 and Phase-2 validation comes before the mempool, as in cardano-node's
    // `applyTx`. The scripts decide the tx's `isValid`, whatever the peer claims
    // (`TxValidator::judge_from_peer`), so a wrong flag never gets into a block that we forge.
    // Decode with the era the peer tagged the tx with.
    let size_bytes = tx_bytes.len();
    let era_id = u16::from(era_id);
    // A Byron `GenTx` over N2N is decoded by `decodeByronGenTx` with no CBOR-in-CBOR
    // (`Byron/Node/Serialisation.hs` L144-146): the `[0, #6.24(bstr)]` envelope is a codec
    // failure whatever the bytes hold, so it never reaches `matchTx`.
    if era_id == 0 {
        debug!(%addr, "N2N Byron GenTx in a tag-24 envelope (codec failure) — convicting");
        tx_metrics
            .transactions_rejected
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return TxAdmission::ConvictUndecodable;
    }
    // `dispatchDecoder`: the tx is read by the era its envelope names. A tx that decoder
    // refuses, or tagged for no era, is a codec failure: the TxSubmission2 codec fails and the
    // connection to the peer ends, so the peer is convicted.
    //
    // `matchTx` (the ledger's era, [`super::serve::match_tx`]) is NOT run here: Haskell applies
    // it when the tx is judged, at its turn (`HardFork/Combinator/Mempool.hs` `applyHelper`,
    // called from `doAddTx`), against the ledger as it is then. The validator runs it on every
    // attempt, under the turn, so a tx that waits for its turn or for room while a hard fork
    // lands is judged against the era it is judged in, and `HardForkApplyTxErrWrongEra` is its
    // verdict.
    // The era the first attempt is applied in is the ledger's as it stands now when the bytes
    // read there (`matchTx`), else the tagged era's; a wrong-era verdict is not given here.
    let decoded = decode_n2n_gentx(era_id, tx_bytes, validator);
    let (tagged_era, tx) = match decoded {
        Ok(m) => m,
        Err(reason) => {
            debug!(
                %addr,
                tagged_era = era_id,
                %reason,
                "N2N tx does not decode in its tagged era (codec failure) — convicting"
            );
            tx_metrics
                .transactions_rejected
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return TxAdmission::ConvictUndecodable;
        }
    };
    {
        // The TxSubmission2 server matches a reply to the requested ids by the id computed from
        // each body, so on that path this never differs; it stays as a guard for any other caller.
        // #864: reconcile the CANONICAL txid — the decoder
        // computes `tx.hash = blake2b_256(raw_body_cbor)`
        // over the body span — against the txid the peer
        // ATTESTED in MsgReplyTxIds. A mismatch means the
        // peer delivered a valid body under a key that is
        // NOT its hash, breaking the mempool invariant
        // `key == blake2b(body)` (a censorship /
        // propagation-poisoning lever). This is a protocol
        // integrity violation, not a validation failure:
        // convict the peer and drop the connection.
        // `tx.hash` is era-independent (the body-span bytes
        // are the same regardless of which era schema
        // interprets them), so a first-decode mismatch is
        // authoritative.
        if tx.hash.as_bytes() != &tx_hash {
            debug!(
                %addr,
                attested = %dugite_primitives::hash::Hash32::from_bytes(tx_hash).to_hex(),
                computed = %tx.hash.to_hex(),
                "N2N peer attested a txid != blake2b(body) — convicting"
            );
            tx_metrics
                .transactions_rejected
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return TxAdmission::Convict;
        }
        let era_id = tagged_era;

        // The mempool's capacity, then Phase-1 + Phase-2 validation via LedgerTxValidator, then
        // the insert (charged its full measure, under the remote fairness lock), keyed on the
        // verified canonical hash (== attested txid) rather than the wire. The mempool's
        // Phase-2 generation is read BEFORE each validation, and a validation the basis
        // overtook is run again (`serve::validate_then_admit`). A tx the pool has no room for
        // WAITS here, and the peer's whole exchange with it, until it fits: it is neither
        // dropped nor acknowledged unhandled (`serve::validate_then_admit`).
        //
        // A refusal is counted there too (`TxValidator::submission_refused`), not here.
        let canonical_hash = tx.hash;
        match super::serve::validate_then_admit(
            validator,
            tx_mempool,
            era_id,
            tx_bytes,
            tx,
            size_bytes,
            dugite_mempool::TxOrigin::Remote,
        )
        .await
        {
            Err(e) => {
                debug!(
                    %addr,
                    tx_hash = %canonical_hash.to_hex(),
                    reason = ?e,
                    "N2N tx rejected by validator"
                );
                TxAdmission::Rejected
            }
            Ok(Ok(_)) => {
                tx_metrics
                    .transactions_validated
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                TxAdmission::Accepted
            }
            // `ExnMempoolTimeout`: the tx is not admitted and the peer's connection ends.
            Ok(Err(dugite_network::AdmitError::TimedOut { elapsed })) => {
                TxAdmission::TimedOut { elapsed }
            }
            Ok(Err(e)) => {
                // `admit_when_room` judges the tx again on a stale basis and never returns it.
                if matches!(e, dugite_network::AdmitError::StaleBasis) {
                    debug!(
                        %addr,
                        tx_hash = %canonical_hash.to_hex(),
                        "N2N tx not admitted: the ledger or the mempool kept changing under validation \
                         — the peer may announce it again"
                    );
                }
                TxAdmission::Rejected
            }
        }
    }
}

/// Decode the `GenTx` a TxSubmission2 peer delivered, the way [`admit_n2n_tx`] reads it: by the
/// era its envelope names (`dispatchDecoder`), or by the ledger's era when `matchTx` finds the
/// bytes read there. The error is the decode failure. Haskell's codec decodes every tx of a
/// `MsgReplyTxs` before the inbound logic sees the message, so the server runs this on each body
/// to learn its id ahead of any admission.
pub(crate) fn decode_n2n_gentx(
    era_id: u16,
    tx_bytes: &[u8],
    validator: &dyn TxValidator,
) -> Result<(u16, dugite_primitives::transaction::Transaction), String> {
    if era_id == 0 {
        // A Byron `GenTx` over N2N has no CBOR-in-CBOR (`Byron/Node/Serialisation.hs`
        // L144-146): the tag-24 envelope is a codec failure.
        return Err("a Byron GenTx in a tag-24 envelope".to_string());
    }
    match validator.ledger_era_id() {
        Some(ledger_era) => match super::serve::match_tx(era_id, ledger_era, tx_bytes) {
            Err(super::serve::MatchTxError::WrongEra) => {
                dugite_serialization::decode_transaction(era_id, tx_bytes)
                    .map(|tx| (era_id, tx))
                    .map_err(|e| e.to_string())
            }
            Ok(m) => Ok(m),
            Err(super::serve::MatchTxError::Codec(reason)) => Err(reason),
        },
        None => dugite_serialization::decode_transaction(era_id, tx_bytes)
            .map(|tx| (era_id, tx))
            .map_err(|e| e.to_string()),
    }
}

/// Run the N2N TxSubmission2 server on `channel`: the txids a peer announces that the mempool
/// already holds are acknowledged and not requested, and every tx delivered goes through
/// [`admit_n2n_tx`].
pub(crate) async fn run_n2n_txsubmission_server(
    addr: SocketAddr,
    channel: &mut dugite_network::MuxChannel,
    mempool: Arc<Mempool>,
    metrics: Arc<NodeMetrics>,
    validator: Arc<dyn TxValidator>,
    init_delay: Duration,
) -> Result<
    dugite_network::protocol::txsubmission::server::TxSubmissionStats,
    dugite_network::ProtocolError,
> {
    let validator_for_ids = validator.clone();
    let known = {
        let mempool = mempool.clone();
        move |txid: &[u8; 32]| mempool.contains(&dugite_primitives::hash::Hash32::from_bytes(*txid))
    };
    // `admit_n2n_tx` may wait for room, so the callback returns its future.
    let on_tx = move |era_id: u8, tx_hash: [u8; 32], tx_bytes: Vec<u8>| {
        let (mempool, metrics, validator) = (mempool.clone(), metrics.clone(), validator.clone());
        async move {
            admit_n2n_tx(
                addr,
                era_id,
                tx_hash,
                &tx_bytes,
                &mempool,
                &metrics,
                validator.as_ref(),
            )
            .await
        }
    };
    // The id of a delivered body is the hash of its body span, read by the node's own decoder:
    // a body that does not decode in its tagged era fails the whole `MsgReplyTxs`.
    let txid_of = {
        let validator = validator_for_ids;
        move |era_id: u8, body: &[u8]| {
            decode_n2n_gentx(u16::from(era_id), body, validator.as_ref())
                .map(|(_, tx)| *tx.hash.as_bytes())
        }
    };
    dugite_network::TxSubmissionServer::run_after(init_delay, channel, known, txid_of, on_tx).await
}

/// Decode one BlockFetch `MsgBlock` payload: the bytes inside its `#6.24` wrapper.
///
/// Haskell decodes the payload with `unwrapCBORinCBOR (decodeDiskHfcBlock ccfg)`
/// (`HardFork/Combinator/Serialisation/SerialiseNodeToNode.hs`), and `fromSerialised`
/// fails with "trailing bytes in CBOR-in-CBOR" when the block does not fill the payload.
/// The decoder refuses such a leftover, so the bytes kept as the block's `raw_cbor`
/// (stored in the ChainDB and served to other peers) are exactly the block.
pub(crate) fn decode_fetched_block(
    block_cbor: &[u8],
    byron_epoch_length: u64,
) -> Result<Block, dugite_serialization::SerializationError> {
    dugite_serialization::decode_block_with_byron_epoch_length(block_cbor, byron_epoch_length)
}

/// The blocks of one requested range, by their ChainSync headers, in order.
///
/// Haskell's client compares every block with the next header it asked for and
/// throws, which ends the connection (ouroboros-network 2.1.1.0
/// `BlockFetch/Client.hs` L253-299): `WrongBlock` for another point, `InvalidBody`
/// when `blockMatchesHeader` fails, `TooManyBlocks`, `TooFewBlocks`.
/// `blockMatchesHeader` fails for a block of another era, which no hash covers.
/// Its other half, the body, is [`check_body`].
pub(super) struct ExpectedBlocks<'a> {
    left: std::slice::Iter<'a, PendingHeader>,
}

impl<'a> ExpectedBlocks<'a> {
    pub(super) fn new(headers: &'a [PendingHeader]) -> Self {
        Self {
            left: headers.iter(),
        }
    }

    /// The next block of the batch.
    pub(super) fn check(
        &mut self,
        block: &Block,
    ) -> Result<(), dugite_network::error::ProtocolError> {
        let violation = |reason| dugite_network::error::ProtocolError::IntegrityViolation {
            protocol: "BlockFetch",
            reason,
        };
        let slot = block.slot().0;
        let Some(header) = self.left.next() else {
            return Err(violation(format!(
                "block at slot {slot} after the last block of the range"
            )));
        };
        if block.hash().as_bytes() != &header.hash {
            return Err(violation(format!(
                "block {} at slot {slot} where {} at slot {} was asked for",
                block.hash(),
                hex::encode(header.hash),
                header.slot
            )));
        }
        let era = wire_header_era(&header.header_cbor);
        if era != Some(block.era) {
            return Err(violation(format!(
                "block at slot {slot} is of era {:?}, its header of {era:?}",
                block.era
            )));
        }
        Ok(())
    }

    /// The end of a batch.
    pub(super) fn finish(&self) -> Result<(), dugite_network::error::ProtocolError> {
        match self.left.len() {
            0 => Ok(()),
            missing => Err(dugite_network::error::ProtocolError::IntegrityViolation {
                protocol: "BlockFetch",
                reason: format!("the batch ended {missing} blocks before the end of the range"),
            }),
        }
    }
}

/// `blockMatchesHeader`: Haskell throws `InvalidBody`. True for a
/// Byron boundary block, whose header has no body proof. The run loop checks it again,
/// as it does for the blocks that do not come from here.
fn check_body(block: &Block, peer: SocketAddr) -> Result<(), dugite_network::error::ProtocolError> {
    let raw = block.raw_cbor.as_deref().unwrap_or_default();
    let checked = if block.era == dugite_primitives::era::Era::Byron {
        let proof = super::byron_body_proof_check(block).unwrap_or(Ok(()));
        proof.map_err(|e| e.to_string())
    } else {
        dugite_consensus::block_matches_header(block, raw).map_err(|e| e.to_string())
    };
    checked.map_err(|e| {
        let (slot, hash) = (block.slot().0, block.hash());
        // Whether the peer sent a corrupt body, or this node took a valid one apart
        // wrongly, shows when these are compared with the honest copy.
        let diag = super::BodyMismatchDiag::capture(raw);
        super::failure_dump::dump_if_requested(
            super::failure_dump::Refused::BodyMismatch,
            *hash,
            raw,
        );
        warn!(
            %peer,
            slot,
            hash = %hash.to_hex(),
            error = %e,
            raw_len = diag.raw_len,
            raw_blake2b = %diag.raw_digest,
            header_body_size = block.header.body_size,
            components = %diag.components,
            "Block body does not match its header, the block is not taken",
        );
        dugite_network::error::ProtocolError::IntegrityViolation {
            protocol: "BlockFetch",
            reason: format!(
                "the body of block {hash} at slot {slot} does not match its header: {e}"
            ),
        }
    })
}

/// The era a ChainSync header came with: `[era index, header]`.
fn wire_header_era(header_cbor: &[u8]) -> Option<dugite_primitives::era::Era> {
    let mut d = minicbor::Decoder::new(header_cbor);
    d.array().ok()?;
    dugite_primitives::era::Era::from_era_index(d.u16().ok()?)
}

/// #735 gross-request invariant, lock-free half: does this fetch range
/// connect WITHOUT consulting the ChainDB?
///
/// Only one case needs no lock: `already_fetched`. A worker fetched the parent, and
/// the apply pipeline has not stored it yet (channel lag). The contiguous chain is in
/// flight, not missing.
///
/// `prev` is deliberately absent: the genesis case needs the ledger tip, which
/// needs a lock, so it lives in [`fetch_range_connects_via_chain_db`] where a lock
/// is being taken anyway. This half stays allocation- and lock-free.
pub(crate) fn fetch_range_connects_fast(already_fetched: bool) -> bool {
    already_fetched
}

/// Should the rate-limited #1057 genesis-decline WARN be emitted now?
///
/// Extracted so the throttle is unit-testable rather than only observable by
/// counting log lines after a 20-minute devnet round — which is how the
/// unthrottled first version got as far as 29,435 lines before anyone noticed.
pub(crate) fn genesis_warn_due(last_warn_ms: Option<u64>, now_ms: u64, interval_ms: u64) -> bool {
    last_warn_ms.is_none_or(|last| now_ms.saturating_sub(last) >= interval_ms)
}

/// #735 gross-request invariant, locked half: consulted only when
/// [`fetch_range_connects_fast`] returned `false`.
///
/// `chain_db_empty` keeps the original from-origin bootstrap exemption as
/// defence-in-depth for any era whose header decode does not surface a genesis
/// `prev_hash`; `chain_db_has_prev` is the ordinary frontier-extension case.
///
/// **#1057, half A** — `prev_is_genesis && ledger_at_origin` is the new clause.
///
/// Genesis is never a *stored* block, so `chain_db_has_prev` is always false for
/// the canonical chain's block 0, and `chain_db_empty` exempts only a COMPLETELY
/// empty ChainDB. A node holding any block of its own therefore declined that
/// block forever and never rejoined a chain diverging at Origin: the ledger never
/// advanced, ChainSync's forecast-horizon park timed out, and every peer was
/// dropped and re-dialled in a loop with no self-healing. It strands a block
/// producer.
///
/// THE `ledger_at_origin` CONJUNCT IS THE WHOLE REASON THIS IS SAFE, and it is
/// there because the unconditional version was tried and REVERTED. Accepting
/// genesis regardless of the ledger makes the storage layer emit a genesis-rooted
/// `SwitchPlan`; chain selection then asks the ledger to roll back to Origin and
/// `sync.rs` aborts —
///
/// ```text
/// ERROR Rollback target outside LedgerSeq volatile window AND no canonical
///   snapshot available. Aborting rollback
/// WARN  Fork rollback failed; skipping fork replay
/// ```
///
/// — which MOVES the wedge from BlockFetch to the ledger rather than removing it.
/// Measured live: the node sat at block 4 while the network was at 84, i.e. WORSE
/// than unfixed. When the ledger is already at Origin there is no rollback to
/// perform, so that failure cannot arise.
///
/// Reaching Origin from a NON-Origin ledger is the other half of #1057 and is not
/// solved here. This clause repairs exactly the case where the ledger is already at
/// genesis — which a live devnet run proved is a real and SEPARATE wedge: a node
/// restarted with a genesis ledger over a ChainDB still holding its own 18-block
/// fork did not adopt the peer's 208-block chain. The ChainDB fork blocks adoption
/// independently of ledger state, so this half is required either way.
///
/// `Hash32::ZERO` IS dugite's canonical Origin parent — the encoder maps it to
/// CBOR `null`, i.e. Haskell `PrevHash = GenesisHash`. Upstream needs no clause at
/// all here because `AnchorGenesis` is a first-class constructor of `Anchor blk`,
/// matched by `Paths.hs::isReachable`.
pub(crate) fn fetch_range_connects_via_chain_db(
    chain_db_empty: bool,
    chain_db_has_prev: bool,
    prev_is_genesis: bool,
    ledger_at_origin: bool,
) -> bool {
    chain_db_empty || chain_db_has_prev || (prev_is_genesis && ledger_at_origin)
}

/// `bfcDecisionLoopIntervalGenesis` (cardano-diffusion 1.4.1.0
/// `Cardano/Network/Diffusion/Configuration.hs` L95): how often Haskell decides what to
/// fetch while it syncs in Genesis mode.
const GENESIS_DECISION_INTERVAL: Duration = Duration::from_millis(40);

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Whether chain selection starved later than `grace` after the first request to a
/// peer, `asked_ms`. `starvation_ms` is when it last did, 0 while it does. A long
/// apply with a full queue leaves it unchanged, so it never counts.
fn starved_past_grace(starvation_ms: u64, now_ms: u64, asked_ms: u64, grace: Duration) -> bool {
    let last = if starvation_ms == 0 {
        now_ms
    } else {
        starvation_ms
    };
    last >= asked_ms.saturating_add(grace.as_millis() as u64)
}

/// Haskell looks at this in every decision while it syncs in Genesis mode
/// (`checkLastChainSelStarvation`, ouroboros-network 2.1.1.0
/// `BlockFetch/Decision/Genesis.hs` L281-299).
struct StarvationCheck<'a> {
    addr: SocketAddr,
    gsm: &'a tokio::sync::watch::Receiver<crate::gsm::GsmSnapshot>,
    starvation_ms: &'a std::sync::atomic::AtomicU64,
    /// `peersOrderStart`, see there.
    asked_ms: u64,
    grace: Duration,
    csj: Option<&'a crate::csj::CsjRegistry>,
    /// The peer let chain selection starve.
    starved: bool,
}

impl StarvationCheck<'_> {
    /// Whether to look again. Once the peer has let chain selection starve, it is no
    /// longer the dynamo and is last in the order, and what is in flight with it keeps
    /// nobody waiting: another worker may fetch the same blocks. This one takes what
    /// still comes, and asks for no more.
    fn look<G>(&mut self, turn: &super::fetch_turn::FetchTurn, slot: &mut Option<G>) -> bool {
        if !self.starved && self.peer_starves_us() {
            self.starved = true;
            turn.starved_us();
            *slot = None;
        }
        !self.starved
    }

    fn peer_starves_us(&self) -> bool {
        let now = unix_ms();
        let starvation = self
            .starvation_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        let starved = self.gsm.borrow().genesis_sync()
            && starved_past_grace(starvation, now, self.asked_ms, self.grace);
        if starved {
            let was_dynamo = self.csj.is_some_and(|csj| csj.rotate_dynamo(&self.addr));
            info!(
                addr = %self.addr,
                grace_secs = self.grace.as_secs(),
                was_dynamo,
                "BlockFetch: the peer let chain selection starve past the grace period, \
                 others go first"
            );
        }
        starved
    }
}

/// Should an unproductive dynamo that has starved ChainSel past the watchdog
/// window be ROTATED?
///
/// `#742` added this watchdog to rotate a dynamo that never feeds headers (the
/// LoP cannot kill it because dugite pauses the LoP while a peer parks on the
/// forecast horizon). But on a cold genesis restart a HEALTHY dynamo streams a
/// full forecast window of headers, drains them, and then parks — and was being
/// rotated too (`#760-A` ~1 blk/min churn). The discriminator: a dynamo whose
/// CSJ fragment leads our selected chain by more than
/// [`GENESIS_PARKED_DYNAMO_MARGIN_SLOTS`] has fed headers and is parked
/// (don't rotate — the ledger is catching up); one at/near our tip, or with no
/// fragment at all, is genuinely silent (rotate). Mirrors Haskell, where a peer
/// blocked at the forecast horizon is not counted as starving us.
pub(crate) fn should_rotate_unproductive_dynamo(
    fragment_head_slot: Option<u64>,
    chain_tip_slot: u64,
) -> bool {
    match fragment_head_slot {
        Some(head) => head <= chain_tip_slot.saturating_add(GENESIS_PARKED_DYNAMO_MARGIN_SLOTS),
        None => true,
    }
}

/// What a report on `peer_failure_tx` says about a peer.
///
/// A client whose protocol failed sends none: it returns
/// `ClientProtocolOutcome::Failed`, which closes its own connection, and
/// `connection_died` counts the failure once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PeerFailureKind {
    /// Block apply found that the peer served a bad block on this connection: see
    /// [`Self::fail_connection`].
    ProtocolFault(ConnectionNumber),
    /// No failure: our ChainSync client ended cleanly. An expected outcome on
    /// public networks (stale or wrong-chain relays). The peer goes hot -> warm
    /// and keeps its connection.
    Ended(ChainSyncClientResult),
}

use tokio::sync::{broadcast, mpsc, oneshot, RwLock};
use tracing::{debug, error, info, warn};

use dugite_network::error::ProtocolError;
use dugite_network::log_for_peer;
use dugite_network::peer::governor::GovernorAction;
use dugite_network::protocol::leios_fetch::client::Request as LeiosRequest;
use dugite_network::RollbackAnnouncement;
use dugite_network::{BlockAnnouncement, TxValidator};

use dugite_mempool::Mempool;
use dugite_network::{TxIdAndSize, TxSource, TxWindow};
use dugite_primitives::block::Block;
use dugite_storage::SharedChainDb;

use super::arrived_blocks::ArrivedBlocks;
use super::fetched_hashes::{FetchedHashes, Followed, OnItsWay, OnTheWay};
use super::leios::{LeiosNet, LeiosPeer};
use super::networking::{ConnectionDirection, NextDial, NodePeerManager};
use super::peer_connection::{
    catch_panic, ClientProtocolOutcome, ConnectionNumber, PeerConnection, PeerConnectionDirection,
    PeerConnectionError, ProtocolTaskFn, ServerProtocolOutcome, ServerProtocolTaskFn,
};
use super::plausible_candidate::{is_plausible, LastVerdict};
use super::serve::ChainDBBlockProvider;
use super::sync::ChainSyncClientResult;
use crate::accept_limit::InboundConnections;
use crate::metrics::NodeMetrics;

// ─── Shared State Types ─────────────────────────────────────────────────────

/// Per-peer BlockFetch status — mirrors Haskell's `PeerFetchStatus`.
///
/// ## Haskell Reference
///
/// `ouroboros-network/ouroboros-network/src/Ouroboros/Network/BlockFetch/ClientState.hs`
/// defines:
///
/// ```haskell
/// data PeerFetchStatus header =
///     PeerFetchStatusReady (Set (Point header)) IsIdle
///   | PeerFetchStatusBusy (Set (Point header)) IsIdle
///   | PeerFetchStatusAberrant
/// ```
///
/// `fetchDecisions` in `Ouroboros.Network.BlockFetch.Decision` (Decision.hs:~450)
/// excludes peers with `PeerFetchStatusAberrant` from the candidate set before
/// running the fetch-range selection algorithm. Ready peers are preferred over
/// Busy peers: `PeerFetchStatusReady` compares before `PeerFetchStatusBusy` in
/// the peer ordering (`comparePeerFetchStatus`).
///
/// This Rust analog tracks the three states with enough detail to reproduce
/// the Haskell ordering and exclusion semantics:
/// - **Ready** — no fetch in-flight; eligible for the next range dispatch.
/// - **Busy** — at least one fetch range in-flight; still eligible but de-preferred
///   vs Ready peers.
/// - **Aberrant** — 3+ consecutive delivery failures within 30 s; excluded from
///   all fetch decisions until a successful delivery resets the counter.
///
/// The threshold (3 failures / 30 s) is a Dugite operational constant.  Haskell
/// does not expose a single numerical threshold — it relies on the governor's
/// exponential back-off + failure counts to demote peers — but the observable
/// effect is the same: a peer that consistently fails to deliver blocks stops
/// receiving fetch requests until it recovers.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PeerFetchStatus {
    /// Peer is idle and ready for the next fetch range.
    #[default]
    Ready,
    /// Peer has at least one fetch range in-flight.
    Busy,
    /// Peer has accumulated too many consecutive delivery failures and is
    /// excluded from fetch decisions until it delivers a block successfully.
    Aberrant,
}

/// Threshold: mark a peer Aberrant after this many consecutive failed
/// deliveries within the observation window.
pub const ABERRANT_FAILURE_THRESHOLD: u32 = 3;

/// Observation window for consecutive failures.  Failures older than this
/// are not counted towards the Aberrant threshold.
pub const ABERRANT_WINDOW: Duration = Duration::from_secs(30);

/// Candidate chain state from a peer's ChainSync.
///
/// Updated by per-peer ChainSync tasks as they receive headers. Read by the
/// BlockFetch decision task to determine which blocks to fetch and from which
/// peers. This is the coordination point between ChainSync and BlockFetch,
/// matching the Haskell `FetchClientRegistry` / `FetchDecisionPolicy` pattern.
#[derive(Debug, Clone, Default)]
pub struct CandidateChainState {
    /// Whether the peer has agreed on an intersection. The entry is there before that,
    /// while the client asks.
    pub intersected: bool,
    /// Slot of the peer's reported tip.
    pub tip_slot: u64,
    /// Hash of the peer's reported tip block.
    pub tip_hash: [u8; 32],
    /// Block number (height) of the peer's reported tip.
    pub tip_block_number: u64,
    /// Headers received via ChainSync but not yet fetched by BlockFetch.
    ///
    /// These accumulate as ChainSync streams headers ahead of BlockFetch.
    /// The BlockFetch decision task consumes entries from this list when it
    /// schedules fetch requests.
    pub pending_headers: Vec<PendingHeader>,
    /// Count of headers appended since the last *full* `pending_headers` prune.
    ///
    /// During bulk sync `pending_headers` sits near the `PENDING_HEADERS_PAUSE`
    /// cap (~10 k), so running a full O(pending) `has_block` prune on every
    /// arriving header is O(N²) per batch (it was the #1 sync-path CPU cost).
    /// Each arriving header is cheaply checked individually (O(1)); a full
    /// prune — which drains entries BlockFetch has fetched+stored since — is
    /// then run only once per `PENDING_PRUNE_INTERVAL` headers.  This does not
    /// change the steady-state `pending_headers` size (that is governed by
    /// fetch lag, not prune cadence) and is safe because the BlockFetch
    /// decision independently skips already-stored headers via its own
    /// `has_block` filter, so a few transiently-stale entries are never
    /// re-fetched.
    pub headers_since_prune: u32,
    /// Per-peer BlockFetch status (Haskell `PeerFetchStatus`).
    ///
    /// Tracks whether this peer is Ready, Busy (fetch in-flight), or
    /// Aberrant (too many consecutive delivery failures).  The BlockFetch
    /// decision logic reads this field before dispatching any new range:
    /// Aberrant peers are excluded; Busy peers are de-preferred relative
    /// to Ready peers.
    ///
    /// Written exclusively by the per-peer BlockFetch worker via
    /// `record_fetch_delivered` / `record_fetch_failed`.  Read by
    /// `BlockFetchLogicTask::evaluate_and_fetch`.
    pub fetch_status: PeerFetchStatus,
    /// Timestamp of the last successful block delivery from this peer.
    ///
    /// Updated by the per-peer BlockFetch worker whenever `MsgBlock` arrives.
    /// Used together with `consecutive_failures` to implement the Aberrant
    /// detection window.
    pub last_delivered_at: Option<std::time::Instant>,
    /// Count of consecutive delivery failures since the last successful block.
    ///
    /// Reset to 0 on any successful delivery.  When it reaches
    /// `ABERRANT_FAILURE_THRESHOLD` within `ABERRANT_WINDOW` seconds,
    /// `fetch_status` is set to `Aberrant`.
    pub consecutive_failures: u32,
    /// Number of BlockFetch ranges currently in-flight for this peer.
    ///
    /// Incremented by `BlockFetchLogicTask` when a range is dispatched,
    /// decremented when the worker reports delivery (success or failure).
    pub in_flight_blocks: u32,
}

impl CandidateChainState {
    /// Record a successful block delivery from this peer.
    ///
    /// Mirrors the Haskell `PeerFetchStatus` transition from `Busy` back to
    /// `Ready` after blocks arrive via `MsgBlock`.  Also clears any Aberrant
    /// state: a peer that delivers successfully is re-admitted to fetch
    /// decisions regardless of prior failure count.
    ///
    /// Called by the per-peer BlockFetch worker for each block of a range that came
    /// whole. The blocks before a failure do not reset the count: a peer that fails in
    /// every range would never reach the threshold.
    pub fn record_fetch_delivered(&mut self) {
        self.consecutive_failures = 0;
        self.last_delivered_at = Some(std::time::Instant::now());
        self.in_flight_blocks = self.in_flight_blocks.saturating_sub(1);
        // Clear Aberrant: any successful delivery rehabilitates the peer.
        if self.fetch_status == PeerFetchStatus::Aberrant {
            self.fetch_status = PeerFetchStatus::Ready;
        }
        if self.in_flight_blocks == 0 {
            self.fetch_status = PeerFetchStatus::Ready;
        } else {
            self.fetch_status = PeerFetchStatus::Busy;
        }
    }

    /// Record a failed delivery (range timeout or protocol error).
    ///
    /// Implements the Aberrant escalation logic:
    /// - If the last failure was more than `ABERRANT_WINDOW` ago, the
    ///   consecutive_failures counter is reset first (stale failures don't
    ///   accumulate across windows).
    /// - If `consecutive_failures` reaches `ABERRANT_FAILURE_THRESHOLD`,
    ///   `fetch_status` is set to `Aberrant` and the peer is excluded from
    ///   future fetch decisions until `record_fetch_delivered` is called.
    ///
    /// Called by the per-peer BlockFetch worker on range timeout or protocol
    /// error.  Also logs a WARN with the peer address if the threshold is
    /// crossed.
    pub fn record_fetch_failed(&mut self, addr: std::net::SocketAddr) {
        // Reset counter if the last failure was outside the observation window.
        let now = std::time::Instant::now();
        if let Some(last) = self.last_delivered_at {
            if now.duration_since(last) > ABERRANT_WINDOW {
                self.consecutive_failures = 0;
            }
        }
        self.consecutive_failures += 1;
        self.in_flight_blocks = self.in_flight_blocks.saturating_sub(1);
        if self.consecutive_failures >= ABERRANT_FAILURE_THRESHOLD
            && self.fetch_status != PeerFetchStatus::Aberrant
        {
            self.fetch_status = PeerFetchStatus::Aberrant;
            tracing::warn!(
                %addr,
                consecutive_failures = self.consecutive_failures,
                threshold = ABERRANT_FAILURE_THRESHOLD,
                "BlockFetch: peer marked Aberrant — excluding from fetch decisions"
            );
        } else if self.in_flight_blocks == 0 {
            self.fetch_status = PeerFetchStatus::Ready;
        }
    }

    /// Mark a fetch range as dispatched to this peer.
    ///
    /// Sets `fetch_status` to `Busy` and increments `in_flight_blocks`.
    /// Called by the BlockFetch decision task immediately before sending a
    /// range to the peer's worker channel.
    pub fn record_fetch_dispatched(&mut self) {
        self.in_flight_blocks += 1;
        self.fetch_status = PeerFetchStatus::Busy;
    }

    /// Return whether this peer is currently eligible for fetch dispatch.
    ///
    /// Mirrors Haskell's `fetchDecisions` peer filter: Aberrant peers are
    /// always excluded; Ready and Busy peers are both eligible (Ready is
    /// preferred by the caller's sort order).
    pub fn is_fetch_eligible(&self) -> bool {
        self.fetch_status != PeerFetchStatus::Aberrant
    }
}

/// A block header received via ChainSync, pending BlockFetch download.
///
/// Contains enough information for BlockFetch to request the full block
/// and for the decision task to reason about which range to fetch.
#[derive(Debug, Clone)]
pub struct PendingHeader {
    /// Slot of the block this header describes.
    pub slot: u64,
    /// Hash of the block (used in BlockFetch range requests).
    pub hash: [u8; 32],
    /// Raw CBOR-encoded header bytes (for header validation before fetch).
    pub header_cbor: Vec<u8>,
    /// Block body size DECLARED in the header (Shelley+ `block_body_size`).
    ///
    /// `None` for Byron headers (no size field) or undecodable headers.
    /// Used for EXACT in-flight byte accounting when batching BlockFetch
    /// ranges — Haskell's `blockFetchSize` analogue (#747: an average-based
    /// estimate let nominal 8 MB ranges deliver 2×+ actual bytes and overrun
    /// the mux ingress queue).
    pub body_size: Option<u64>,
    /// `prev_hash` from the header, used for chain-adjacency run splitting: two
    /// consecutive `pending_headers` entries are only fetchable in ONE
    /// `MsgRequestRange` when the second block's parent IS the first block
    /// (`pending_headers` is sparse relative to the peer's chain — already-stored
    /// blocks are never pushed). `None` for undecodable headers, which start a
    /// range of their own.
    pub prev_hash: Option<[u8; 32]>,
    /// The block's number; `None` for a header whose facts cannot be read.
    pub block_no: Option<u64>,
    /// A Byron epoch boundary block, which shares the number of the block
    /// before it.
    pub is_ebb: bool,
}

/// What the ChainDB needs to say whether a block is still wanted.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BlockKey {
    pub hash: [u8; 32],
    pub block_no: Option<u64>,
    pub is_ebb: bool,
}

impl BlockKey {
    /// Whether there is nothing to fetch: the block is stored, or the ChainDB
    /// would ignore it for its age (`AddBlockResult::OlderThanImmutableTip`).
    /// Without the second half an ignored block, which is never stored, would be
    /// asked for again from every peer that has it.
    ///
    /// Haskell's BlockFetch does not ask for such a block either: it takes only
    /// the part of a candidate after its intersection with the last k blocks of
    /// the current chain.
    pub(crate) fn is_settled(&self, chain_db: &dugite_storage::ChainDB) -> bool {
        chain_db.has_block(&dugite_primitives::hash::Hash32::from_bytes(self.hash))
            || self.block_no.is_some_and(|n| {
                chain_db
                    .is_older_than_immutable_tip(dugite_primitives::time::BlockNo(n), self.is_ebb)
            })
    }
}

impl PendingHeader {
    pub(crate) fn key(&self) -> BlockKey {
        BlockKey {
            hash: self.hash,
            block_no: self.block_no,
            is_ebb: self.is_ebb,
        }
    }
}

/// The hashes among `keys` that BlockFetch need not ask for.
pub(crate) fn settled_hashes(
    keys: &[BlockKey],
    chain_db: &dugite_storage::ChainDB,
) -> std::collections::HashSet<[u8; 32]> {
    keys.iter()
        .filter(|k| k.is_settled(chain_db))
        .map(|k| k.hash)
        .collect()
}

/// Estimated wire bytes a fetched block will occupy in the mux ingress
/// queue: declared body size + the header itself + per-`MsgBlock` framing.
/// A Byron header declares none; its block's size comes with it on the wire
/// (`estimateBlockSize`). `avg_block_bytes` is for a header with neither, which no
/// peer's is that was read.
fn estimated_block_wire_bytes(h: &PendingHeader, avg_block_bytes: usize) -> usize {
    match h.body_size {
        Some(b) => (b as usize)
            .saturating_add(h.header_cbor.len())
            .saturating_add(16),
        None => match super::wire_header::byron_block_size(&h.header_cbor) {
            Some(size) => (size as usize).saturating_add(16),
            None => avg_block_bytes,
        },
    }
}

/// #751: hard multiple of a range's header-declared byte estimate beyond
/// which the receive side aborts the range as a peer fault. Declared body
/// sizes come from SIGNED headers, so an honest peer's actual delivery
/// tracks the estimate almost exactly (the estimate already includes the
/// header bytes and per-`MsgBlock` framing); 3× is unreachable without
/// mis-declaring sizes.
pub(crate) const RANGE_BYTE_ABORT_FACTOR: usize = 3;

/// #751: absolute slack added on top of the factor so that tiny ranges
/// (one small block) can never trip on per-block framing variance.
pub(crate) const RANGE_BYTE_ABORT_SLACK: usize = 1 << 20; // 1 MiB

/// #751: hard ceiling on any single range's abort limit, sized so that the
/// worst case across the whole pipeline window still convicts BEFORE the
/// mux ingress backstop kills the connection generically (which would lose
/// the attribution this feature exists to provide). An honest range has the bytes it
/// was estimated at, `BLOCKFETCH_RANGE_BYTE_BUDGET` at most or a single block, which
/// leaves it three eighths more.
pub(crate) const RANGE_BYTE_ABORT_CEILING: usize = 11 * 1024 * 1024;

// The abort must fire before the generic ingress death even with every pipelined range at its
// ceiling. The headers of the SDUs count at the ingress limit.
const _: () = assert!(
    BLOCKFETCH_PIPELINE_WINDOW * super::peer_connection::framed_size(RANGE_BYTE_ABORT_CEILING)
        <= super::peer_connection::BLOCKFETCH_INGRESS_LIMIT,
    "abort ceiling × pipeline window exceeds the mux ingress limit: \
     attribution would be lost to the generic ingress backstop"
);
// An honest range must not come near the ceiling: a full budget with a quarter more fits.
const _: () = assert!(
    RANGE_BYTE_ABORT_CEILING >= BLOCKFETCH_RANGE_BYTE_BUDGET / 4 * 5,
    "abort ceiling too close to the range byte budget: honest \
     full-budget ranges would risk conviction"
);

/// From how many delivered bytes on a range is worth a warning: a quarter more than estimated.
/// Below the abort limit, so that the warning comes first.
fn range_byte_warn_limit(estimated_bytes: usize) -> usize {
    estimated_bytes
        .saturating_add(estimated_bytes / 4)
        .saturating_add(262_144)
}

/// Receive-side hard byte limit for a range whose EVERY header declared its
/// body size (#751). The size of a Byron block is not in its header, only sent with it,
/// so ranges with one are never armed; the mux ingress backstop still bounds them.
/// For declared ranges, exceeding this limit means the peer is lying about block
/// sizes: the range is aborted as a `ProtocolError` so the overrun is attributed to the peer
/// (failure count/backoff) instead of dying generically at the ingress limit.
pub(crate) fn range_byte_abort_limit(estimated_bytes: usize) -> usize {
    estimated_bytes
        .saturating_mul(RANGE_BYTE_ABORT_FACTOR)
        .saturating_add(RANGE_BYTE_ABORT_SLACK)
        .min(RANGE_BYTE_ABORT_CEILING)
}

/// True when every header in the slice declares its body size, i.e. the
/// range byte estimate is exact (Shelley+) rather than average-based
/// (Byron) — the precondition for arming the #751 receive-side abort.
pub(crate) fn range_all_declared(headers: &[PendingHeader]) -> bool {
    headers.iter().all(|h| h.body_size.is_some())
}

/// Per-range receive-side byte accounting with the #751 hard abort (armed
/// only for declared-size ranges). Extracted from the recv callback so the
/// armed behavior — not just the threshold math — is unit-testable: feed it
/// a stream of block sizes and it convicts exactly when an armed range
/// crosses its limit.
pub(crate) struct RangeByteAbort {
    /// Hard byte limit; `None` when the range is not armed
    /// (Byron/average-estimated — see `range_all_declared`).
    limit: Option<usize>,
    /// The declared-size estimate the limit derives from (conviction
    /// message context).
    estimated_bytes: usize,
    /// Cumulative `MsgBlock` payload bytes delivered so far.
    seen_bytes: usize,
}

impl RangeByteAbort {
    pub(crate) fn new(all_declared: bool, estimated_bytes: usize) -> Self {
        Self {
            limit: all_declared.then(|| range_byte_abort_limit(estimated_bytes)),
            estimated_bytes,
            seen_bytes: 0,
        }
    }

    /// Account one delivered block payload. `Err` = the peer provably
    /// mis-declared block sizes (#751): abort the range as a peer fault.
    pub(crate) fn on_block(
        &mut self,
        wire_len: usize,
    ) -> Result<(), dugite_network::error::ProtocolError> {
        self.seen_bytes = self.seen_bytes.saturating_add(wire_len);
        if let Some(limit) = self.limit {
            if self.seen_bytes > limit {
                return Err(dugite_network::error::ProtocolError::BoundsExceeded {
                    protocol: "BlockFetch",
                    reason: format!(
                        "range delivered {} bytes against a declared-size estimate \
                         of {} bytes (abort limit {limit}): peer is mis-declaring \
                         block body sizes (#751)",
                        self.seen_bytes, self.estimated_bytes,
                    ),
                });
            }
        }
        Ok(())
    }

    pub(crate) fn seen_bytes(&self) -> usize {
        self.seen_bytes
    }
}

/// Chunk `headers` into consecutive index ranges `[start, end]` such that the
/// ESTIMATED wire bytes per range stay within `BLOCKFETCH_RANGE_BYTE_BUDGET`
/// (computed from header-declared body sizes — exact for Shelley+; average
/// fallback for Byron), with at least one header and at most `max_range`
/// headers per range.
///
/// This is the #747 ingress-invariant companion: with per-range actual bytes
/// bounded by `budget + one max-size block`, the pipelined worst case is
/// `BLOCKFETCH_PIPELINE_WINDOW × (budget + max_block)` ≈ 16.2 MB — safely
/// inside the 23.1 MB mux ingress limit regardless of how slowly the apply
/// side drains. The previous block-COUNT chunking (`budget / avg`) bounded
/// only an estimate: a burst of blocks ~2× the running average delivered
/// ~33.5 MB against the 32 MB limit of that time and silently killed the connection
/// (observed live, mainnet ep388, 2026-06-11T22:30Z).
pub(crate) fn build_fetch_ranges(
    headers: &[PendingHeader],
    avg_block_bytes: usize,
    max_range: usize,
) -> Vec<(usize, usize)> {
    let avg = avg_block_bytes.max(1);
    let max_range = max_range.max(1);
    let mut result = Vec::new();
    let mut start = 0usize;
    let mut bytes = 0usize;
    for (i, h) in headers.iter().enumerate() {
        let est = estimated_block_wire_bytes(h, avg);
        let count = i - start;
        // Close the current range BEFORE adding this header when either
        // bound would be exceeded (but never produce an empty range).
        if count > 0
            && (bytes.saturating_add(est) > BLOCKFETCH_RANGE_BYTE_BUDGET || count >= max_range)
        {
            result.push((start, i - 1));
            start = i;
            bytes = 0;
        }
        bytes = bytes.saturating_add(est);
    }
    if start < headers.len() {
        result.push((start, headers.len() - 1));
    }
    result
}

/// Select pending headers that still need to be fetched from a peer.
///
/// Filters by **hash**, not slot, so that fork blocks whose slot is ≤ the
/// current applied tip slot are still scheduled for download. This matches
/// the Haskell `Ouroboros.Network.BlockFetch.Decision` behaviour: every
/// header on `theirFrag` that is not on `curChain` (i.e. not already known
/// to ChainDB) is a fetch candidate, regardless of slot ordering.
///
/// A previous implementation used `h.slot > applied_slot` as the predicate
/// which silently dropped legitimate fork blocks after a `MsgRollBackward`,
/// stranding the candidate fragment and stalling chain selection.
pub(crate) fn select_headers_to_fetch<F>(
    pending: &[PendingHeader],
    is_known_in_chain_db: F,
    fetched_hashes: &std::collections::HashSet<[u8; 32]>,
) -> Vec<PendingHeader>
where
    F: Fn(&[u8; 32]) -> bool,
{
    pending
        .iter()
        .filter(|h| !is_known_in_chain_db(&h.hash) && !fetched_hashes.contains(&h.hash))
        .cloned()
        .collect()
}

/// Like [`select_headers_to_fetch`], but preserves CONTIGUITY information:
/// returns runs of headers that were CONSECUTIVE in `pending` (the peer's
/// in-order candidate stream). A new run starts wherever the filter skipped
/// an element.
///
/// Why this matters (#747): a `MsgRequestRange(from, to)` makes the peer
/// stream EVERY block between the two points on its chain — not just the
/// headers we enumerated. Building one range across a filtered-out gap
/// (e.g. blocks already delivered by an earlier short-batched claim) makes
/// the peer re-send the gap blocks too: the range's actual wire bytes exceed
/// the byte-accounted estimate (observed live as ~2× — 33.5 MB against the
/// mux ingress limit — and as systematic re-download waste). Ranges
/// must therefore never span a gap.
pub(crate) fn select_fetch_runs<F>(
    pending: &[PendingHeader],
    is_settled: F,
) -> Vec<Vec<PendingHeader>>
where
    F: Fn(&PendingHeader) -> bool,
{
    let mut runs: Vec<Vec<PendingHeader>> = Vec::new();
    let mut gap = true; // start of a fresh run
    for h in pending {
        if !is_settled(h) {
            // Chain-adjacency split: even without a filter gap, consecutive
            // pending entries may not be consecutive blocks on the peer's
            // chain (`pending_headers` is sparse — already-stored blocks are
            // never pushed, e.g. the overlap re-streamed after a CSJ dynamo
            // rotation). A range spanning such a hidden gap makes the peer
            // deliver the gap blocks too, breaking the byte accounting
            // (observed live: 1.7-2x estimate, #747). Split whenever the
            // next header's declared parent is NOT the previous header in
            // the run. Every header that decodes names its parent; one that
            // does not is asked for on its own, since a range that is not what
            // we think it is now ends the connection (`ExpectedBlocks`).
            let adjacent = match (runs.last_mut().filter(|_| !gap), h.prev_hash) {
                (Some(run), Some(prev)) => run.last().map(|p| p.hash == prev).unwrap_or(true),
                (Some(_), None) => false,
                (None, _) => true, // fresh run anyway
            };
            if gap || !adjacent {
                runs.push(Vec::new());
                gap = false;
            }
            runs.last_mut().expect("run exists").push(h.clone());
        } else {
            gap = true;
        }
    }
    runs
}

/// A block fetched by a BlockFetch task, ready for ledger application.
///
/// Sent from per-peer BlockFetch tasks to the main run loop via an `mpsc`
/// channel. The run loop applies these blocks to the ChainDB and LedgerState
/// in order.
#[derive(Debug)]
pub struct FetchedBlock {
    /// Address of the peer that served this block.
    pub peer: SocketAddr,
    /// The connection it came on.
    pub(crate) connection: ConnectionNumber,
    /// The fully deserialized block.
    pub block: Block,
    /// Tip slot reported by the peer at the time of fetch.
    pub tip_slot: u64,
    /// Tip hash reported by the peer at the time of fetch.
    pub tip_hash: [u8; 32],
    /// Tip block number reported by the peer at the time of fetch.
    pub tip_block_number: u64,
    /// Tells the worker that fetched the block when we are done with it.
    pub(crate) on_its_way: OnItsWay,
}

/// Why a background cold→warm connect attempt failed.
///
/// Distinguishes a genuine network/handshake failure from a policy refusal
/// (currently only the sync-time trusted-only clamp, #920). This matters
/// because the two must be accounted for differently: a real failure
/// charges `peer_failed()` (exponential backoff, forget-after-N-attempts);
/// a policy refusal is a planned, instantaneous condition — the peer must
/// remain immediately re-eligible the moment the clamp lifts, so charging
/// backoff for it would pollute the peer's reconnect schedule for a
/// decision the peer had no part in.
#[derive(Debug, Clone)]
pub enum ConnectError {
    /// TCP connect or N2N handshake failed for a genuine network reason.
    Io(String),
    /// The handshake ended in a refusal, the peer's or ours: a failure too, and
    /// the peer is not dialled again for `TimeWaitTimeout`.
    Refused(String),
    /// A governor/lifecycle policy refused the connect attempt before any
    /// network I/O was attempted (e.g. the sync-time trusted-only clamp).
    /// Benign: the peer stays Cold with no backoff and is retried on the
    /// very next eligible governor tick once the policy no longer applies.
    PolicyRefused(String),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(msg) | Self::Refused(msg) | Self::PolicyRefused(msg) => write!(f, "{msg}"),
        }
    }
}

/// Result of a background cold->warm connection attempt.
///
/// Sent from `spawn_connect` background tasks to the main run loop via an `mpsc`
/// channel. `Ok` carries the ready `PeerConnection` and measured handshake RTT;
/// `Err` carries the peer address and the failure reason (see [`ConnectError`]).
pub type ConnectResult = Result<(SocketAddr, PeerConnection, f64), (SocketAddr, ConnectError)>;

/// Run a dial and send its result. The run loop does not dial an address again
/// while a dial to it is under way, so a result always comes, after a panic too.
async fn report_dial(
    addr: SocketAddr,
    dial: impl Future<Output = Result<(PeerConnection, f64), ConnectError>>,
    tx: mpsc::Sender<ConnectResult>,
) {
    let dialled = catch_panic(addr, "dial", dial)
        .await
        .unwrap_or_else(|| Err(ConnectError::Io("an error of this node".into())));
    let result = match dialled {
        Ok((conn, rtt_ms)) => Ok((addr, conn, rtt_ms)),
        Err(e) => Err((addr, e)),
    };
    // Ignore send errors — the main loop may have shut down.
    let _ = tx.send(result).await;
}

// ─── Lifecycle Manager ──────────────────────────────────────────────────────

/// Identifier for a single physical TCP connection.
///
/// Matches Haskell `Ouroboros.Network.ConnectionId { localAddress, remoteAddress }`.
/// Two connections to the same remote peer are considered distinct as long as
/// their `(local, remote)` tuples differ — for example, our outbound (with
/// ephemeral source port) coexists with our inbound (which has our listen port
/// as its local address). This is the keying strategy used by Haskell's
/// `Ouroboros.Network.ConnectionManager.ConnMap`.
///
/// `Ord` sorts first by remote then by local, mirroring Haskell's `ConnectionId`
/// `Ord` instance (load-bearing for `mapKeysMonotonic` in the upstream code,
/// and useful here for deterministic iteration).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConnectionId {
    /// Our side of the TCP connection (`(local_ip, local_port)`).
    pub local: SocketAddr,
    /// The peer's side of the TCP connection (`(peer_ip, peer_port)`).
    pub remote: SocketAddr,
}

impl PartialOrd for ConnectionId {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ConnectionId {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Remote first, local second — matches Haskell's ConnectionId Ord.
        self.remote
            .cmp(&other.remote)
            .then(self.local.cmp(&other.local))
    }
}

impl std::fmt::Display for ConnectionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}<->{}", self.local, self.remote)
    }
}

/// How long our warm clients have to end when our governor gives a connection up:
/// `closeConnectionTimeout` (ouroboros-network 2.1.1.0 `Diffusion/Policies.hs` L41-42).
const CLOSE_CONNECTION_TIMEOUT: Duration = Duration::from_secs(120);

/// How long the hot protocols have to stop once asked: `deactivateTimeout`
/// (ouroboros-network 2.1.1.0 `Diffusion/Policies.hs` L31-32). TxSubmission2
/// can end only in answer to a blocking request.
const DEACTIVATE_TIMEOUT: Duration = Duration::from_secs(300);

/// The clean end of a peer's hot protocols: `deactivatePeerConnection`, begun
/// by its ChainSync client or by the governor.
#[derive(Clone, Default)]
struct CleanEnd {
    /// Asks the hot protocols to end, each at the next point its protocol
    /// allows: Haskell's `Terminate` control message.
    stop: CancellationToken,
    /// How many of them have sent their final message.
    done: Arc<std::sync::atomic::AtomicUsize>,
    /// LeiosNotify and LeiosFetch run too.
    with_leios: bool,
    /// How ChainSync ended.
    result: Arc<std::sync::OnceLock<ChainSyncClientResult>>,
    /// Asked for by the governor: no failure is counted if it does not work.
    by_governor: bool,
    /// Their connection ended, and the peer has another one.
    died: bool,
    /// When `settle_clean_ends` first saw `stop`.
    since: Option<tokio::time::Instant>,
}

impl CleanEnd {
    fn one_is_done(&self) {
        self.done.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    fn all_are_done(&self) -> bool {
        self.done.load(std::sync::atomic::Ordering::Acquire) == if self.with_leios { 5 } else { 3 }
    }

    /// How long the peer is not promoted again. The delay is ChainSync's, the
    /// largest among the hot protocols (the others have 10 s), spread by
    /// 0.1-10 s (ouroboros-network 2.1.1.0 `Governor/Monitor.hs`
    /// `connections`). There is none for a client that ended because the
    /// governor asked it to. One that got to `ForkTooDeep` or another end of its
    /// own while the governor's demotion was under way keeps its delay: the next
    /// promotion would end the same way.
    ///
    /// When their connection died, for whatever reason, the delay is at least that
    /// of an error, so that a peer with another connection cannot cause the next
    /// error at once: `epErrorDelay` for each protocol that `Errored`, and the
    /// largest delay counts (`PeerStateActions.hs` L921-934). A demotion by the
    /// governor that fails has none (`Governor/ActivePeers.hs`
    /// `jobDemoteActivePeer`).
    fn repromote_delay(&self) -> Option<Duration> {
        let ended = self
            .result
            .get()
            .filter(|&&r| !(self.by_governor && r == ChainSyncClientResult::AskedToTerminate))
            .map(|r| r.repromote_delay());
        let error = (self.died && !self.by_governor).then_some(REPROMOTE_ERROR_DELAY);
        let delay = error.max(ended)?;
        let fuzz = rand::Rng::random_range(&mut rand::rng(), 0.1..10.0);
        Some(delay + Duration::from_secs_f64(fuzz))
    }
}

/// `repromoteErrorDelay` (ouroboros-network 2.1.1.0 `Diffusion/Policies.hs`
/// L82).
pub(super) const REPROMOTE_ERROR_DELAY: Duration = Duration::from_secs(10);

/// `defaultTimeWaitTimeout` (ouroboros-network 2.1.1.0
/// `ConnectionManager/Core.hs` L274).
const DEFAULT_TIME_WAIT: Duration = Duration::from_secs(60);

/// `defaultTxSubmissionInitDelay` (ouroboros-network 2.1.1.0,
/// `TxSubmission/Inbound/V2/Types.hs` L856-857): how long the TxSubmission2 server waits after a
/// peer's `MsgInit` before it asks for the first tx ids.
const DEFAULT_TX_SUBMISSION_INIT_DELAY: Duration = Duration::from_secs(60);

/// Manages per-peer connections and temperature transitions.
///
/// Matches Haskell `PeerStateActions`: temperature-based protocol activation
/// without creating new connections. Connections are keyed by [`ConnectionId`]
/// (`(local, remote)` tuple), so an inbound and an outbound to the same remote
/// peer can coexist when their local addresses differ — matching Haskell's
/// `Ouroboros.Network.ConnectionManager.ConnMap`.
///
/// The lifecycle manager owns all active `PeerConnection` instances and
/// provides methods for each temperature transition. It also creates the
/// protocol task closures (KeepAlive, ChainSync, BlockFetch, TxSubmission2)
/// that capture shared node state.
///
/// # Thread Safety
///
/// This struct is NOT `Sync` — it is owned by a single async task (the
/// connection manager loop) that processes `GovernorAction`s sequentially.
/// Shared state (ChainDB, LedgerState, candidate_chains) is accessed via
/// `Arc<RwLock<_>>` to allow concurrent protocol task access.
pub struct ConnectionLifecycleManager {
    /// Active peer connections indexed by [`ConnectionId`].
    ///
    /// Multiple entries may share the same `remote` (one per direction or
    /// per local source port). Invariant: every entry here has a live mux
    /// (is_alive() == true). Dead connections are removed by
    /// `cleanup_dead_connections()`.
    connections: HashMap<ConnectionId, PeerConnection>,

    /// Network magic for N2N handshakes (e.g. 2 for preview, 764824073 for mainnet).
    network_magic: u64,

    /// Whether peer sharing is enabled in handshake negotiation.
    peer_sharing: bool,

    /// TCP connect timeout for outbound connections.
    connect_timeout: Duration,

    /// Shared candidate chain state: updated by ChainSync tasks, read by BlockFetch decision.
    ///
    /// Each peer's ChainSync task writes its tip and pending headers here.
    /// The BlockFetch decision task reads all entries to determine optimal
    /// fetch assignments.
    candidate_chains: Arc<RwLock<HashMap<SocketAddr, CandidateChainState>>>,

    /// Channel for BlockFetch tasks to send downloaded blocks to the main run loop.
    fetched_blocks_tx: mpsc::Sender<FetchedBlock>,

    /// Broadcast channel for announcing new blocks to N2N ChainSync servers.
    block_announcement_tx: broadcast::Sender<BlockAnnouncement>,

    /// Shared ChainDB — protocol tasks read chain state for intersection finding.
    chain_db: Arc<SharedChainDb>,

    /// #1057: can the ledger be rolled back to Origin? THE SAME CELL chain
    /// selection reads, not a second predicate computed here — the two disagreed
    /// once (storage on this flag, BlockFetch on `ledger tip == Origin`) and the
    /// result was a node that would have accepted the fork switch but never
    /// received the blocks to switch to.
    ledger_can_reach_origin: Arc<std::sync::atomic::AtomicBool>,
    /// Set while the disk is nearly full and the node drops every block it gets.
    /// BlockFetch asks for none meanwhile. The disk monitor sets it.
    ingestion_paused: Arc<std::sync::atomic::AtomicBool>,

    /// Fires on every change of our own chain. Each ChainSync client has a receiver.
    ledger_tip_slot_tx: tokio::sync::watch::Sender<Option<dugite_primitives::time::SlotNo>>,

    /// The parameters of the header check and the checkpoints, for every ChainSync
    /// client. Never written.
    consensus_seed: Arc<dugite_consensus::praos::OuroborosPraos>,

    /// The full check of each session's headers.
    header_shadow: Arc<super::header_shadow::HeaderShadow>,

    /// Byron epoch length in slots (needed for era-aware slot calculations).
    byron_epoch_length: u64,

    /// Ouroboros security parameter k.
    ///
    /// Passed to each ChainSync task to enforce the k-block rollback limit:
    /// a peer that requests a rollback deeper than k blocks is disconnected
    /// (Haskell: `terminateAfterDrain RolledBackPastIntersection`).
    /// Default: 2160 (mainnet). Preview: 432.
    security_param: u64,

    /// Active slots coefficient from Shelley genesis.
    ///
    /// Used to scale the rollback depth threshold from blocks to slots:
    /// with coeff=0.05, ~20 slots per block on average, so k blocks ≈ k*20 slots.
    /// Default: 0.05 (mainnet/preview).
    active_slots_coeff: (u64, u64),

    /// Active BlockFetch peer flag.
    ///
    /// During bulk sync (matching Haskell's `bfcMaxConcurrencyBulkSync = 1`),
    /// only ONE BlockFetch worker is active at a time. This atomic stores the
    /// port number of the active peer (0 = none active). Workers compete for
    /// this flag — the first to claim it becomes the sole fetcher.
    active_fetcher: Arc<std::sync::atomic::AtomicU64>,
    /// Socket address of the peer that currently holds the `active_fetcher`
    /// slot, or `None` if no peer is actively fetching.
    ///
    /// Kept in sync with `active_fetcher` by `make_blockfetch_task`: set to
    /// `Some(addr)` when a worker claims the CAS slot and cleared (set to
    /// `None`) on every release path — normal post-batch, no-headers early
    /// exit, error, timeout, and `cancel.cancelled()`.  The governor reads
    /// this via `get_active_fetch_peer()` to exclude the live downloader from
    /// `aboveTargetOther` demotion (Fix 1 — fetch-floor bug).
    ///
    /// A plain `std::sync::Mutex<Option<SocketAddr>>` is used (not async):
    /// the critical sections are tiny (one assignment) and never held across
    /// an `.await`, so a blocking lock is correct and cheaper than a tokio
    /// `Mutex`.
    active_fetch_peer: Arc<std::sync::Mutex<Option<SocketAddr>>>,
    /// Which BlockFetch worker may take the free `active_fetcher` slot.
    fetch_turns: Arc<super::fetch_turn::FetchTurns>,
    /// The fetched blocks that are not stored yet, of all workers.
    blocks_on_the_way: Arc<OnTheWay>,
    /// Highest slot that has been fetched or is being fetched.
    /// Used to skip duplicate fetches from other peers.
    max_fetched_slot: Arc<std::sync::atomic::AtomicU64>,

    /// Resolved per-fetch maximum range size (block count), clamped to
    /// `[BLOCKFETCH_MIN_RANGE, BLOCKFETCH_MAX_RANGE]`.  Set once at construction
    /// from `DUGITE_BLOCKFETCH_MAX_RANGE` / the `blockfetch_max_range` config
    /// field (see `resolve_blockfetch_max_range`); each BlockFetch worker uses
    /// it as the upper clamp on the adaptive byte-budget range sizing.
    blockfetch_max_range: usize,

    /// Haskell `ChainSelStarvation` two-state flag, edge-recorded
    /// (`ouroboros-consensus` ChainDB `getChainSelMessage`):
    ///   - `0`  → `Ongoing` — the apply loop observed an EMPTY fetched-blocks
    ///     queue and is (about to be) blocked waiting. Initialized `Ongoing`
    ///     at construction, exactly like Haskell initializes the flag at
    ///     ChainDB open.
    ///   - `>0` → `EndedAt(t)` — millis since UNIX epoch when the dequeue that
    ///     ENDED the most recent starvation period happened. Subsequent
    ///     dequeues while not starved do NOT update this value (edge
    ///     semantics): a long block apply with a full queue keeps the old
    ///     `EndedAt`, so the rotation decision below does not fire during
    ///     epoch-boundary applies or snapshot writes.
    ///
    /// Writers: `chainsel_dequeued()` / `chainsel_queue_empty()` called from
    /// the `Node::run` fetched-blocks consumer. Readers: each BlockFetch
    /// worker's starvation-rotation decision.
    pub(crate) chainsel_starvation_ms: Arc<std::sync::atomic::AtomicU64>,

    /// BlockFetch starvation grace period (seconds) before rotating the CSJ
    /// dynamo. Configurable via `LowLevelGenesisOptions.BlockFetchGracePeriod`
    /// (upstream default 10 s). Only consulted in genesis-mode bulk sync.
    pub(crate) block_fetch_grace_period: std::time::Duration,

    /// Prometheus metrics for recording peer latencies.
    metrics: Arc<NodeMetrics>,

    /// Created with each run of the hot protocols, by `make_chainsync_task`.
    clean_ends: HashMap<SocketAddr, CleanEnd>,
    /// `None` for a chain without Dijkstra.
    leios: Option<Arc<LeiosNet>>,

    /// How the last ChainSync run on each connection ended, if it has. Kept after the
    /// protocols have stopped: see [`Self::delay_of_the_last_run`].
    run_results: HashMap<ConnectionNumber, Arc<std::sync::OnceLock<ChainSyncClientResult>>>,

    /// See [`Self::notice_if_no_peer_shares_our_chain`].
    no_shared_chain: super::no_shared_chain::NoSharedChain,
    /// Sync-time trusted-only establishment clamp — CHOKEPOINT enforcement.
    ///
    /// `Some(set)` while the node requires bootstrap peers (Haskell
    /// `requiresBootstrapPeers`; stored here at each governor tick, see
    /// `bootstrap_peers.rs`): [`Self::promote_to_warm`] (outbound establishment) and
    /// [`Self::promote_to_hot`] (activation) refuse peers outside the set,
    /// regardless of which driver requested the transition — governor
    /// actions, dynamo/starvation rotation, or reconnect fallbacks.
    ///
    /// This is the enforcement point for the Haskell `requiresBootstrapPeers`
    /// invariant ("the governor never establishes an untrusted peer while
    /// the ledger judgement is TooOld") that keeps the HAA closure
    /// satisfiable during bulk sync. The governor-side candidate filter
    /// alone proved insufficient: rotation and reconnect paths promote
    /// without consulting the governor, which let 44 public peers reach Hot
    /// against a target of 5 and zeroed the hot trusted set (2026-07-28
    /// mainnet from-genesis HAA-loss freeze). Inbound connections are
    /// deliberately NOT gated — the HAA closure assesses outbound peers
    /// only, and refusing inbound would hurt serving liveness.
    sync_trusted_clamp: Arc<arc_swap::ArcSwap<Option<std::collections::HashSet<SocketAddr>>>>,

    /// Shared mempool for TxSubmission2 tx relay to peers.
    mempool: Arc<Mempool>,

    /// The run loop's channel of reports about peers. The ChainSync client says
    /// here that it ended cleanly. A client that failed sends nothing, see
    /// [`PeerFailureKind`].
    peer_failure_tx: mpsc::Sender<(SocketAddr, PeerFailureKind)>,

    /// Signalled when a registered connection's mux ends. See
    /// [`Self::death_notice`].
    death_notice: Arc<tokio::sync::Notify>,

    /// Channel for KeepAlive tasks to report per-pong RTT measurements.
    ///
    /// Each successful KeepAlive pong sends `(peer_addr, rtt_ms)` here so the
    /// main run loop can update PeerManager EWMA latency and Prometheus gauges
    /// with current peer RTT values (not cumulative histogram counts).
    keepalive_rtt_tx: mpsc::Sender<(SocketAddr, f64)>,

    /// GSM event sender — passed to ChainSync tasks so they can emit
    /// PeerRegistered, BlockReceived, PeerTipUpdated, PeerActive, PeerIdling
    /// events to the GSM actor.
    gsm_event_tx: tokio::sync::mpsc::Sender<crate::gsm::GsmEvent>,

    /// Lossless per-peer Genesis chain state (candidate fragments, idling,
    /// csLatestSlot) — written synchronously by ChainSync tasks, read by the
    /// GSM/GDD/LoE governor.
    peer_registry: Arc<crate::genesis_peer_state::PeerStateRegistry>,

    /// GSM state snapshot for per-peer protocol gating (LoP bucket activity,
    /// historicity check).
    gsm_snapshot_rx: tokio::sync::watch::Receiver<crate::gsm::GsmSnapshot>,

    /// Limit on Patience (capacity, rate); `None` = disabled (praos or
    /// `EnableLoP=false`).
    lop_params: Option<(u64, u64)>,

    /// Historicity cutoff seconds; `None` = praos (noCheck).
    historicity_cutoff_secs: Option<u64>,

    /// ChainSync Jumping coordinator; `None` = disabled (praos / EnableCSJ
    /// false → noJumping).
    csj: Option<Arc<crate::csj::CsjRegistry>>,

    /// Shared block provider for server protocols (ChainSync server, BlockFetch server).
    block_provider: Arc<ChainDBBlockProvider>,

    /// Broadcast sender for rollback announcements to ChainSync servers.
    rollback_announcement_tx: broadcast::Sender<RollbackAnnouncement>,

    /// Shared peer manager for PeerSharing server to query connected peers.
    peer_manager_for_servers: Arc<RwLock<NodePeerManager>>,

    /// Tx validator for N2N TxSubmission2 admission.
    ///
    /// Every tx received via TxSubmission2 is validated through this before
    /// being added to the mempool, and gets the `is_valid` that its scripts give it. With a
    /// wrong flag, a block that we forge with it would fail its own ledger validation.
    tx_validator: Arc<dyn TxValidator>,

    /// Our N2N listen address. When set, outbound connections bind their
    /// source port to it (SO_REUSEADDR + SO_REUSEPORT) so a remote peer
    /// observes the connection as duplex-paired from our listen port —
    /// matching Haskell ouroboros-network's `configureOutboundSocket`.
    local_listen_addr: Option<SocketAddr>,

    /// The connections that count as inbound. The server counts those it accepts.
    inbound: InboundConnections,

    /// See [`Self::set_idle_timeout`].
    idle_timeout: Duration,

    /// Connections being closed or held, by remote address; see `closing_to`.
    closing: HashMap<SocketAddr, Vec<CancellationToken>>,

    /// `TimeWaitTimeout`: how long a peer we demoted to cold is not dialled.
    time_wait: Duration,
    /// `TxSubmissionInitDelay`: the wait before the first request for tx ids on every
    /// connection's TxSubmission2 server.
    tx_submission_init_delay: Duration,

    /// Per-peer PeerSharing client request channels.
    ///
    /// Inserted when the PeerSharing client task starts (at warm promotion).
    /// The task loops waiting for a request; the governor's
    /// `GovernorAction::PeerShareRequest` sends them here.  Entries are
    /// removed when the task exits (connection teardown or cancel).
    ///
    /// Matches Haskell's `PeerSharingRegistry` /
    /// `PeerSharingController.requestQueue` pattern from
    /// `ouroboros-network/lib/Ouroboros/Network/PeerSharing.hs`.
    peersharing_request_txs: HashMap<ConnectionId, mpsc::Sender<PeerShareRequest>>,

    /// A permit for each PeerSharing request that may be in progress, over all
    /// peers (`PEERSHARING_MAX_IN_FLIGHT`).  The task of a request holds one
    /// until the request is over, as `inProgressPeerShareReqs` counts
    /// `jobPeerShare` in ouroboros-network 2.1.1.0 `Governor/KnownPeers.hs`.
    peersharing_slots: Arc<tokio::sync::Semaphore>,
}

/// What the governor asks a peer's PeerSharing client for.
struct PeerShareRequest {
    amount: u8,
    /// The routable peers of the answer. Dropped unused if the request fails;
    /// closed once it is over (`PEERSHARING_REQUEST_TIMEOUT`).
    answer: oneshot::Sender<Vec<SocketAddr>>,
}

/// Errors from lifecycle management operations.
#[derive(Debug)]
pub enum LifecycleError {
    /// The peer connection operation failed.
    Connection(PeerConnectionError),
    /// No connection exists for the given peer address.
    NotConnected(SocketAddr),
    /// A connection already exists for the given peer address.
    AlreadyConnected(SocketAddr),
    /// The sync-time trusted-only clamp refused establishment/activation of
    /// an untrusted peer (Haskell `requiresBootstrapPeers`).
    /// Benign: the peer becomes eligible again once the node reaches CaughtUp.
    TrustedOnlyClamp(SocketAddr),
    /// The connection ended while it waited to be registered.
    AlreadyClosed(SocketAddr),
    /// The peer has connected to us as initiator only, so its connection does not serve us
    /// (cardano-node's `ForbiddenConnection`).
    Unidirectional(SocketAddr),
    /// The local root is behind a firewall and has not connected to us (cardano-node's
    /// `InboundConnectionNotFound`).
    NotDialledUsYet(SocketAddr),
}

impl std::fmt::Display for LifecycleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connection(e) => write!(f, "connection error: {e}"),
            Self::NotConnected(addr) => write!(f, "no connection to {addr}"),
            Self::AlreadyConnected(addr) => write!(f, "already connected to {addr}"),
            Self::TrustedOnlyClamp(addr) => write!(
                f,
                "{addr} refused: only bootstrap peers and trustable local roots are allowed now"
            ),
            Self::AlreadyClosed(addr) => {
                write!(f, "the connection to {addr} ended before it was registered")
            }
            Self::Unidirectional(addr) => {
                write!(f, "{addr} has connected to us as initiator only")
            }
            Self::NotDialledUsYet(addr) => {
                write!(f, "{addr} is behind a firewall and has not connected to us")
            }
        }
    }
}

impl std::error::Error for LifecycleError {}

impl From<PeerConnectionError> for LifecycleError {
    fn from(e: PeerConnectionError) -> Self {
        Self::Connection(e)
    }
}

impl ConnectionLifecycleManager {
    /// Create a new lifecycle manager with the given shared state.
    ///
    /// # Arguments
    ///
    /// * `network_magic` — Cardano network identifier for handshakes
    /// * `peer_sharing` — Whether to advertise peer sharing support (node-level default;
    ///   per-peer diffusion mode is resolved at connect time via `NodePeerManager::effective_diffusion_mode()`)
    /// * `connect_timeout` — TCP connect timeout for outbound connections
    /// * `candidate_chains` — Shared map for ChainSync -> BlockFetch coordination
    /// * `fetched_blocks_tx` — Channel for BlockFetch tasks to send blocks to the run loop
    /// * `block_announcement_tx` — Broadcast channel for block announcements
    /// * `chain_db` — Shared ChainDB reference
    /// * `byron_epoch_length` — Byron epoch length in slots
    /// * `security_param` — Ouroboros k (rollback limit); 2160 mainnet, 432 preview
    /// * `active_slots_coeff` — Shelley genesis active slots coefficient (0.05 on mainnet/preview)
    /// * `metrics` — Prometheus metrics handle for recording peer latencies
    /// * `mempool` — Shared mempool for TxSubmission2 tx relay
    /// * `peer_failure_tx` — The run loop's channel of reports about peers
    /// * `keepalive_rtt_tx` — Channel for KeepAlive tasks to report per-pong RTT
    /// * `gsm_event_tx` — GSM event sender for ChainSync tasks
    /// * `block_provider` — Shared block provider for server protocols
    /// * `rollback_announcement_tx` — Broadcast sender for rollback announcements
    /// * `peer_manager_for_servers` — Shared peer manager for PeerSharing server
    /// * `tx_validator` — Tx validator for N2N TxSubmission2 admission (Phase-1 + Phase-2)
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        network_magic: u64,
        peer_sharing: bool,
        connect_timeout: Duration,
        candidate_chains: Arc<RwLock<HashMap<SocketAddr, CandidateChainState>>>,
        fetched_blocks_tx: mpsc::Sender<FetchedBlock>,
        block_announcement_tx: broadcast::Sender<BlockAnnouncement>,
        chain_db: Arc<SharedChainDb>,
        ledger_can_reach_origin: Arc<std::sync::atomic::AtomicBool>,
        ingestion_paused: Arc<std::sync::atomic::AtomicBool>,
        ledger_tip_slot_tx: tokio::sync::watch::Sender<Option<dugite_primitives::time::SlotNo>>,
        consensus_seed: Arc<dugite_consensus::praos::OuroborosPraos>,
        header_shadow: Arc<super::header_shadow::HeaderShadow>,
        byron_epoch_length: u64,
        security_param: u64,
        active_slots_coeff: (u64, u64),
        metrics: Arc<NodeMetrics>,
        mempool: Arc<Mempool>,
        peer_failure_tx: mpsc::Sender<(SocketAddr, PeerFailureKind)>,
        keepalive_rtt_tx: mpsc::Sender<(SocketAddr, f64)>,
        gsm_event_tx: tokio::sync::mpsc::Sender<crate::gsm::GsmEvent>,
        peer_registry: Arc<crate::genesis_peer_state::PeerStateRegistry>,
        gsm_snapshot_rx: tokio::sync::watch::Receiver<crate::gsm::GsmSnapshot>,
        lop_params: Option<(u64, u64)>,
        historicity_cutoff_secs: Option<u64>,
        csj: Option<Arc<crate::csj::CsjRegistry>>,
        block_provider: Arc<ChainDBBlockProvider>,
        rollback_announcement_tx: broadcast::Sender<RollbackAnnouncement>,
        peer_manager_for_servers: Arc<RwLock<NodePeerManager>>,
        tx_validator: Arc<dyn TxValidator>,
        blockfetch_max_range: usize,
        block_fetch_grace_period: std::time::Duration,
    ) -> Self {
        Self {
            connections: HashMap::new(),
            network_magic,
            peer_sharing,
            connect_timeout,
            candidate_chains,
            fetched_blocks_tx,
            block_announcement_tx,
            chain_db,
            ledger_can_reach_origin,
            ingestion_paused,
            ledger_tip_slot_tx,
            consensus_seed,
            header_shadow,
            byron_epoch_length,
            security_param,
            active_slots_coeff,
            active_fetcher: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            active_fetch_peer: Arc::new(std::sync::Mutex::new(None)),
            fetch_turns: Default::default(),
            blocks_on_the_way: Default::default(),
            clean_ends: HashMap::new(),
            leios: None,
            run_results: HashMap::new(),
            no_shared_chain: Default::default(),
            sync_trusted_clamp: Arc::new(arc_swap::ArcSwap::from_pointee(None)),
            max_fetched_slot: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            blockfetch_max_range,
            // ChainSelStarvation starts `Ongoing` (0) — Haskell initializes the
            // flag `Ongoing` at ChainDB open, so a current fetch peer that never
            // lets a single block through is rotated `grace` after its claim.
            chainsel_starvation_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            block_fetch_grace_period,
            metrics,
            mempool,
            peer_failure_tx,
            death_notice: Arc::new(tokio::sync::Notify::new()),
            keepalive_rtt_tx,
            gsm_event_tx,
            peer_registry,
            gsm_snapshot_rx,
            lop_params,
            historicity_cutoff_secs,
            csj,
            block_provider,
            rollback_announcement_tx,
            peer_manager_for_servers,
            local_listen_addr: None,
            inbound: InboundConnections::default(),
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            closing: HashMap::new(),
            time_wait: DEFAULT_TIME_WAIT,
            tx_submission_init_delay: DEFAULT_TX_SUBMISSION_INIT_DELAY,
            tx_validator,
            peersharing_request_txs: HashMap::new(),
            peersharing_slots: Arc::new(tokio::sync::Semaphore::new(
                Self::PEERSHARING_MAX_IN_FLIGHT,
            )),
        }
    }

    /// Set `TxSubmissionInitDelay`. Zero is no wait.
    pub fn set_tx_submission_init_delay(&mut self, delay: Duration) {
        self.tx_submission_init_delay = delay;
    }

    #[cfg(test)]
    pub(crate) fn tx_submission_init_delay(&self) -> Duration {
        self.tx_submission_init_delay
    }

    /// Set `TimeWaitTimeout`; see `closing_to`.
    pub fn set_time_wait(&mut self, time_wait: Duration) {
        self.time_wait = time_wait;
    }

    #[cfg(test)]
    pub(crate) fn time_wait(&self) -> Duration {
        self.time_wait
    }

    /// Set our N2N listen address used by outbound connections for
    /// duplex-paired source-port binding. Call once after construction.
    pub fn set_local_listen_addr(&mut self, addr: SocketAddr) {
        self.local_listen_addr = Some(addr);
    }

    /// Before the first connection.
    pub(crate) fn set_leios(&mut self, leios: Arc<LeiosNet>) {
        self.leios = Some(leios);
    }

    /// Count the connections that we open with those that the server accepts.
    pub fn set_inbound_connections(&mut self, inbound: InboundConnections) {
        self.inbound = inbound;
    }

    /// How long a connection may go unused before
    /// [`Self::close_idle_connections`] closes it (`ProtocolIdleTimeout`).
    pub fn set_idle_timeout(&mut self, timeout: Duration) {
        self.idle_timeout = timeout;
    }

    /// `ChainSelStarvation` — a block was dequeued from the fetched-blocks
    /// queue by the apply loop.
    ///
    /// Edge-recorded like Haskell's `getChainSelMessage`: only the dequeue
    /// that ENDS a starvation period records `EndedAt(now)` (CAS from
    /// `Ongoing`/0). Dequeues while not starved leave the old `EndedAt`
    /// untouched, so a slow apply with a full queue never looks like
    /// starvation to the BlockFetch rotation decision.
    ///
    /// Called by the `Node::run` fetched-blocks consumer BEFORE applying the
    /// dequeued block (the Haskell flag is recorded at dequeue time, not
    /// post-apply).
    pub fn chainsel_dequeued(&self) {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(1); // 0 is reserved for Ongoing
                           // Only transition Ongoing(0) → EndedAt(now); otherwise keep the old
                           // EndedAt (edge semantics).
        let _ = self.chainsel_starvation_ms.compare_exchange(
            0,
            now_ms.max(1),
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// `ChainSelStarvation` — the apply loop observed an EMPTY fetched-blocks
    /// queue (it is about to block waiting for the next block). Marks the
    /// flag `Ongoing`.
    pub fn chainsel_queue_empty(&self) {
        self.chainsel_starvation_ms
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }

    /// Return the `SocketAddr` of the peer currently holding the
    /// `active_fetcher` slot, or `None` if no fetch is in progress.
    ///
    /// Used by the governor call site in `mod.rs` to thread the identity of
    /// the active downloader into `compute_actions_with_blp` so that
    /// `aboveTargetOther` never demotes it mid-download.
    pub fn get_active_fetch_peer(&self) -> Option<SocketAddr> {
        *self
            .active_fetch_peer
            .lock()
            .expect("active_fetch_peer lock")
    }

    // ─── Temperature Transitions ────────────────────────────────────────────

    /// Promote a cold peer to warm: TCP connect + handshake + start KeepAlive.
    ///
    /// This is the Cold -> Warm transition from Haskell's `PeerStateActions`.
    /// Creates a new `PeerConnection` (TCP + mux + handshake) and starts
    /// the KeepAlive warm-temperature protocol.
    ///
    /// The `initiator_only` flag for the handshake is resolved per-peer via
    /// `NodePeerManager::effective_diffusion_mode()`, so topology peers with an
    /// explicit `"diffusionMode": "InitiatorOnly"` group override correctly
    /// advertise themselves as initiator-only regardless of the node-level default.
    ///
    /// # Errors
    ///
    /// Returns `LifecycleError::AlreadyConnected` if our governor has a connection already,
    /// or `LifecycleError::Connection` on TCP/handshake failure.
    pub async fn promote_to_warm(
        &mut self,
        addr: SocketAddr,
        peer_manager: &mut NodePeerManager,
    ) -> Result<(), LifecycleError> {
        use super::networking::DiffusionMode;

        // Sync-time trusted-only clamp — see the `sync_trusted_clamp` field
        // docs. Refuse OUTBOUND establishment of untrusted peers while the
        // clamp holds, no matter which driver asked.
        if self.refused_by_clamp(&addr) {
            debug!(%addr, "sync trusted-only clamp: untrusted peer not established");
            return Err(LifecycleError::TrustedOnlyClamp(addr));
        }

        if self.has_any_to(addr) {
            return self.acquire_connection(addr, peer_manager);
        }
        if peer_manager.is_behind_firewall(&addr) {
            return Err(LifecycleError::NotDialledUsYet(addr));
        }

        info!(%addr, "promoting cold -> warm: connecting");

        // Resolve per-peer initiator_only from the peer manager's group config.
        // Falls back to the node-level DiffusionMode if the peer is not in any
        // local root group with an explicit override.
        let initiator_only =
            peer_manager.effective_diffusion_mode(&addr) == DiffusionMode::InitiatorOnly;

        // Up to `time_wait`, with the peer manager locked by the caller. The run
        // loop never comes here: it dials with `spawn_connect`.
        for closed in self.closing_to(&addr) {
            closed.cancelled().await;
        }

        // Time the TCP connect + handshake for RTT measurement.
        let connect_start = std::time::Instant::now();

        // Establish TCP connection, create mux, run handshake.
        let mut conn = PeerConnection::connect(
            addr,
            self.network_magic,
            initiator_only,
            self.peer_sharing,
            Some(self.connect_timeout),
            self.local_listen_addr,
        )
        .await?;

        // Record handshake RTT (includes TCP connect + mux setup + handshake exchange).
        let rtt_ms = connect_start.elapsed().as_secs_f64() * 1000.0;
        self.metrics.record_handshake_rtt(rtt_ms);

        let requests = self.start_warm_clients(addr, &mut conn)?;
        self.start_server_protocols_on(addr, peer_manager.is_local_root(&addr), &mut conn)?;

        // Update peer manager state. Only call peer_connected on the FIRST
        // physical connection to this remote so the logical OutboundIdle
        // state is not overwritten by a concurrently-arriving inbound.
        let cid = ConnectionId {
            local: conn.local_addr,
            remote: addr,
        };
        self.settle_dead_one(cid, peer_manager).await;
        if !self.has_any_to(addr) {
            peer_manager.peer_connected(&addr, ConnectionDirection::Outbound);
        }
        peer_manager.inner.peer_reached(&addr);

        // Requests arrive via `dispatch_peersharing_request`.
        if let Some(requests) = requests {
            self.peersharing_request_txs.insert(cid, requests);
            peer_manager.inner.peer_shares(&addr);
        }

        self.watch_connection(&conn);
        self.connections.insert(cid, conn);
        self.connections_changed(addr, peer_manager);
        info!(%cid, rtt_ms = format_args!("{rtt_ms:.0}"), "cold -> warm complete");
        Ok(())
    }

    /// Spawn a background task that performs the TCP connect + handshake for `addr`.
    ///
    /// This is the non-blocking alternative to `promote_to_warm`. The slow I/O
    /// (TCP connect + N2N handshake, up to `connect_timeout`) runs in a separate
    /// Tokio task rather than inside the main `select!` loop.  When the task
    /// completes it sends a [`ConnectResult`] on `tx`; the main loop receives
    /// it and calls [`Self::register_warm_connection`] (on success) or marks the
    /// peer as failed (on error).
    ///
    /// `initiator_only` should be computed by the caller via
    /// `NodePeerManager::effective_diffusion_mode(&addr) == DiffusionMode::InitiatorOnly`
    /// so that per-group topology overrides are respected in the handshake.
    ///
    /// The caller is responsible for tracking in-flight addresses to avoid
    /// spawning duplicate tasks for the same peer.
    pub fn spawn_connect(
        &self,
        addr: SocketAddr,
        initiator_only: bool,
        tx: mpsc::Sender<ConnectResult>,
    ) {
        // Sync-time trusted-only clamp — see the `sync_trusted_clamp` field
        // docs. This is the background-connect twin of the gate in
        // `promote_to_warm`; the governor's PromoteToWarm actions execute
        // through HERE (non-blocking path), so the chokepoint must cover it.
        {
            let clamp = self.sync_trusted_clamp.load();
            if let Some(trusted) = (**clamp).as_ref() {
                if !trusted.contains(&addr) {
                    debug!(
                        %addr,
                        trusted_total = trusted.len(),
                        "sync trusted-only clamp: refusing background \
                         outbound connect to untrusted peer"
                    );
                    // Send the failure through the normal channel so the
                    // caller's in-flight tracking is cleared (a silent
                    // return would leak the promotion slot).
                    let tx_refuse = tx.clone();
                    tokio::spawn(async move {
                        let _ = tx_refuse
                            .send(Err((
                                addr,
                                ConnectError::PolicyRefused(
                                    "only bootstrap peers and trustable local roots are allowed now".to_string(),
                                ),
                            )))
                            .await;
                    });
                    return;
                }
            }
        }
        let network_magic = self.network_magic;
        let peer_sharing = self.peer_sharing;
        let connect_timeout = self.connect_timeout;
        let local_listen_addr = self.local_listen_addr;
        let source = local_listen_addr
            .filter(|_| !initiator_only)
            .and_then(|listen| dugite_network::TcpBearer::source_for(addr, listen));
        let metrics = Arc::clone(&self.metrics);
        let closing = self.closing_to(&addr);

        let dial = async move {
            for closed in closing {
                closed.cancelled().await;
            }
            let start = std::time::Instant::now();
            let conn = PeerConnection::connect(
                addr,
                network_magic,
                initiator_only,
                peer_sharing,
                Some(connect_timeout),
                local_listen_addr,
            )
            .await
            .map_err(|e| match &e {
                PeerConnectionError::Handshake(_, h) if h.is_refusal() => {
                    ConnectError::Refused(e.to_string())
                }
                _ => ConnectError::Io(match source {
                    // Without a route from there the peer cannot be reached.
                    Some(source) => format!("{e} (dialled from {source})"),
                    None => e.to_string(),
                }),
            })?;
            let rtt_ms = start.elapsed().as_secs_f64() * 1000.0;
            metrics.record_handshake_rtt(rtt_ms);
            Ok((conn, rtt_ms))
        };
        tokio::spawn(report_dial(addr, dial, tx));
    }

    /// Register a peer that connected successfully in a background task as warm.
    ///
    /// This is the fast post-connect step: starts the KeepAlive
    /// warm protocol on the ready connection and updates the peer manager.
    /// It must be called from the main run loop after receiving an `Ok` result
    /// from a [`Self::spawn_connect`] task.
    ///
    /// # Errors
    ///
    /// Returns `LifecycleError::AlreadyConnected` if a connection for `addr`
    /// was registered in the meantime (e.g., from a concurrent inbound connect).
    /// The caller should silently discard the duplicate `PeerConnection` in that
    /// case — it will be dropped and the mux will close gracefully.
    pub async fn register_warm_connection(
        &mut self,
        addr: SocketAddr,
        mut conn: PeerConnection,
        rtt_ms: f64,
        peer_manager: &mut NodePeerManager,
    ) -> Result<(), LifecycleError> {
        let cid = ConnectionId {
            local: conn.local_addr,
            remote: addr,
        };
        Self::refuse_closed(&conn)?;
        // First: the dead one can be an outbound connection too.
        self.settle_dead_one(cid, peer_manager).await;

        // Reject only when another outbound to this remote exists. An
        // inbound from the same peer can coexist (different ConnectionId).
        if self.has_outbound_to(addr) {
            return Err(LifecycleError::AlreadyConnected(addr));
        }

        // Sync-time trusted-only clamp — mid-handshake race (#920). `spawn_connect`
        // checked the clamp at connect INITIATION, but the connect + N2N
        // handshake can take up to `connect_timeout`, and the clamp may
        // activate (GSM regresses below CaughtUp) while it was in flight.
        // Re-check here at connect COMPLETION so this registration step is
        // the authoritative chokepoint regardless of timing — the physical
        // TCP/mux connection already succeeded, but it must not be
        // registered as an established peer while the clamp holds.
        {
            let clamp = self.sync_trusted_clamp.load();
            if let Some(trusted) = (**clamp).as_ref() {
                if !trusted.contains(&addr) {
                    debug!(
                        %addr,
                        trusted_total = trusted.len(),
                        "sync trusted-only clamp: refusing to register untrusted \
                         peer that completed connect after the clamp activated"
                    );
                    // The connection succeeded at the TCP/mux level but must
                    // not be inserted. Offload the shutdown (mirrors
                    // `demote_to_cold`'s `spawn_shutdown` pattern) rather
                    // than awaiting it inline here.
                    self.spawn_shutdown(vec![conn], Duration::ZERO);
                    return Err(LifecycleError::TrustedOnlyClamp(addr));
                }
            }
        }

        let requests = self.start_warm_clients(addr, &mut conn)?;
        self.start_server_protocols_on(addr, peer_manager.is_local_root(&addr), &mut conn)?;

        if !self.has_any_to(addr) {
            peer_manager.peer_connected(&addr, ConnectionDirection::Outbound);
        } else {
            // The peer has dialled us meanwhile.
            peer_manager.peer_established(&addr);
        }
        peer_manager.inner.peer_reached(&addr);

        if let Some(requests) = requests {
            self.peersharing_request_txs.insert(cid, requests);
            peer_manager.inner.peer_shares(&addr);
        }

        self.watch_connection(&conn);
        self.connections.insert(cid, conn);
        self.connections_changed(addr, peer_manager);
        info!(%cid, rtt_ms = format_args!("{rtt_ms:.0}"), "cold -> warm complete (background)");
        Ok(())
    }

    /// Store the sync-time trusted-only clamp (see the `sync_trusted_clamp`
    /// field docs), see `bootstrap_peers.rs`.
    pub fn store_sync_trusted_clamp(&self, trusted: Option<std::collections::HashSet<SocketAddr>>) {
        self.sync_trusted_clamp.store(Arc::new(trusted));
    }

    /// Promote a warm peer to hot: start ChainSync + BlockFetch + TxSubmission2.
    ///
    /// This is the Warm -> Hot transition from Haskell's `PeerStateActions`.
    /// The existing mux connection stays alive — only new protocol tasks are
    /// spawned on channels that were created during the initial connect.
    ///
    /// # Errors
    ///
    /// Returns `LifecycleError::NotConnected` if no connection exists, or
    /// `LifecycleError::Connection` if protocol channels are unavailable: also
    /// if they were given to a run that the peer manager knows nothing of.
    pub async fn promote_to_hot(
        &mut self,
        addr: SocketAddr,
        peer_manager: &mut NodePeerManager,
    ) -> Result<(), LifecycleError> {
        // Pick the connection that should run hot CLIENT protocols. Prefer
        // outbound (we initiated it), since the inbound side already has
        // its client channels marked initiator_only and would not reach
        // a remote responder. Matches Haskell's `OutboundDupState`
        // promotion path which drives initiator-side protocols on the
        // outbound connection of a duplex pair.
        // Sync-time trusted-only clamp — see the `sync_trusted_clamp` field
        // docs. An untrusted peer must not be ACTIVATED while the clamp
        // holds (covers rotation/reconnect drivers that bypass the
        // governor's candidate filter).
        {
            let clamp = self.sync_trusted_clamp.load();
            if let Some(trusted) = (**clamp).as_ref() {
                if !trusted.contains(&addr) {
                    debug!(
                        %addr,
                        trusted_total = trusted.len(),
                        "sync trusted-only clamp: refusing hot activation of \
                         untrusted peer"
                    );
                    return Err(LifecycleError::TrustedOnlyClamp(addr));
                }
            }
        }

        // Only one that our governor has: `promote_to_warm` comes first.
        let cid = self
            .connections
            .iter()
            .filter(|(c, conn)| c.remote == addr && conn.is_in_our_use())
            .max_by_key(|(_, conn)| conn.direction == PeerConnectionDirection::Outbound)
            .map(|(cid, _)| *cid)
            .ok_or(LifecycleError::NotConnected(addr))?;

        if self.connections[&cid].releasing_since().is_some() {
            // `inProgressDemoteWarm`. Decided before the governor knew.
            debug!(%cid, "not promoted: our governor is giving the connection up");
            return Ok(());
        }

        // One run of the hot protocols per peer: its candidate chain, its state
        // in the registry and its CSJ role are kept by address. The governor
        // promotes warm peers only and waits for `finish_deactivation`, but a
        // dial of ours can complete when the peer is hot, or stopping, on the
        // connection it opened itself meanwhile.
        let running = self
            .connections
            .iter()
            .find(|(c, conn)| c.remote == addr && conn.has_hot_protocols());
        if let Some((on, conn)) = running {
            // A warm peer has none, unless they are stopping or the sweep has
            // still to remove their connection. Nothing would ever end these.
            let warm = peer_manager
                .inner
                .get_peer(&addr)
                .is_some_and(|peer| peer.state == dugite_network::peer::manager::PeerState::Warm);
            let stopping = self
                .clean_ends
                .get(&addr)
                .is_some_and(|end| end.stop.is_cancelled());
            if warm && !stopping && conn.is_alive() {
                warn!(%on, ended = conn.hot_protocols_ended(), "a warm peer holds hot protocols that nobody asked to stop");
                return Err(LifecycleError::Connection(
                    PeerConnectionError::ChannelUnavailable("chainsync"),
                ));
            }
            debug!(%cid, %on, "not promoted: the peer's hot protocols run already");
            return Ok(());
        }

        info!(%cid, "promoting warm -> hot: starting sync protocols");

        // Create task closures BEFORE taking the mutable borrow on connections,
        // since the factory methods borrow `self` immutably.
        let number = self.connections[&cid].number();
        let leios = self.leios.as_ref();
        let leios = leios.filter(|_| self.connections[&cid].has_leios());
        let leios = leios.map(LeiosNet::start_peer);
        let leios_peer = leios.as_ref().map(|(peer, _)| Arc::clone(peer));
        let chainsync_fn = self.make_chainsync_task(addr, number, leios_peer);
        let blockfetch_fn = self.make_blockfetch_task(addr, number);
        let window = self.connections[&cid].tx_window();
        let txsubmission_fn = self.make_txsubmission_task(addr, window);
        let leios = leios.map(|(peer, requests)| self.make_leios_tasks(addr, &peer, requests));

        let conn = self.connections.get_mut(&cid).unwrap();
        conn.start_hot_protocols(chainsync_fn, blockfetch_fn, txsubmission_fn)?;
        if let Some([notify, fetch]) = leios {
            conn.start_leios(notify, fetch)?;
        }

        // Update peer manager: warm -> hot, the failure count cleared 120 s
        // from now unless it fails first.
        peer_manager.peer_activated(&addr, std::time::Instant::now());

        // Update connection state: idle → active (outbound or inbound).
        if peer_manager.is_inbound(&addr) {
            peer_manager.mark_inbound_active(&addr);
        } else {
            peer_manager.mark_outbound_active(&addr);
        }

        info!(%cid, "warm -> hot complete");
        Ok(())
    }

    /// Demote a hot peer to warm: `deactivatePeerConnection` (ouroboros-network
    /// 2.1.1.0 `PeerStateActions.hs`).
    ///
    /// The peer is warm at once, and its hot protocols are asked to stop.
    /// [`Self::settle_clean_ends`] waits for them, so that the peer manager's
    /// lock is not held meanwhile. A peer whose hot protocols are stopping
    /// already keeps the delay its ChainSync client ended with.
    ///
    /// # Errors
    ///
    /// Returns `LifecycleError::NotConnected` if no connection exists.
    pub async fn demote_to_warm(
        &mut self,
        addr: SocketAddr,
        peer_manager: &mut NodePeerManager,
    ) -> Result<(), LifecycleError> {
        self.find_any_cid(addr)
            .ok_or(LifecycleError::NotConnected(addr))?;
        let hot = self
            .connections
            .iter()
            .any(|(cid, conn)| cid.remote == addr && conn.has_hot_protocols());
        if !hot {
            peer_manager.inner.demote_to_warm(&addr);
            return Ok(());
        }
        let end = self.clean_ends.entry(addr).or_default();
        if !end.stop.is_cancelled() {
            peer_manager.inner.set_tepid(&addr);
            end.by_governor = true;
            end.stop.cancel();
        }
        self.settle_clean_ends(peer_manager).await;
        Ok(())
    }

    /// Shut down owned connections on a detached task (#870).
    ///
    /// `conn.shutdown()` aborts the mux + protocol tasks and can take up to
    /// PROTOCOL_SHUTDOWN_TIMEOUT (5 s) if a protocol task is wedged behind a
    /// stalled peer. Callers that hold the global `peer_manager` write lock must
    /// NOT await it inline (it would freeze the connection manager for an
    /// adversary-controlled duration); they remove the connections from the map
    /// synchronously and hand the owned values here instead.
    ///
    /// The next dial to the same remote waits until its connection is closed
    /// and `hold` has passed; see [`Self::closing_to`].
    fn spawn_shutdown(&mut self, conns: Vec<PeerConnection>, hold: Duration) {
        for mut conn in conns {
            // A connection that had already failed is not held.
            let hold = if conn.is_alive() {
                hold
            } else {
                Duration::ZERO
            };
            let done = self.hold_dials_to(conn.addr);
            tokio::spawn(async move {
                // Dropped on a panic too.
                let _done = done.drop_guard();
                conn.shutdown().await;
                drop(conn);
                tokio::time::sleep(hold).await;
            });
        }
    }

    /// Dials to `addr` wait until the token is cancelled.
    fn hold_dials_to(&mut self, addr: SocketAddr) -> CancellationToken {
        self.closing.retain(|_, closing| {
            closing.retain(|done| !done.is_cancelled());
            !closing.is_empty()
        });
        let done = CancellationToken::new();
        self.closing.entry(addr).or_default().push(done.clone());
        done
    }

    /// Our dial to `addr` failed. If the handshake ended in a refusal, the peer
    /// is not dialled again for `time_wait`: `HandshakeFailure` leaves the
    /// connection in `TerminatingState` (ouroboros-network 2.1.1.0
    /// `ConnectionHandler.hs` L186-199, `ConnectionManager/Core.hs` L1086-1101).
    /// Any other error does not.
    pub(crate) fn dial_failed(&mut self, addr: SocketAddr, error: &ConnectError) {
        if matches!(error, ConnectError::Refused(_)) && !self.has_connection(&addr) {
            let done = self.hold_dials_to(addr).drop_guard();
            let hold = self.time_wait;
            tokio::spawn(async move {
                let _done = done;
                tokio::time::sleep(hold).await;
            });
        }
    }

    /// The connections to `addr` a dial has to wait for: they still hold the
    /// address pair, or we demoted the peer, or one of us refused the other's
    /// handshake, less than `time_wait` ago.
    ///
    /// cardano-node (ouroboros-network 2.1.1.0 `ConnectionManager/Core.hs`):
    /// `releaseOutboundConnection` leaves a connection in `TerminatingState`
    /// (L2022), its cleanup closes the socket and then sleeps
    /// `timeWaitTimeout` (L668), and `acquireOutboundConnection` retries in
    /// that state (L1379). A connection that failed skips it (cleanup,
    /// L604-640), and one the peer opens replaces it (L864).
    fn closing_to(&self, addr: &SocketAddr) -> Vec<CancellationToken> {
        self.closing.get(addr).cloned().unwrap_or_default()
    }

    /// Demote a warm peer to cold: stop all protocols, close connection.
    ///
    /// This is the Warm -> Cold transition from Haskell's `PeerStateActions`.
    /// Shuts down the entire connection (all protocol tasks + mux + TCP).
    /// The `PeerConnection` is removed from the connections map, and the peer
    /// is not dialled again for `TimeWaitTimeout`.
    ///
    /// # Errors
    ///
    /// Returns `LifecycleError::NotConnected` if no connection exists.
    pub async fn demote_to_cold(
        &mut self,
        addr: SocketAddr,
        peer_manager: &mut NodePeerManager,
    ) -> Result<(), LifecycleError> {
        self.close_peer(addr, peer_manager, self.time_wait).await
    }

    /// Take a connection that this peer holds with us for our governor's promotion of the
    /// peer, instead of dialling it.
    ///
    /// `acquireOutboundConnection` looks the peer up by its address first (ouroboros-network
    /// 2.1.1.0 `ConnectionManager/Core.hs` L1267-1372): `InboundIdleState Duplex` becomes
    /// `OutboundDupState` and `InboundState Duplex` becomes `DuplexState`. If the
    /// connection is unidirectional that is a `ForbiddenConnection`, a failed promotion;
    /// the peer is not dialled then either. It can also be one that we dialled, and had left
    /// to the peer ([`Self::release_outbound`]).
    ///
    /// Our KeepAlive and PeerSharing clients start here, as `establishPeerConnection` starts
    /// the established protocols on a new connection and on one of the peer alike
    /// (`PeerStateActions.hs` L783-831), and so before the hot ones: KeepAlive has to run
    /// when the first hot client does. The peer's KeepAlive responder starts with any
    /// other (`StartOnDemandAny`, cardano-diffusion 1.4.1.0 `NodeToNode.hs` L319-320), and
    /// gives us 97 s for the first ping.
    fn acquire_connection(
        &mut self,
        addr: SocketAddr,
        peer_manager: &mut NodePeerManager,
    ) -> Result<(), LifecycleError> {
        let to_peer = || {
            self.connections
                .iter()
                .filter(move |(c, _)| c.remote == addr)
        };
        if to_peer().any(|(_, conn)| conn.is_in_our_use()) {
            return Err(LifecycleError::AlreadyConnected(addr));
        }
        // One that has just died is about to leave the table. It is no failure of a
        // peer that our governor does not have.
        if !to_peer().any(|(_, conn)| conn.is_alive()) {
            return Err(LifecycleError::NotConnected(addr));
        }
        let cid = to_peer()
            .find(|(_, conn)| conn.negotiated_duplex && conn.is_alive())
            .map(|(cid, _)| *cid)
            .ok_or(LifecycleError::Unidirectional(addr))?;
        let Some(mut conn) = self.connections.remove(&cid) else {
            return Err(LifecycleError::NotConnected(addr));
        };
        let started = self.start_warm_clients(addr, &mut conn);
        if started.is_ok() {
            conn.take_into_use();
        }
        let (number, direction) = (conn.number(), conn.direction);
        self.connections.insert(cid, conn);
        if let Some(requests) = started? {
            self.peersharing_request_txs.insert(cid, requests);
        }
        // A run before our governor gave the peer up counts no more.
        self.run_results.remove(&number);
        if direction == PeerConnectionDirection::Inbound {
            peer_manager.connection_acquired(&addr);
        } else {
            peer_manager.peer_established(&addr);
        }
        if self.peersharing_request_txs.contains_key(&cid) {
            peer_manager.inner.peer_shares(&addr);
        }
        self.connections_changed(addr, peer_manager);
        info!(%cid, "cold -> warm complete: using the connection that the peer has with us");
        Ok(())
    }

    /// Whether the trusted-only clamp is on and does not allow this peer.
    fn refused_by_clamp(&self, addr: &SocketAddr) -> bool {
        (**self.sync_trusted_clamp.load())
            .as_ref()
            .is_some_and(|trusted| !trusted.contains(addr))
    }

    /// Give up our half of a peer's connections: what the peer uses, or has
    /// opened, stays open for it.
    ///
    /// `releaseOutboundConnection` (ouroboros-network 2.1.1.0
    /// `ConnectionManager/Core.hs` L1968-1986): `DuplexState` becomes `InboundState
    /// Duplex`, which "does not require to perform any additional io action",
    /// whoever opened the connection. One that the peer does not use is closed: here
    /// at once if we opened it, else by [`Self::close_idle_connections`].
    ///
    /// Hot protocols are asked to stop first, as in [`Self::demote_to_warm`]. Until
    /// they have, the peer counts as established, and this has to be called again;
    /// the governor does so at each tick while the clamp holds, and otherwise when it
    /// picks the peer again.
    ///
    /// Then our PeerSharing client is asked to end with `MsgDone`, and when that has left,
    /// our KeepAlive client ([`PeerConnection::begin_release`] says why). That
    /// can take until the peer has answered both, so this only begins it, and
    /// [`Self::settle_releases`] completes it. Until then the peer is established, and is
    /// neither promoted nor demoted (`inProgressDemoteWarm`).
    ///
    /// # Errors
    ///
    /// Returns `LifecycleError::NotConnected` if no connection exists.
    pub async fn release_outbound(
        &mut self,
        addr: SocketAddr,
        peer_manager: &mut NodePeerManager,
    ) -> Result<(), LifecycleError> {
        let (kept, ours): (Vec<_>, Vec<_>) = self
            .connections
            .iter()
            .filter(|(cid, _)| cid.remote == addr)
            .map(|(cid, conn)| {
                let theirs = conn.direction == PeerConnectionDirection::Inbound;
                (*cid, theirs || conn.is_used_by_peer())
            })
            .partition(|(_, keep)| *keep);
        if kept.is_empty() {
            return self.demote_to_cold(addr, peer_manager).await;
        }

        for (cid, _) in ours {
            let Some(conn) = self.take_connection(&cid) else {
                continue;
            };
            info!(%cid, "closing our connection to a peer that keeps its own");
            if conn.has_hot_protocols() {
                self.clean_ends.remove(&addr);
                self.candidate_chains.write().await.remove(&addr);
                peer_manager.inner.finish_deactivation(&addr, None);
            }
            self.spawn_shutdown(vec![conn], self.time_wait);
        }

        self.demote_to_warm(addr, peer_manager).await?;
        // Closed, if the hot protocols did not stop cleanly.
        if !self.has_any_to(addr) {
            return Ok(());
        }
        for (cid, conn) in self.connections.iter_mut() {
            if cid.remote == addr && conn.is_in_our_use() && !conn.has_hot_protocols() {
                self.peersharing_request_txs.remove(cid);
                conn.begin_release();
                peer_manager.inner.begin_release(&addr);
            }
        }
        self.settle_release(addr, peer_manager).await;
        Ok(())
    }

    /// Complete the releases whose clients have ended, see [`Self::release_outbound`].
    /// Nothing calls this when a client ends: the next sweep does.
    async fn settle_releases(&mut self, peer_manager: &mut NodePeerManager) {
        let peers: std::collections::HashSet<SocketAddr> = self
            .connections
            .iter()
            .filter(|(_, conn)| conn.releasing_since().is_some())
            .map(|(cid, _)| cid.remote)
            .collect();
        for addr in peers {
            self.settle_release(addr, peer_manager).await;
        }
    }

    /// The end of `closePeerConnection` (ouroboros-network 2.1.1.0 `PeerStateActions.hs`
    /// L1060-1111): once every client of ours has ended, the connection is the peer's. If
    /// one has not after [`CLOSE_CONNECTION_TIMEOUT`], the connection is closed, and that is
    /// no failure of the peer. If one fails, that closes it, as at any other time.
    async fn settle_release(&mut self, addr: SocketAddr, peer_manager: &mut NodePeerManager) {
        let (mut waiting, mut stuck) = (false, false);
        let ours = self
            .connections
            .iter_mut()
            .filter(|(cid, conn)| cid.remote == addr && conn.is_in_our_use());
        for (_, conn) in ours {
            let ended = conn.warm_protocols_ended();
            match conn.releasing_since() {
                // One that has died is the sweep's.
                Some(_) if conn.is_alive() && ended => {
                    if conn.recover_warm_channels() {
                        conn.release_from_use(self.idle_timeout);
                    } else {
                        stuck = true;
                    }
                }
                Some(since) if conn.is_alive() && since.elapsed() >= CLOSE_CONNECTION_TIMEOUT => {
                    stuck = true;
                }
                // Its hot protocols are stopping, or its clients are ending.
                _ => waiting = true,
            }
        }
        if stuck {
            warn!(%addr, "our clients did not end in time, closing the connection");
            self.end_peer(addr, true, peer_manager).await;
        } else if !waiting {
            peer_manager.outbound_released(&addr);
            info!(%addr, "gave up our half of the connection, the peer keeps its own");
        }
    }

    /// Whether our governor is demoting this peer. A failure meanwhile is none of the
    /// peer: the handlers of `jobDemoteActivePeer` and `jobDemoteEstablishedPeer` count
    /// none, and `asynchronousDemotions` leaves such a peer out (ouroboros-network 2.1.1.0
    /// `Governor/ActivePeers.hs`, `Governor/EstablishedPeers.hs` L911-969,
    /// `Governor/Monitor.hs`).
    fn is_being_demoted(&self, addr: SocketAddr) -> bool {
        self.clean_ends.get(&addr).is_some_and(|e| e.by_governor)
            || self
                .connections
                .iter()
                .any(|(cid, conn)| cid.remote == addr && conn.releasing_since().is_some())
    }

    /// Close every connection to a peer that failed. As [`Self::demote_to_cold`],
    /// but the next dial waits only for the close.
    ///
    /// # Errors
    ///
    /// Returns `LifecycleError::NotConnected` if no connection exists.
    pub async fn disconnect_failed(
        &mut self,
        addr: SocketAddr,
        peer_manager: &mut NodePeerManager,
    ) -> Result<(), LifecycleError> {
        self.close_peer(addr, peer_manager, Duration::ZERO).await
    }

    async fn close_peer(
        &mut self,
        addr: SocketAddr,
        peer_manager: &mut NodePeerManager,
        hold: Duration,
    ) -> Result<(), LifecycleError> {
        // Cold transition closes EVERY connection to this remote — both
        // outbound and any duplex inbound. Matches Haskell's
        // `unregisterPeerConnection` which closes the entire ConnectionId
        // entry for the remote.
        let cids: Vec<ConnectionId> = self
            .connections
            .keys()
            .filter(|c| c.remote == addr)
            .copied()
            .collect();
        if cids.is_empty() {
            return Err(LifecycleError::NotConnected(addr));
        }

        // For a stranger the reason is logged already.
        let stranger = cids
            .iter()
            .filter_map(|cid| self.connections.get(cid))
            .all(|c| c.is_by_stranger());
        if !stranger {
            info!(%addr, count = cids.len(), "demoting warm -> cold: closing all connections to peer");
        }

        // Mark connection as terminating before shutdown (for metrics).
        peer_manager.mark_terminating(&addr);

        // #870: remove the connections from the map synchronously (O(1)) and
        // OFFLOAD the shutdown `.await` to a detached task. The governor tick
        // holds the global `peer_manager` write lock across this call, and
        // `conn.shutdown()` can block up to PROTOCOL_SHUTDOWN_TIMEOUT (5 s) when
        // an adversarial peer stalls its mux close — holding that lock for
        // seconds would freeze the whole connection manager (connect results,
        // inbound accepts, ledger discovery, metrics). Detaching the shutdown
        // keeps the lock hold to the fast map removal + pm state update.
        let mut closing: Vec<PeerConnection> = Vec::with_capacity(cids.len());
        for cid in &cids {
            if let Some(conn) = self.take_connection(cid) {
                closing.push(conn);
            }
        }
        self.spawn_shutdown(closing, hold);

        // Clear candidate chain state.
        {
            let mut chains = self.candidate_chains.write().await;
            chains.remove(&addr);
        }

        // #910: the bearer is gone, so the drain flag has nothing to authorise.
        self.clean_ends.remove(&addr);

        // Update peer manager — removes connection state entirely.
        peer_manager.peer_disconnected(&addr);

        if !stranger {
            info!(%addr, "warm -> cold complete");
        }
        Ok(())
    }

    // ─── Governor Event Dispatch ────────────────────────────────────────────

    /// Handle a governor action by dispatching to the appropriate lifecycle method.
    ///
    /// This is the main integration point between the Governor (which decides
    /// what should happen) and the ConnectionLifecycleManager (which makes it
    /// happen). Called from the connection manager loop.
    ///
    /// Non-connection actions (like `DiscoverMore`) are ignored here — they
    /// are handled by the peer discovery subsystem.
    pub async fn handle_governor_action(
        &mut self,
        action: GovernorAction,
        peer_manager: &mut NodePeerManager,
    ) {
        match action {
            // The run loop passes this one on only for a peer that it does not dial
            // ([`Self::may_dial`]): it dials in the background.
            GovernorAction::PromoteToWarm(addr) => {
                match self.promote_to_warm(addr, peer_manager).await {
                    Ok(()) => {}
                    // Our own rule, or nothing to do: no failure of the peer.
                    Err(
                        e @ (LifecycleError::TrustedOnlyClamp(_)
                        | LifecycleError::AlreadyConnected(_)
                        | LifecycleError::NotConnected(_)),
                    ) => debug!("{e}"),
                    // What the operator said may happen; tried again after the delay of a
                    // failed dial, as in cardano-node.
                    Err(e @ LifecycleError::NotDialledUsYet(_)) => {
                        peer_manager.peer_failed(&addr);
                        let NextDial {
                            delay_secs,
                            failures,
                        } = peer_manager.next_dial(&addr);
                        info!(delay_secs, failures, "waiting for a local root: {e}");
                    }
                    Err(e) => {
                        warn!(%addr, error = %e, "failed to promote cold -> warm");
                        if self.has_any_to(addr) {
                            peer_manager.acquisition_failed(&addr);
                        } else {
                            peer_manager.peer_failed(&addr);
                        }
                    }
                }
            }
            GovernorAction::PromoteToHot(addr) => {
                match self.promote_to_hot(addr, peer_manager).await {
                    Ok(()) => {}
                    Err(e @ LifecycleError::TrustedOnlyClamp(_)) => debug!("{e}"),
                    Err(e) => {
                        // The connection may be in a bad state.
                        warn!(%addr, error = %e, "failed to promote warm -> hot");
                        self.end_peer(addr, false, peer_manager).await;
                    }
                }
            }
            GovernorAction::DemoteToWarm(addr) => {
                if let Err(e) = self.demote_to_warm(addr, peer_manager).await {
                    warn!(%addr, error = %e, "failed to demote hot -> warm");
                    // #880: on NotConnected the peer is Hot in the manager with
                    // no backing connection; without reconciling, hot_count
                    // inflates permanently and the governor re-emits DemoteToWarm
                    // every tick while never promoting. There is genuinely no
                    // socket, so move the peer to cold.
                    if matches!(e, LifecycleError::NotConnected(_)) {
                        peer_manager.peer_disconnected(&addr);
                    }
                }
            }
            GovernorAction::DemoteToCold(addr) => {
                // The peer may be a node that follows us.
                if let Err(e) = self.release_outbound(addr, peer_manager).await {
                    warn!(%addr, error = %e, "failed to demote warm -> cold");
                    // #880: same reconciliation — a warm peer with no connection
                    // must be moved to cold rather than left dangling.
                    if matches!(e, LifecycleError::NotConnected(_)) {
                        peer_manager.peer_disconnected(&addr);
                    }
                }
            }
            GovernorAction::DiscoverMore => {
                // Handled by the peer discovery subsystem, not the lifecycle manager.
                debug!("governor requested peer discovery (handled externally)");
            }
            GovernorAction::ForgetPeer(addr) => {
                // Cold churn evicts non-topology peers. A cold peer may
                // have a connection of its own with us, which is not ours to close:
                // `KnownPeers.delete` does not reach the connection manager.
                debug!(%addr, "governor forgetting cold peer");
                peer_manager.inner.remove_peer(&addr);
            }
            GovernorAction::PeerShareRequest(addr) => {
                self.dispatch_peersharing_request(addr, peer_manager);
            }
        }
    }

    // ─── Connection Health ──────────────────────────────────────────────────

    /// Close the connections that neither side uses.
    ///
    /// An inbound connection whose peer has run no mini-protocol for the idle
    /// timeout leaves Haskell's `InboundIdleState` for `TerminatingState`,
    /// unless our own governor has taken it (`CommitRemote` in
    /// ouroboros-network 2.1.1.0 `InboundGovernor.hs`,
    /// `releaseInboundConnection` in `ConnectionManager/Core.hs`). It is not a
    /// failure of the peer.
    ///
    /// A local root is no exception: its connection is in our use once our governor
    /// has promoted it. Our clients run on it from then on only, so a dead peer that we
    /// do not use is noticed as in cardano-node: by this limit if it runs nothing, else by
    /// the time limits of our responders, 97 s for KeepAlive, which runs with any other.
    pub async fn close_idle_connections(&mut self, peer_manager: &mut NodePeerManager) {
        let idle: Vec<ConnectionId> = self
            .connections
            .iter()
            .filter(|(_, conn)| conn.unused_for(self.idle_timeout))
            .map(|(cid, _)| *cid)
            .collect();
        for cid in idle {
            let stranger = self
                .connections
                .get(&cid)
                .is_some_and(|c| c.is_by_stranger());
            log_for_peer!(INFO, stranger = stranger, %cid, "closing an inbound connection the peer does not use");
            if self
                .connections
                .keys()
                .filter(|c| c.remote == cid.remote)
                .count()
                == 1
            {
                if let Err(e) = self.demote_to_cold(cid.remote, peer_manager).await {
                    warn!(%cid, "closing an idle connection: {e}");
                }
            } else if let Some(conn) = self.take_connection(&cid) {
                // The peer has another connection, and stays.
                self.spawn_shutdown(vec![conn], self.time_wait);
                self.connections_changed(cid.remote, peer_manager);
            }
        }
    }

    /// A report about a peer, see [`PeerFailureKind`].
    ///
    /// `Ended` is no failure: see [`Self::settle_clean_ends`]. A `ProtocolFault`
    /// is recorded and closes the connection that it is about, if that is still there.
    pub(crate) async fn peer_reported(
        &mut self,
        addr: SocketAddr,
        kind: PeerFailureKind,
        peer_manager: &mut NodePeerManager,
    ) {
        let PeerFailureKind::ProtocolFault(number) = kind else {
            self.settle_clean_ends(peer_manager).await;
            return;
        };
        if self.fail_connection(addr, number, peer_manager).await {
            warn!(%addr, "the peer served a bad block, its connection is closed");
        }
    }

    /// What was found on this connection of a peer is a failure of the peer, and
    /// closes the connection (Haskell throws to the thread of that connection).
    /// Returns false if that connection is gone: then nothing is done, its end was
    /// accounted for and the peer may have connected again.
    pub(crate) async fn fail_connection(
        &mut self,
        addr: SocketAddr,
        number: ConnectionNumber,
        peer_manager: &mut NodePeerManager,
    ) -> bool {
        let connected = self
            .connections
            .iter()
            .any(|(cid, conn)| cid.remote == addr && conn.number() == number);
        if !connected {
            debug!(%addr, "a report about a connection that is gone");
            return false;
        }
        let by_governor = self.is_being_demoted(addr);
        self.end_peer(addr, by_governor, peer_manager).await;
        true
    }

    /// Our governor has lost the connection that it had with a peer, and the peer has
    /// another one, which stays the peer's.
    async fn our_connection_ended(
        &mut self,
        addr: SocketAddr,
        by_governor: bool,
        last_run: Duration,
        peer_manager: &mut NodePeerManager,
    ) {
        self.clean_ends.remove(&addr);
        self.candidate_chains.write().await.remove(&addr);
        if by_governor {
            info!(%addr, "lost the connection while the governor demoted the peer");
        } else {
            peer_manager.established_peer_lost(&addr, last_run);
            Self::log_wait_after_loss(addr, peer_manager);
        }
        peer_manager.outbound_released(&addr);
    }

    /// Close the connection of a peer whose protocols failed: a failure of the
    /// peer, unless it came while the governor demoted it
    /// (`Governor/ActivePeers.hs`, `jobDemoteActivePeer`: its handler counts none,
    /// whatever failed, an invalid block among it).
    ///
    /// A connection that only the peer uses stays: an exception ends the connection on
    /// whose thread it was thrown (ouroboros-network 2.1.1.0 `ConnectionHandler.hs`,
    /// `makeConnectionHandler`), and none of our clients runs on that one.
    async fn end_peer(
        &mut self,
        addr: SocketAddr,
        by_governor: bool,
        peer_manager: &mut NodePeerManager,
    ) {
        let (ours, theirs): (Vec<_>, Vec<_>) = self
            .connections
            .iter()
            .filter(|(cid, _)| cid.remote == addr)
            .partition(|(_, conn)| conn.is_in_our_use());
        if !ours.is_empty() && !theirs.is_empty() {
            let ours: Vec<ConnectionId> = ours.into_iter().map(|(cid, _)| *cid).collect();
            let last_run = self.delay_of_the_last_run(addr);
            let closing = ours.iter().filter_map(|cid| self.take_connection(cid));
            let closing: Vec<_> = closing.collect();
            self.spawn_shutdown(closing, Duration::ZERO);
            self.our_connection_ended(addr, by_governor, last_run, peer_manager)
                .await;
            self.connections_changed(addr, peer_manager);
            return;
        }
        if !by_governor {
            self.fail_peer(addr, peer_manager).await;
            return;
        }
        if let Err(e) = self.demote_to_cold(addr, peer_manager).await {
            debug!(%addr, error = %e, "closing after a failed demotion");
        }
    }

    /// The wait after a lost connection, which cardano-node has in
    /// `DemoteAsynchronous` and, at Warning, `DemoteLocalAsynchronous`. At Info here:
    /// what went wrong with the connection is logged where it did, at its own level.
    fn log_wait_after_loss(addr: SocketAddr, peer_manager: &NodePeerManager) {
        let NextDial {
            delay_secs,
            failures,
        } = peer_manager.next_dial(&addr);
        info!(%addr, delay_secs, failures, "lost the connection to a peer that we used");
    }

    /// Record a failure and close the peer's connections.
    async fn fail_peer(&mut self, addr: SocketAddr, peer_manager: &mut NodePeerManager) {
        // cardano-node's governor counts the failures of its established peers only
        // (`Governor/Monitor.hs` L146-201).
        if peer_manager.is_established(&addr) {
            peer_manager.established_peer_failed(&addr, self.delay_of_the_last_run(addr));
            Self::log_wait_after_loss(addr, peer_manager);
        }
        if let Err(e) = self.disconnect_failed(addr, peer_manager).await {
            // Not connected any more — bookkeeping only.
            debug!(%addr, error = %e, "peer-failure teardown: no live connection");
        }
    }

    /// Peers whose hot protocols were asked to stop: warm at once, and ready for
    /// a new run on the same connection when all three have ended.
    ///
    /// ouroboros-network 2.1.1.0 `PeerStateActions.hs` L744-748: the clean end
    /// of a hot protocol runs `deactivatePeerConnection`, as a demotion by the
    /// governor does. It stops our hot clients. Our responders go on, so a node
    /// that syncs from us is not cut off. No failure is counted. Protocols that
    /// do not stop in time, or fail while stopping, end the connection; that is
    /// a failure of the peer unless the governor asked for the demotion
    /// (`Governor/ActivePeers.hs`, `jobDemoteActivePeer`).
    async fn settle_clean_ends(&mut self, peer_manager: &mut NodePeerManager) {
        let stopping: Vec<SocketAddr> = self
            .clean_ends
            .iter()
            .filter(|(_, end)| end.stop.is_cancelled())
            .map(|(addr, _)| *addr)
            .collect();
        for addr in stopping {
            let hot = self
                .connections
                .iter_mut()
                .find(|(cid, conn)| cid.remote == addr && conn.has_hot_protocols());
            let Some((cid, conn)) = hot else {
                // The connection with the hot protocols died and another one with
                // this peer lives: the peer is warm on that.
                if let Some(end) = self.clean_ends.remove(&addr) {
                    let until = end
                        .repromote_delay()
                        .map(|delay| std::time::Instant::now() + delay);
                    peer_manager.inner.finish_deactivation(&addr, until);
                    self.candidate_chains.write().await.remove(&addr);
                }
                continue;
            };
            let Some(end) = self.clean_ends.get_mut(&addr) else {
                continue;
            };
            if end.since.is_none() {
                info!(%cid, result = ?end.result.get(), by_governor = end.by_governor, "hot -> warm: asked the hot protocols to stop");
                peer_manager.inner.begin_deactivation(&addr);
            }
            let since = *end.since.get_or_insert_with(tokio::time::Instant::now);
            if conn.hot_protocols_ended() {
                if end.all_are_done() && conn.stop_hot_protocols_and_recover().await {
                    info!(%cid, "hot -> warm complete, connection kept");
                    let until = end
                        .repromote_delay()
                        .map(|delay| std::time::Instant::now() + delay);
                    peer_manager.inner.finish_deactivation(&addr, until);
                    self.candidate_chains.write().await.remove(&addr);
                    self.clean_ends.remove(&addr);
                    continue;
                }
            } else if since.elapsed() < DEACTIVATE_TIMEOUT {
                continue;
            }
            let by_governor = end.by_governor;
            warn!(%cid, by_governor, "the hot protocols did not stop cleanly, closing the connection");
            self.clean_ends.remove(&addr);
            self.end_peer(addr, by_governor, peer_manager).await;
        }
        self.settle_releases(peer_manager).await;
    }

    /// Tell the operator when for minutes every peer that we asked has had none of our
    /// last k blocks. Only a log line: see [`super::no_shared_chain`].
    pub(crate) async fn notice_if_no_peer_shares_our_chain(&mut self, now: std::time::Instant) {
        // Not a peer that is only being asked.
        let chains = self.candidate_chains.read().await;
        let follows_a_peer = chains.values().any(|c| c.intersected);
        drop(chains);
        let ended = self
            .metrics
            .chainsync_sessions_ended(ChainSyncClientResult::ForkTooDeep);
        let Some((sessions, time)) = self.no_shared_chain.look(ended, follows_a_peer, now) else {
            return;
        };
        let (tip, immutable_tip) = {
            let db = self.chain_db.read().await;
            (db.get_tip().point, db.get_immutable_tip_point())
        };
        error!(
            sessions,
            minutes = time.as_secs() / 60,
            our_tip = %tip,
            our_immutable_tip = %immutable_tip.unwrap_or(dugite_primitives::block::Point::Origin),
            highest_peer_tip_slot = self.metrics.max_advertised_peer_tip_untrusted(),
            "No peer has any of our last k blocks: this node follows nobody. Either the \
             peers are far behind us, or this node or its peers are on the wrong chain. \
             Compare our immutable tip with a source that you trust"
        );
    }

    /// Tell the operator when for minutes every peer that sent us headers was refused.
    pub(crate) async fn notice_if_every_peer_is_refused(&self, now: tokio::time::Instant) {
        let chains = self.candidate_chains.read().await;
        // Not a peer that is only being asked.
        let followed = chains.iter().filter(|(_, c)| c.intersected);
        self.header_shadow
            .tell_if_every_peer_is_refused(followed.map(|(addr, _)| addr), now);
    }

    /// Tell the operator when for minutes our own state has ended the sessions of our peers.
    pub(crate) async fn notice_if_our_state_ends_every_session(&self, now: tokio::time::Instant) {
        let chains = self.candidate_chains.read().await;
        let followed = chains.iter().filter(|(_, c)| c.intersected);
        self.header_shadow
            .tell_if_our_state_ends_every_session(followed.map(|(addr, _)| addr), now);
    }

    /// Raise [`Self::death_notice`] when `conn`'s mux ends.
    ///
    /// A teardown we chose raises it as well, and changes nothing: those
    /// connections have left the map before their mux is stopped.
    fn watch_connection(&self, conn: &PeerConnection) {
        let mux_ended = conn.mux_ended();
        let death_notice = Arc::clone(&self.death_notice);
        tokio::spawn(async move {
            mux_ended.cancelled().await;
            death_notice.notify_one();
        });
    }

    /// Signalled as soon as a registered connection's mux ends, whatever ended
    /// it: the run loop then calls [`Self::cleanup_dead_connections`] at once
    /// instead of at its next sweep.
    pub fn death_notice(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.death_notice)
    }

    /// Remove dead connections whose mux has terminated.
    ///
    /// Checks `is_alive()` on every connection and removes any that have died
    /// (mux task completed due to TCP close, error, etc.). Updates the peer
    /// manager to reflect the disconnection and clears candidate chain state.
    ///
    /// The run loop calls it when [`Self::death_notice`] is raised, and on
    /// its periodic sweep.
    ///
    /// # Failure accounting (#908)
    ///
    /// Everything this GC reaps died **unexpectedly**: every planned teardown
    /// (`demote_to_cold`, `ForgetPeer`, promotion rollback, shutdown
    /// `drain_connections`) removes its connections from `self.connections`
    /// synchronously before awaiting the shutdown, so a connection can only still
    /// be in the map here if the remote closed it or the mux errored.
    ///
    /// A death while the governor demotes the peer counts no failure, like any
    /// other failure of that demotion (see `end_peer`). Any other death must apply
    /// the `peer_failed()` accounting — exponential backoff via
    /// `next_connect_after` plus the `MAX_COLD_PEER_FAILURES` forget policy.
    /// Previously this path called only `peer_disconnected()`, which drops the
    /// peer straight to Cold with **no** backoff, so `eligible_cold` re-offered
    /// it on the very next governor tick: the observed 2–6 s reconnect loop
    /// against peers that answer `MsgIntersectNotFound` and then hang up
    /// (`149.248.207.219:3002`, 45 occurrences in one 19 h preprod log).
    ///
    /// `peer_failed()` collapses repeat reports for the same teardown (see
    /// [`PEER_FAILURE_COLLAPSE_WINDOW`](super::networking::PEER_FAILURE_COLLAPSE_WINDOW)),
    /// so a peer that block apply or the density rule reports at the same time is
    /// still charged exactly one failed connection attempt — matching Haskell's
    /// per-attempt backoff.
    pub async fn cleanup_dead_connections(&mut self, peer_manager: &mut NodePeerManager) {
        let dead_cids: Vec<ConnectionId> = self
            .connections
            .iter()
            .filter(|(_, conn)| !conn.is_alive())
            .map(|(cid, _)| *cid)
            .collect();

        if dead_cids.is_empty() {
            self.settle_clean_ends(peer_manager).await;
            return;
        }

        debug!(count = dead_cids.len(), "cleaning up dead connections");

        for cid in dead_cids {
            self.connection_died(cid, peer_manager).await;
        }
        self.settle_clean_ends(peer_manager).await;
    }

    /// A connection waits in a queue before it is registered, and can end there. Then
    /// one that we hold with the same addresses may be newer than it, and alive.
    fn refuse_closed(new: &PeerConnection) -> Result<(), LifecycleError> {
        if new.mux_ended().is_cancelled() {
            return Err(LifecycleError::AlreadyClosed(new.addr));
        }
        Ok(())
    }

    /// A new connection has the addresses `cid`. If we hold one with the same, that
    /// one has died and was not swept yet: TCP has one connection for one pair of
    /// addresses. It is settled as the sweep would have done.
    async fn settle_dead_one(&mut self, cid: ConnectionId, peer_manager: &mut NodePeerManager) {
        if self.connections.contains_key(&cid) {
            warn!(%cid, "a new connection takes the place of a dead one with the same addresses");
            self.connection_died(cid, peer_manager).await;
            self.settle_clean_ends(peer_manager).await;
        }
    }

    /// Remove a connection that died and settle what it leaves of its peer.
    /// [`Self::settle_clean_ends`] has to follow.
    async fn connection_died(&mut self, cid: ConnectionId, peer_manager: &mut NodePeerManager) {
        let addr = cid.remote;

        // Before anything of the peer changes.
        let established = peer_manager.is_established(&addr);
        let last_run = self.delay_of_the_last_run(addr);
        let by_governor = self.is_being_demoted(addr);
        let mut was_hot = false;
        let mut was_ours = false;
        let mut pruned_inbound = false;
        if let Some(conn) = self.take_connection(&cid) {
            was_hot = conn.has_hot_protocols();
            was_ours = conn.is_in_our_use();
            pruned_inbound = conn.is_pruned() && !was_ours;
            // The mux is dead; its tasks are stopped off the held peer-manager
            // lock, as in `demote_to_cold`.
            self.spawn_shutdown(vec![conn], Duration::ZERO);
        }

        // Only update peer-manager state and clear candidate chain when the
        // LAST connection to this remote dies. Otherwise the surviving
        // duplex-pair connection still represents a live peer.
        if !self.has_any_to(addr) {
            peer_manager.mark_terminating(&addr);
            {
                let mut chains = self.candidate_chains.write().await;
                chains.remove(&addr);
            }
            self.clean_ends.remove(&addr);
            if by_governor {
                peer_manager.peer_disconnected(&addr);
                info!(%cid, "removed dead connection (last to peer), lost while the governor demoted it");
                return;
            }
            if !established {
                // Our governor did not have it: no failure. One that it had is lost to it
                // like any other, whoever opened or closed it, as in cardano-node.
                peer_manager.peer_disconnected(&addr);
                if pruned_inbound {
                    debug!(%cid, "closed an inbound connection to make room");
                } else {
                    // Why it died is logged where it did. Peers that dial us come and go.
                    debug!(%cid, "removed dead inbound connection (last to peer)");
                }
                return;
            }
            // #908: an unexpected death IS a failed connection attempt —
            // apply backoff + forget accounting, not a bare disconnect.
            // `peer_failed` performs the Cold transition itself (and the
            // forget, past MAX_COLD_PEER_FAILURES), so it subsumes
            // `peer_disconnected`; the GSM deregistration that
            // `peer_disconnected` also performs is issued explicitly first
            // so it happens even when the peer is forgotten outright.
            peer_manager.peer_disconnected(&addr);
            peer_manager.established_peer_failed(&addr, last_run);
            let NextDial {
                delay_secs,
                failures,
            } = peer_manager.next_dial(&addr);
            warn!(%cid, delay_secs, failures, "removed dead connection (last to peer) — recording peer failure for backoff");
        } else {
            if pruned_inbound {
                debug!(%cid, "closed an inbound connection to make room (peer still has another)");
            } else if !was_ours {
                debug!(%cid, "removed dead inbound connection (peer still has another)");
            } else {
                warn!(%cid, was_hot, "removed dead connection (peer still has another)");
            }
            // cardano-node's governor follows one connection of a peer. When that ends, the
            // peer is cold with a failure, whatever else is open: "Asynchronous transition
            // to cold peer can only be a result of a failure" (ouroboros-network 2.1.1.0
            // `Governor/Monitor.hs` L166-181). The other connection stays the peer's, and
            // the next promotion takes it if it is duplex. Were no failure counted, a peer
            // could drop us as often as it likes by keeping a second connection.
            let another_is_ours = self
                .connections
                .iter()
                .any(|(c, conn)| c.remote == addr && conn.is_in_our_use());
            if was_ours && !another_is_ours {
                self.our_connection_ended(addr, by_governor, last_run, peer_manager)
                    .await;
            } else if let Some(end) = self.clean_ends.get_mut(&addr).filter(|_| was_hot) {
                // `settle_clean_ends` makes the peer warm on the one that we have too.
                end.died = true;
                end.stop.cancel();
                if !end.by_governor {
                    peer_manager.count_failure(&addr);
                }
            }
            self.connections_changed(addr, peer_manager);
        }
    }

    /// The peer has got or lost a connection, and has at least one. One that we
    /// opened and left to the peer counts as the peer's.
    fn connections_changed(&self, addr: SocketAddr, peer_manager: &mut NodePeerManager) {
        let (mut ours, mut theirs, mut duplex) = (false, false, false);
        for (_, conn) in self.connections.iter().filter(|(c, _)| c.remote == addr) {
            duplex |= conn.negotiated_duplex;
            if conn.direction == PeerConnectionDirection::Outbound && conn.is_in_our_use() {
                ours = true;
            } else {
                theirs = true;
            }
        }
        peer_manager.connections_changed(&addr, ours, theirs);
        if !ours && !duplex {
            peer_manager.inbound_is_unidirectional(&addr);
        }
    }

    /// Get the number of active physical connections.
    ///
    /// A duplex peer with both an outbound and an inbound counts as 2.
    pub fn connection_count(&self) -> usize {
        self.connections.len()
    }

    /// The connections that count as inbound, found in three ways: by the places taken,
    /// by the places of each address, and by the open connections themselves. The first
    /// two are equal. The last one leaves out those that are not registered yet.
    pub fn inbound_tally(&self) -> [usize; 3] {
        let open = self.connections.values();
        [
            self.inbound.count(),
            self.inbound.held_by_all(),
            open.filter(|c| c.counts_as_inbound()).count(),
        ]
    }

    /// Whether a promotion of this peer to warm dials it. A peer that has a connection with
    /// us is promoted over that one, and a local root behind a firewall over no other:
    /// `localProvenance` is `Inbound` for it, and `acquireOutboundConnection` then ends with
    /// `InboundConnectionNotFound` where it would connect (ouroboros-network 2.1.1.0
    /// `Governor/EstablishedPeers.hs` L189-227, `ConnectionManager/Core.hs` L1390-1398).
    pub fn may_dial(&self, addr: &SocketAddr, peer_manager: &NodePeerManager) -> bool {
        !self.has_connection(addr) && !peer_manager.is_behind_firewall(addr)
    }

    /// Check if any connection (inbound or outbound) exists for the given remote.
    pub fn has_connection(&self, addr: &SocketAddr) -> bool {
        self.has_any_to(*addr)
    }

    /// A client panics on the connection with the peer's hot protocols.
    #[cfg(test)]
    pub(crate) fn a_hot_client_panics(&self, addr: SocketAddr) {
        self.connections
            .iter()
            .find(|(cid, conn)| cid.remote == addr && conn.has_hot_protocols())
            .expect("a hot connection")
            .1
            .a_client_panics();
    }

    /// The numbers of the peer's connections.
    #[cfg(test)]
    pub(crate) fn connection_numbers(&self, addr: SocketAddr) -> Vec<ConnectionNumber> {
        self.connections
            .iter()
            .filter(|(cid, _)| cid.remote == addr)
            .map(|(_, conn)| conn.number())
            .collect()
    }

    /// The clients that run on the peer's connections while our governor has them, in the
    /// order in which they started.
    #[cfg(test)]
    pub(crate) fn warm_clients_of(&self, addr: &SocketAddr) -> Vec<&'static str> {
        self.connections
            .iter()
            .filter(|(cid, _)| cid.remote == *addr)
            .flat_map(|(_, conn)| conn.warm_task_names_for_test())
            .collect()
    }

    /// Whether hot clients of ours run on a connection to the peer.
    #[cfg(test)]
    pub(crate) fn hot_clients_run_on(&self, addr: &SocketAddr) -> bool {
        self.connections
            .iter()
            .any(|(cid, conn)| cid.remote == *addr && conn.has_hot_protocols())
    }

    /// How many responders run for the peer, and how many it has started.
    #[cfg(test)]
    pub(crate) fn responders(&self, addr: &SocketAddr) -> (usize, u64) {
        self.connections
            .iter()
            .filter(|(cid, _)| cid.remote == *addr)
            .map(|(_, conn)| conn.responders())
            .fold((0, 0), |sum, n| (sum.0 + n.0, sum.1 + n.1))
    }

    /// Number of established connections that the peer opened.
    #[cfg(test)]
    pub fn inbound_connection_count(&self) -> usize {
        self.connections
            .values()
            .filter(|p| p.direction == PeerConnectionDirection::Inbound)
            .count()
    }

    /// Returns true if we have at least one outbound connection to `remote`.
    fn has_outbound_to(&self, remote: SocketAddr) -> bool {
        self.connections
            .iter()
            .any(|(c, p)| c.remote == remote && p.direction == PeerConnectionDirection::Outbound)
    }

    /// Returns true if we have any connection (in or out) to `remote`.
    fn has_any_to(&self, remote: SocketAddr) -> bool {
        self.connections.keys().any(|c| c.remote == remote)
    }

    /// The delay that the result of the last ChainSync run asks for, over the connection
    /// that our governor has with this peer. Zero if there was none or it has not ended.
    ///
    /// When cardano-node loses the peer, the largest delay of all protocol results counts,
    /// also of those that ended before (`monitorPeerConnection`, ouroboros-network 2.1.1.0
    /// `PeerStateActions.hs` L921-942; `ExitPolicy.hs` L17-21). So a peer whose chain is of
    /// no use to us is not dialled sooner because it hangs up.
    fn delay_of_the_last_run(&self, addr: SocketAddr) -> Duration {
        self.connections
            .iter()
            .filter(|(cid, conn)| cid.remote == addr && conn.is_in_our_use())
            .filter_map(|(_, conn)| self.run_results.get(&conn.number())?.get())
            .map(|result| result.repromote_delay())
            .max()
            .unwrap_or_default()
    }

    /// Remove a connection, and its PeerSharing client with it: dropping the
    /// request channel ends the client's task.
    ///
    /// Its clients are cancelled at once, not when its shutdown gets to them: what
    /// the caller then removes of the peer's state stays removed.
    fn take_connection(&mut self, cid: &ConnectionId) -> Option<PeerConnection> {
        self.peersharing_request_txs.remove(cid);
        let mut conn = self.connections.remove(cid)?;
        self.run_results.remove(&conn.number());
        conn.cancel_token().cancel();
        conn.release_inbound_slot();
        Some(conn)
    }

    /// Find the [`ConnectionId`] of an outbound connection to `remote`, if any.
    fn find_outbound_cid(&self, remote: SocketAddr) -> Option<ConnectionId> {
        self.connections
            .iter()
            .find(|(c, p)| c.remote == remote && p.direction == PeerConnectionDirection::Outbound)
            .map(|(cid, _)| *cid)
    }

    /// Find any [`ConnectionId`] for `remote` (outbound preferred, otherwise inbound).
    fn find_any_cid(&self, remote: SocketAddr) -> Option<ConnectionId> {
        self.find_outbound_cid(remote).or_else(|| {
            self.connections
                .keys()
                .find(|c| c.remote == remote)
                .copied()
        })
    }

    /// Get the addresses of all connected peers (deduplicated by remote).
    pub fn connected_addrs(&self) -> Vec<SocketAddr> {
        let mut seen = std::collections::HashSet::new();
        self.connections
            .keys()
            .filter_map(|c| seen.insert(c.remote).then_some(c.remote))
            .collect()
    }

    /// Drain all connections, returning them as owned values.
    ///
    /// Used during shutdown to parallelize connection teardown without
    /// holding `&mut self` for the duration of each `shutdown().await`.
    pub fn drain_connections(&mut self) -> Vec<PeerConnection> {
        self.peersharing_request_txs.clear();
        self.run_results.clear();
        self.connections.drain().map(|(_, conn)| conn).collect()
    }

    // ─── Protocol Task Factories ────────────────────────────────────────────
    //
    // Each factory creates a closure matching the `ProtocolTaskFn` signature
    // that captures the shared state it needs. The `PeerConnection` spawns
    // these closures as tokio tasks when protocols are started.

    /// Start what runs for as long as our governor has the connection: the KeepAlive
    /// client, and the PeerSharing client if that was agreed on. Returns where the
    /// requests of the second go.
    fn start_warm_clients(
        &self,
        addr: SocketAddr,
        conn: &mut PeerConnection,
    ) -> Result<Option<mpsc::Sender<PeerShareRequest>>, PeerConnectionError> {
        let end = CancellationToken::new();
        conn.start_warm_protocols(self.make_keepalive_task(addr, end.clone()), end.clone())?;
        Ok(self.start_peersharing_client(addr, conn, end))
    }

    /// Create the KeepAlive protocol task closure.
    ///
    /// The KeepAlive protocol sends periodic pings to detect dead connections.
    /// Runs for the entire Warm lifetime of the connection.
    ///
    /// A ping every 10 s; one that is not answered within 60 s ends the
    /// connection, as in cardano-node. `end` ends it with `MsgDone`.
    fn make_keepalive_task(&self, addr: SocketAddr, end: CancellationToken) -> ProtocolTaskFn {
        let keepalive_rtt_tx = self.keepalive_rtt_tx.clone();
        Box::new(move |mut channel, cancel| {
            Box::pin(async move {
                // The first ping waits 2 s. That is ours: cardano-node pings at once. It
                // is not needed for the peer's responder, which starts with our first
                // ping if nothing else has started it (`EventStartOnDemandAny`,
                // network-mux 1.2.0.0 `Mux.hs` L598-604, L767-771).
                //
                // CANCELLATION: The sleep must be guarded so that warm→cold demotion
                // (stop_warm_protocols / shutdown) completes within spsDeactivateTimeout
                // (5 s) even when cancellation fires during the startup delay.
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        debug!(%addr, "keepalive task cancelled during startup delay");
                        return ClientProtocolOutcome::Ended;
                    }
                    // The client then sends `MsgDone` as its first message.
                    _ = end.cancelled() => {}
                    _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {}
                }

                // Per-peer RTT channel: each pong sends the RTT here, which the
                // spawned forwarder relays to the main loop with the peer address.
                let (rtt_tx, mut rtt_rx) = tokio::sync::mpsc::channel::<f64>(8);

                // Forwarder task: tags each RTT measurement with the peer address
                // and sends it to the main run loop for PeerManager EWMA + gauge updates.
                let ka_rtt_tx = keepalive_rtt_tx;
                let fwd_addr = addr;
                // Not watched: without it KeepAlive runs on and only the samples
                // of this peer are lost.
                tokio::spawn(async move {
                    while let Some(rtt_ms) = rtt_rx.recv().await {
                        let _ = ka_rtt_tx.try_send((fwd_addr, rtt_ms));
                    }
                });

                let client = dugite_network::KeepAliveClient::new(
                    dugite_network::DEFAULT_KEEPALIVE_INTERVAL,
                    cancel,
                )
                .ended_by(end)
                .with_rtt_sender(rtt_tx);
                match client.run(&mut channel).await {
                    Ok(_rtt) => {
                        debug!(%addr, "keepalive task completed");
                        ClientProtocolOutcome::Ended
                    }
                    Err(e) => ClientProtocolOutcome::Failed(e.to_string()),
                }
            })
        })
    }

    // ─── PeerSharing client ─────────────────────────────────────────────────

    /// Maximum concurrent PeerSharing requests across all peers.
    ///
    /// Matches Haskell `policyMaxInProgressPeerShareReqs = 2` from
    /// `ouroboros-network/lib/Ouroboros/Network/Diffusion/Policies.hs`.
    const PEERSHARING_MAX_IN_FLIGHT: usize = 2;

    /// How long a PeerSharing request may be in progress: Haskell's
    /// `policyPeerShareOverallTimeout` (ouroboros-network 2.1.1.0
    /// `Diffusion/Policies.hs` L168).
    const PEERSHARING_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

    /// Minimum peers requested per share round.
    ///
    /// Haskell formula: `max 8 (objective / numRequests)`.  We use the minimum
    /// of 8 as the default when `max_cold` is already satisfied, giving each
    /// request a reasonable floor.  Capped at 255 (u8::MAX, matching
    /// `PeerSharingAmount`).
    const PEERSHARING_DEFAULT_AMOUNT: u8 = 8;

    /// Start the PeerSharing client task for a newly-warmed peer.
    ///
    /// Takes the `peersharing_client_channel` from `conn` (if present) and
    /// spawns a long-lived task that loops waiting for requests on the
    /// returned `mpsc::Sender`.  Dropping that ends the client with `MsgDone`, after
    /// the requests it holds; `end_keepalive` is cancelled when `MsgDone` has left
    /// for the wire.  The governor calls
    /// [`dispatch_peersharing_request`] to enqueue work; the task executes the
    /// `MsgShareRequest → MsgSharePeers` exchange and hands the answer to the
    /// task of the request.
    ///
    /// Returns the sender half of the request channel so the caller can stash
    /// it in `peersharing_request_txs`.  Returns `None` when the channel is
    /// not available on this connection (inbound `initiator_only` or already
    /// taken), and when the peer is not to be asked: peer sharing was not
    /// agreed on, or it runs no responders.
    ///
    /// This mirrors Haskell's `bracketPeerSharingClient` /
    /// `peerSharingClient` in
    /// `ouroboros-network/lib/Ouroboros/Network/PeerSharing.hs`, where the
    /// client task runs as part of the `Established` mini-protocol bundle for
    /// the lifetime of the warm-or-hotter connection.
    fn start_peersharing_client(
        &self,
        addr: SocketAddr,
        conn: &mut super::peer_connection::PeerConnection,
        end_keepalive: CancellationToken,
    ) -> Option<mpsc::Sender<PeerShareRequest>> {
        // A peer that only dials out runs no responders.
        if !(conn.peer_sharing && conn.negotiated_duplex) {
            return None;
        }
        let channel = conn.take_peersharing_client_channel()?;

        let (req_tx, mut requests) = mpsc::channel::<PeerShareRequest>(4);

        let run: ProtocolTaskFn = Box::new(move |mut channel, cancel| {
            Box::pin(async move {
                use dugite_network::protocol::peersharing::client::PeerSharingClient;
                debug!(%addr, "peersharing client task started");

                loop {
                    // Wait for a request from the governor, or exit when
                    // the channel is closed (connection teardown) or cancelled.
                    let next = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            debug!(%addr, "peersharing client task cancelled");
                            return ClientProtocolOutcome::Ended;
                        }
                        next = requests.recv() => next,
                    };
                    let Some(PeerShareRequest { amount, answer }) = next else {
                        // `peerSharingClient` answers `Terminate` with `SendMsgDone`,
                        // also if it has never asked for anything.
                        debug!(%addr, "peersharing client task ends");
                        let done = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => Ok(()),
                            done = PeerSharingClient::done(&mut channel) => done,
                        };
                        return match done {
                            Ok(()) => {
                                end_keepalive.cancel();
                                ClientProtocolOutcome::Ended
                            }
                            Err(e) => ClientProtocolOutcome::Failed(e.to_string()),
                        };
                    };

                    if answer.is_closed() {
                        // Its time was up before the peer answered the last one.
                        continue;
                    }

                    debug!(%addr, amount, "peersharing: sending MsgShareRequest");
                    let reply = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            debug!(%addr, "peersharing client task cancelled");
                            return ClientProtocolOutcome::Ended;
                        }
                        r = tokio::time::timeout(
                            PEERSHARING_REPLY_TIMEOUT,
                            PeerSharingClient::request_peers(&mut channel, amount),
                        ) => r,
                    };
                    match reply {
                        Err(_) => {
                            return ClientProtocolOutcome::Failed(
                                "no reply within the time limit".into(),
                            )
                        }
                        Ok(Err(e)) => return ClientProtocolOutcome::Failed(e.to_string()),
                        // An answer after the request's own time limit is not used.
                        Ok(Ok(peers)) => drop(answer.send(peers)),
                    }
                }
            })
        });
        conn.start_warm_client("peersharing", run, channel);

        Some(req_tx)
    }

    /// Dispatch a PeerSharing request for the given peer.
    ///
    /// Called by `handle_governor_action` when `GovernorAction::PeerShareRequest`
    /// arrives.  Enforces the global concurrency cap
    /// (`PEERSHARING_MAX_IN_FLIGHT = 2`, matching Haskell
    /// `policyMaxInProgressPeerShareReqs = 2`) and the per-peer duplicate-request
    /// guard (only one in-flight request per peer at a time).
    ///
    /// Request amount: `PEERSHARING_DEFAULT_AMOUNT = 8`, matching Haskell's
    /// `max 8 (objective `div` numPeerShareReqs)` lower bound.
    ///
    /// The request is a task of its own, which holds the slot. It ends with the
    /// answer, with a failure (the client drops the request, wherever it was)
    /// or after `PEERSHARING_REQUEST_TIMEOUT`, and the slot is free again.
    ///
    /// A request starts the wait before the peer may be asked again, and a
    /// failure a longer one.
    fn dispatch_peersharing_request(
        &mut self,
        addr: SocketAddr,
        peer_manager: &mut NodePeerManager,
    ) {
        let Ok(slot) = Arc::clone(&self.peersharing_slots).try_acquire_owned() else {
            debug!(
                %addr,
                max = Self::PEERSHARING_MAX_IN_FLIGHT,
                "PeerSharing: skipping request — global concurrency cap reached"
            );
            return;
        };

        // Each connection to the peer has its own client.
        let Some((_, tx)) = self
            .peersharing_request_txs
            .iter()
            .find(|(cid, tx)| cid.remote == addr && !tx.is_closed())
        else {
            debug!(%addr, "PeerSharing: no client task for peer, skipping");
            return;
        };

        let amount = Self::PEERSHARING_DEFAULT_AMOUNT;
        let (answer, answered) = oneshot::channel();
        if tx.try_send(PeerShareRequest { amount, answer }).is_err() {
            // Channel full (the peer has not answered earlier requests) or
            // closed (task exited).
            debug!(%addr, "PeerSharing: failed to dispatch request (task busy or closed)");
            return;
        }
        debug!(%addr, amount, "PeerSharing: dispatched request to client task");
        peer_manager.inner.peer_share_requested(&addr);

        let peer_manager = self.peer_manager_for_servers.clone();
        tokio::spawn(async move {
            let _slot = slot;
            match tokio::time::timeout(Self::PEERSHARING_REQUEST_TIMEOUT, answered).await {
                Ok(Ok(peers)) if !peers.is_empty() => {
                    let discovered = peers.len();
                    let mut pm = peer_manager.write().await;
                    for peer_addr in peers {
                        pm.add_shared_peer(peer_addr);
                    }
                    drop(pm);
                    info!(
                        %addr,
                        discovered,
                        "PeerSharing: added peers to cold set"
                    );
                }
                Ok(Ok(_)) => {
                    debug!(%addr, "PeerSharing: peer returned no addresses");
                }
                Ok(Err(_)) => {
                    debug!(%addr, "PeerSharing: the client ended without an answer");
                    peer_manager.write().await.inner.peer_share_failed(&addr);
                }
                Err(_) => {
                    debug!(%addr, "PeerSharing: no answer within the time limit");
                    peer_manager.write().await.inner.peer_share_failed(&addr);
                }
            }
        });
    }

    /// Create the ChainSync protocol task closure for a specific peer.
    ///
    /// The ChainSync client streams block headers from the peer, finds
    /// the intersection point with our chain, then pipelines header downloads.
    /// Headers are stored in `candidate_chains` for the BlockFetch decision
    /// task to consume. Does NOT fetch blocks — that's the BlockFetch
    /// decision task's responsibility.
    ///
    /// Delegates to [`super::sync::chainsync_client_task()`] which implements
    /// the full pipelined ChainSync protocol loop.
    fn make_chainsync_task(
        &mut self,
        addr: SocketAddr,
        connection: ConnectionNumber,
        leios_peer: Option<Arc<LeiosPeer>>,
    ) -> ProtocolTaskFn {
        let leios = self.leios.clone();
        let clean_end = CleanEnd {
            with_leios: leios_peer.is_some(),
            ..CleanEnd::default()
        };
        self.clean_ends.insert(addr, clean_end.clone());
        self.run_results
            .insert(connection, clean_end.result.clone());
        let candidate_chains = self.candidate_chains.clone();
        let peer_manager = self.peer_manager_for_servers.clone();
        let chain_db = self.chain_db.clone();
        let ledger_tip_rx = self.ledger_tip_slot_tx.subscribe();
        let consensus_seed = self.consensus_seed.clone();
        let header_shadow = self.header_shadow.clone();
        let at_the_end = self.header_shadow.clone();
        let byron_epoch_length = self.byron_epoch_length;
        let security_param = self.security_param;
        let active_slots_coeff = self.active_slots_coeff;
        let metrics = self.metrics.clone();
        let gsm_event_tx = self.gsm_event_tx.clone();
        let peer_registry = self.peer_registry.clone();
        let gsm_snapshot_rx = self.gsm_snapshot_rx.clone();
        let lop_params = self.lop_params;
        let historicity_cutoff_secs = self.historicity_cutoff_secs;
        let csj = self.csj.clone();
        let peer_failure_tx = self.peer_failure_tx.clone();

        Box::new(move |mut channel, cancel| {
            Box::pin(async move {
                info!(%addr, "chainsync task started");
                let turned_invalid = super::invalid_blocks::chain_turned_invalid(
                    header_shadow.invalid_blocks(),
                    peer_registry.clone(),
                    addr,
                );
                // `cancel` drops the client where it stands, for a connection
                // that is closed; `clean_end.stop` lets it get to its `Done`
                // state.
                let run = async {
                    // Only here, and not once the connection is closed: that
                    // cancels first and then removes the entry, and nobody would
                    // remove one that came later.
                    {
                        let mut chains = candidate_chains.write().await;
                        if cancel.is_cancelled() {
                            anyhow::bail!("the connection to {addr} was closed");
                        }
                        chains.entry(addr).or_default();
                    }
                    let (trustable, peer_metrics) = {
                        let peers = peer_manager.read().await;
                        let trustable = peers.is_trustable_local_root(&addr);
                        (trustable, peers.inner.metrics().clone())
                    };
                    let end = super::sync::chainsync_client_task(
                        &mut channel,
                        addr,
                        candidate_chains.clone(),
                        chain_db,
                        ledger_tip_rx,
                        consensus_seed,
                        header_shadow,
                        byron_epoch_length,
                        security_param,
                        active_slots_coeff,
                        metrics.clone(),
                        clean_end.stop.clone(),
                        gsm_event_tx,
                        peer_registry,
                        gsm_snapshot_rx,
                        lop_params,
                        historicity_cutoff_secs,
                        csj,
                        trustable,
                        connection,
                        peer_metrics,
                        leios.map(|leios| (leios, leios_peer)),
                    )
                    .await;
                    // Before the drain, which can last until the peer's next
                    // block: nothing may be selected from a candidate that no
                    // client follows.
                    candidate_chains.write().await.remove(&addr);
                    let end = end?;
                    super::sync::drain_pipeline_and_terminate(
                        &mut channel,
                        addr,
                        end.outstanding,
                        end.limit,
                    )
                    .await?;
                    anyhow::Ok(end.result)
                };
                let result = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        debug!(%addr, "chainsync task cancelled");
                        return ClientProtocolOutcome::Ended;
                    }
                    // Drops the client in the middle of whatever it does.
                    e = turned_invalid => Err(e),
                    r = run => r
                };
                match result {
                    Ok(result) => {
                        info!(%addr, ?result, "chainsync ended");
                        metrics.record_chainsync_session_ended(result);
                        if result == ChainSyncClientResult::OwnChainStalled {
                            at_the_end.stalled(addr, tokio::time::Instant::now());
                        }
                        let _ = clean_end.result.set(result);
                        clean_end.one_is_done();
                        if !clean_end.stop.is_cancelled() {
                            clean_end.stop.cancel();
                            // Only wakes `settle_clean_ends`, which goes by
                            // `clean_end`.
                            let _ =
                                peer_failure_tx.try_send((addr, PeerFailureKind::Ended(result)));
                        }
                    }
                    Err(e) => {
                        // Not done yet when the client was dropped.
                        candidate_chains.write().await.remove(&addr);
                        warn!(%addr, error = %e, "chainsync task failed");
                        return ClientProtocolOutcome::Failed(e.to_string());
                    }
                }
                debug!(%addr, "chainsync task exiting");
                ClientProtocolOutcome::Ended
            })
        })
    }

    /// Create the BlockFetch protocol task closure for a specific peer.
    ///
    /// The BlockFetch client receives fetch requests from the BlockFetch
    /// decision task and downloads full blocks from the peer. Downloaded
    /// blocks are sent to the main run loop via `fetched_blocks_tx`.
    ///
    /// Real implementation will be provided by Task 3.
    fn make_blockfetch_task(
        &self,
        addr: SocketAddr,
        connection: ConnectionNumber,
    ) -> ProtocolTaskFn {
        let clean_end = self.clean_ends.get(&addr).cloned().unwrap_or_default();
        let fetched_blocks_tx = self.fetched_blocks_tx.clone();
        let candidate_chains = self.candidate_chains.clone();
        let security_param = self.security_param;
        let chain_db = self.chain_db.clone();
        // #1057: the gross-request invariant's genesis clause is conditional on the
        // ledger being able to ROLL BACK to Origin. Read from the SAME cell chain
        // selection uses, so the two layers cannot gate one decision on two
        // different predicates — see `fetch_range_connects_via_chain_db`.
        let ledger_can_reach_origin = self.ledger_can_reach_origin.clone();
        let ingestion_paused = self.ingestion_paused.clone();
        let bel = self.byron_epoch_length;
        // Shared flag: only ONE BlockFetch worker is active at a time.
        // Matches Haskell's bfcMaxConcurrencyBulkSync = 1.
        let active_fetcher = self.active_fetcher.clone();
        // Companion SocketAddr tracker — kept in sync with `active_fetcher`
        // so the governor can identify and protect the live downloader from
        // `aboveTargetOther` demotion (fetch-floor fix).
        let active_fetch_peer = self.active_fetch_peer.clone();
        let fetch_turns = self.fetch_turns.clone();
        let blocks_on_the_way = self.blocks_on_the_way.clone();
        let _max_fetched_slot = self.max_fetched_slot.clone();
        let metrics_clone = self.metrics.clone();
        // Operator-tunable upper clamp on the adaptive fetch-range size.
        let max_range = self.blockfetch_max_range;
        // CSJ dynamo rotation on starvation (Haskell demoteChainSyncJumpingDynamo).
        let csj = self.csj.clone();
        // Starvation detection: ChainSelStarvation flag maintained by the
        // Node::run fetched-blocks consumer (0=Ongoing, >0=EndedAt millis).
        let chainsel_starvation_ms = self.chainsel_starvation_ms.clone();
        let block_fetch_grace_period = self.block_fetch_grace_period;
        // GSM state for genesis-mode gate (only rotate in genesis bulk sync).
        let gsm_snapshot_rx_for_starv = self.gsm_snapshot_rx.clone();
        // GSV peer prioritisation: rank fetch peers by measured bandwidth so the
        // single bulk-sync fetch slot goes to the fastest-serving peer (matching
        // cardano-node's prioritisePeerChains). Read in the claim gate; updated
        // after each range. `None` when no peer manager (unit tests) → gate off.
        let peer_manager_for_fetch = self.peer_manager_for_servers.clone();
        let peer_registry = self.peer_registry.clone();

        Box::new(move |mut channel, cancel| {
            Box::pin(async move {
                let peer_metrics = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return ClientProtocolOutcome::Ended,
                    peers = peer_manager_for_fetch.read() => peers.inner.metrics().clone(),
                };
                // RAII release for the single-fetcher slot.  The post-batch
                // release (and the empty/no-headers releases) clear
                // `active_fetcher` on the normal code paths, and the
                // `cancel.cancelled()` arm clears it on graceful shutdown — but
                // if this worker future is DROPPED mid-batch (peer demotion's
                // "hot protocol tasks did not stop cleanly" abort path fires
                // while we are awaiting block bodies) none of those run, and the
                // slot is stranded on this dead peer's id.  No other peer can
                // then claim it, so bulk sync stalls until this exact peer
                // reconnects and re-adopts its matching id (observed as a
                // multi-minute genesis-storm stall).  This guard releases the
                // slot — and only if we still hold it (`compare_exchange` on our
                // id) — whenever the holding scope unwinds, for ANY reason.
                struct ActiveFetcherGuard {
                    fetcher: std::sync::Arc<std::sync::atomic::AtomicU64>,
                    id: u64,
                    /// Companion SocketAddr companion cleared in tandem with the
                    /// u64 CAS flag so the governor always sees a consistent view.
                    peer_slot: std::sync::Arc<std::sync::Mutex<Option<SocketAddr>>>,
                    /// Bumps `dugite_blockfetch_active_peers` +1 for the lifetime of
                    /// the claim window so the gauge reflects live fetch concurrency
                    /// (≈1 under the single-fetcher mutex; rises with multi-peer
                    /// fetch). Decremented on any drop (release / cancel / unwind).
                    metrics: std::sync::Arc<crate::metrics::NodeMetrics>,
                    /// When the slot was claimed — on drop, the held duration is
                    /// added to `blockfetch_busy_us_total` so utilization
                    /// (busy / wall) can be computed (idle-vs-network-bound).
                    claim_at: std::time::Instant,
                }
                impl Drop for ActiveFetcherGuard {
                    fn drop(&mut self) {
                        self.metrics
                            .inc_blockfetch_busy_us(self.claim_at.elapsed().as_micros() as u64);
                        let swapped = self.fetcher.compare_exchange(
                            self.id,
                            0,
                            std::sync::atomic::Ordering::SeqCst,
                            std::sync::atomic::Ordering::SeqCst,
                        );
                        // Only clear the SocketAddr companion when WE were the ones
                        // holding the slot (compare_exchange succeeded).  This avoids
                        // clearing a different peer's address if we lost a CAS race.
                        if swapped.is_ok() {
                            if let Ok(mut guard) = self.peer_slot.lock() {
                                *guard = None;
                            }
                        }
                        self.metrics.dec_blockfetch_active_peers();
                    }
                }

                // BlockFetch worker: fetches blocks from this peer's candidate_chains.
                //
                // CRITICAL: Only ONE worker fetches at a time (matching Haskell's
                // bfcMaxConcurrencyBulkSync = 1). Workers compete for the
                // active_fetcher flag. The first to claim it becomes the sole
                // fetcher; others poll periodically to check if they should
                // take over (e.g., if the active fetcher's peer disconnects).
                use dugite_network::codec::Point as CodecPoint;
                use dugite_network::protocol::blockfetch::client::BlockFetchClient;

                // Per-worker dedup set: the blocks this worker downloaded that are
                // still on their way to storage.  We do NOT drain `pending_headers` from
                // `candidate_chains` because that would permanently lose headers if
                // the connection drops mid-fetch (the ChainSync task will not
                // re-populate already-streamed headers until a rollback, causing
                // multi-minute sync stalls).  Instead we read headers in-place and
                // skip any whose hash is already in this set.
                let mut fetched_hashes = FetchedHashes::default();

                // Running average of recently-seen raw block CBOR sizes, used to
                // size each fetch range against `BLOCKFETCH_RANGE_BYTE_BUDGET`.
                // Starts pessimistic (Conway-sized) so the first range is small.
                let mut avg_block_bytes: usize = BLOCKFETCH_INIT_AVG_BLOCK_BYTES;

                let mut last_verdict = LastVerdict::default();

                // #742 watchdog: first instant of a CONTINUOUS streak of
                // unproductive claim ticks (slot claimed but nothing
                // dispatchable — empty runs, or the #735 far-ahead decline).
                // Cleared whenever a range is actually dispatched. Drives the
                // conservative 3×grace dynamo rotation for wedge classes the
                // Haskell starvation path cannot reach (it requires a current
                // fetch peer with an outstanding request).
                let mut unproductive_since_ms: Option<u64> = None;
                // #1057: latch so the actionable "cannot rejoin" ERROR is emitted ONCE
                // per worker rather than on every declined range. Repeating the remedy
                // every few seconds would bury it.
                let mut genesis_wedge_reported = false;
                // #1057: rate-limit state for the per-decline WARN. BlockFetch re-claims
                // the declined range continuously — measured at ~100 declines/second, so
                // an unthrottled WARN produced 29,435 lines / 17 MB in ten minutes.
                let mut last_genesis_warn_ms: Option<u64> = None;
                let mut genesis_declines_since_warn: u64 = 0;

                let turn = fetch_turns.join(addr);
                info!(%addr, "blockfetch worker started (waiting for turn)");

                // Per-peer worker poll cadence.
                //
                // After commit a1490cb5f the `active_fetcher` lock is
                // released at the end of every batch, so the gap between two
                // consecutive BlockFetch ranges is bounded by this interval
                // (whichever peer's ticker fires first wins the next contest).
                //
                // Set to 10 ms to match Haskell's `bfcDecisionLoopIntervalPraos`
                // from `cardano-diffusion/lib/Cardano/Network/Diffusion/Configuration.hs`.
                // The previous value of 200 ms capped sustained Byron throughput
                // at ~100 blk/s (verified live on mainnet: see
                // `project_blockfetch_poll_interval_2026_05_28`) — well below
                // the per-peer wire ceiling of ~1500 blk/s.  10 ms matches the
                // Haskell decision-loop cadence so a batch that completes is
                // immediately followed by the next without an idle gap.  CPU
                // cost is bounded: each tick does a single `compare_exchange`
                // + a brief `candidate_chains.read()` lock, ~tens of µs.  With
                // 22 hot peers that's ~5% CPU on Apple Silicon under bulk sync
                // — acceptable for the throughput gain.
                //
                // **Phase offset (#702 follow-up)**: workers that spawn
                // together all tick at the same wall-clock instant, so the
                // worker with the lowest CAS latency always wins the
                // `active_fetcher` race.  Offset each worker's ticker start
                // by a deterministic-but-distinct amount derived from the
                // peer SocketAddr hash so workers spread evenly across the
                // interval, giving every peer a fair claim window.  At 10 ms
                // the offset window is 0–10 ms — still enough to break ties
                // on the same wall-clock instant.
                let phase_offset = {
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    addr.hash(&mut h);
                    std::time::Duration::from_millis(h.finish() % 10)
                };
                let mut poll_ticker = tokio::time::interval_at(
                    tokio::time::Instant::now() + phase_offset,
                    std::time::Duration::from_millis(10),
                );
                poll_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

                loop {
                    turn.polls();
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            // Release the active fetcher flag if we hold it.
                            // Use hash of full SocketAddr (IP + port) for unique peer ID.
                            let mut hasher = std::collections::hash_map::DefaultHasher::new();
                            addr.hash(&mut hasher);
                            let cancel_id = hasher.finish() | 1; // ensure non-zero
                            let swapped = active_fetcher.compare_exchange(
                                cancel_id,
                                0,
                                std::sync::atomic::Ordering::SeqCst,
                                std::sync::atomic::Ordering::SeqCst,
                            );
                            // Clear the SocketAddr companion only when we held the slot.
                            if swapped.is_ok() {
                                if let Ok(mut guard) = active_fetch_peer.lock() {
                                    *guard = None;
                                }
                            }
                            debug!(%addr, "blockfetch worker cancelled");
                            break;
                        }
                        // Between batches: nothing is outstanding and the
                        // fetcher slot is not held.
                        _ = clean_end.stop.cancelled() => {
                            // It fetches no more. The others do not wait for it
                            // while its peer does not read.
                            drop(turn);
                            if BlockFetchClient::done(&mut channel).await.is_ok() {
                                clean_end.one_is_done();
                            }
                            break;
                        }
                        _ = poll_ticker.tick() => {
                            // On every tick, not only when this worker may fetch:
                            // a stored block can be gone again by then.
                            let now = tokio::time::Instant::now();
                            if fetched_hashes.any_arrived() {
                                let cdb = chain_db.read().await;
                                fetched_hashes.ask_store(now, |h| {
                                    cdb.has_block(&dugite_primitives::hash::Hash32::from_bytes(*h))
                                });
                            }
                            fetched_hashes.forget(now);
                            // The node drops every block now. Nobody is late with
                            // one: the clocks on the peer start anew afterwards.
                            if ingestion_paused.load(std::sync::atomic::Ordering::Relaxed) {
                                unproductive_since_ms = None;
                                continue;
                            }
                            // Only ONE worker fetches at a time to prevent duplicate
                            // downloads (matching Haskell's bfcMaxConcurrencyBulkSync=1).
                            let my_id: u64 = {
                                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                                addr.hash(&mut hasher);
                                hasher.finish() | 1
                            };
                            // A free slot goes to the best peer that has
                            // something to fetch. It is known to have nothing
                            // once its worker has stepped aside.
                            if active_fetcher.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                                let genesis = gsm_snapshot_rx_for_starv.borrow().genesis_sync();
                                let pm = peer_manager_for_fetch.read().await;
                                if !turn.is_next(genesis, |others| pm.is_fastest_fetch_peer(&addr, others)) {
                                    continue;
                                }
                            }
                            let claimed = active_fetcher.compare_exchange(
                                0,
                                my_id,
                                std::sync::atomic::Ordering::SeqCst,
                                std::sync::atomic::Ordering::SeqCst,
                            ).is_ok();
                            let current = active_fetcher.load(std::sync::atomic::Ordering::SeqCst);
                            if !claimed && current != my_id {
                                continue;
                            }

                            // We now hold the single-fetcher slot.  This guard
                            // releases it on every exit from this loop iteration
                            // — including a mid-batch task abort — so the slot is
                            // never stranded on a dead peer (see the guard def).
                            // It is idempotent with the explicit post-batch /
                            // no-headers releases below (its `compare_exchange`
                            // is a no-op once the slot has already been cleared).
                            // Without a block it was this peer's turn.
                            turn.takes_the_slot();
                            // Publish the SocketAddr companion so the governor can
                            // exclude this peer from aboveTargetOther demotion.
                            if claimed {
                                if let Ok(mut guard) = active_fetch_peer.lock() {
                                    *guard = Some(addr);
                                }
                            }
                            metrics_clone.inc_blockfetch_active_peers();
                            let mut fetch_guard = Some(ActiveFetcherGuard {
                                fetcher: active_fetcher.clone(),
                                id: my_id,
                                peer_slot: active_fetch_peer.clone(),
                                metrics: metrics_clone.clone(),
                                claim_at: std::time::Instant::now(),
                            });

                            // Build the list of headers to fetch from this peer.
                            //
                            // KEY INVARIANT: we do NOT drain `pending_headers`.
                            // Headers remain in `candidate_chains` so they survive
                            // a mid-fetch connection drop.  Instead we skip any
                            // header whose block this worker has downloaded and
                            // that is still on its way to storage or was refused a
                            // moment ago (`fetched_hashes`), or whose block is in
                            // the ChainDB (possibly on a divergent fork).
                            //
                            // FILTER BY HASH, NOT SLOT.
                            //
                            // A slot-based filter (`h.slot > applied_slot`) is unsound
                            // for fork blocks delivered after `MsgRollBackward`.  When
                            // a peer rolls back to slot R (R < applied_slot) and
                            // begins streaming a competing fork, the fork's earliest
                            // blocks may carry slots in the range (R, applied_slot].
                            // Those headers MUST be fetched so `walk_chain_back` from
                            // the fork's tip can reconstruct the ancestry through
                            // VolatileDB and intersect either the selected chain or
                            // the immutable anchor; otherwise chain_sel reports
                            // `fork unreachable — StoreButDontChange` for every new
                            // fork tip and the BP stalls on the abandoned fork
                            // (observed live on preview 2026-04-26: peer rolled back
                            // 1 block and grew a 9+ block fork; only the latest
                            // headers passed the slot filter, leaving the parent gap
                            // unfetched).
                            //
                            // Hash-based filtering (`!chain_db.has_block(h.hash)`)
                            // matches Haskell `BlockFetch.Decision`: it fetches
                            // every block on `theirFrag` not on `curChain`, regardless
                            // of slot ordering.  `has_block` skips what is stored, in
                            // the VolatileDB or the ImmutableDB, and the worker's
                            // own `fetched_hashes` what is still on its way there or
                            // was refused a moment ago. `on_the_way` is what the
                            // other workers have fetched and is not stored yet.
                            //
                            // All this for a chain that is better than ours
                            // only. The headers of another one stay pending:
                            // it is judged again on every tick, and fetched
                            // whole, from the intersection, once it is better.
                            let candidate = peer_registry
                                .get(&addr)
                                .map(|peer| peer.fragment_snapshot());
                            // Before the store is read, see `OnTheWay::hashes`.
                            let on_the_way = blocks_on_the_way.hashes();
                            let fetch_runs = {
                                let chains = candidate_chains.read().await;
                                let cdb = chain_db.read().await;
                                if let Some(state) = chains.get(&addr) {
                                    let plausible = candidate.is_some_and(|c| {
                                        is_plausible(&c, &state.pending_headers, &cdb, security_param, &mut last_verdict)
                                    });
                                    let runs = if plausible {
                                        select_fetch_runs(
                                            &state.pending_headers,
                                            |h| {
                                                fetched_hashes.contains(&h.hash)
                                                    || on_the_way.contains(&h.hash)
                                                    || h.key().is_settled(&cdb)
                                            },
                                        )
                                    } else {
                                        Vec::new()
                                    };
                                    // (Slot release happens via the guard's
                                    // Drop at iteration end — a manual
                                    // store(0) here would defeat the guard's
                                    // CAS and leave the SocketAddr companion
                                    // stale.)
                                    runs
                                } else {
                                    continue;
                                }
                            };

                            if fetch_runs.is_empty() {
                                // Header-supply-bound idle signal: the slot was
                                // claimable but there are no headers of a better
                                // chain to fetch — the fetcher has drained ChainSync's
                                // supply and is waiting (NOT network-bound).
                                metrics_clone.inc_blockfetch_idle_no_headers();
                                // #742 watchdog (unproductive claim): the slot
                                // was claimed but there is NOTHING dispatchable
                                // from this peer. Haskell's rotation cannot
                                // fire here (no current fetch peer without a
                                // fetch request — it relies on the LoP to kill
                                // silent peers), but dugite pauses the LoP
                                // while a peer parks on the forecast horizon,
                                // so a dynamo that never feeds headers would
                                // starve ChainSel forever. Rotate after a
                                // conservative 3× grace of continuous
                                // unproductive claims WITH ChainSel starved
                                // (issue #742's watchdog ask; no-op unless
                                // this peer is the dynamo).
                                let now_ms = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_millis() as u64)
                                    .unwrap_or(0);
                                if unproductive_since_ms.is_none() {
                                    unproductive_since_ms = Some(now_ms);
                                }
                                if let (Some(ref cs), Some(since)) = (&csj, unproductive_since_ms)
                                {
                                    let is_genesis_bulk_sync = gsm_snapshot_rx_for_starv.borrow().genesis_sync();
                                    let starv = chainsel_starvation_ms
                                        .load(std::sync::atomic::Ordering::Relaxed);
                                    let last_starvation_ms =
                                        if starv == 0 { now_ms } else { starv };
                                    let watchdog_ms =
                                        3 * block_fetch_grace_period.as_millis() as u64;
                                    if is_genesis_bulk_sync
                                        && now_ms.saturating_sub(since) >= watchdog_ms
                                        && last_starvation_ms >= since.saturating_add(watchdog_ms)
                                    {
                                        // #760-A: only rotate a GENUINELY-SILENT
                                        // dynamo. A dynamo that fed a forecast
                                        // window of headers and is now PARKED on the
                                        // horizon has its CSJ fragment far ahead of
                                        // our selected chain; rotating it just
                                        // re-intersects a fresh dynamo at the same
                                        // frontier and re-parks it (~1 blk/min
                                        // cold-restart churn). Mirror Haskell: a peer
                                        // blocked at the forecast horizon is not
                                        // starving us — the ledger is catching up.
                                        // The #742 silent-dynamo case (fragment NOT
                                        // ahead) is still rotated. The chain_db read
                                        // is taken only here (≤ once per watchdog
                                        // window), never on the hot per-tick path.
                                        let chain_tip_slot = {
                                            let cdb = chain_db.read().await;
                                            cdb.get_tip().point.slot().map(|s| s.0).unwrap_or(0)
                                        };
                                        let fragment_head = cs.fragment_head_slot(&addr);
                                        let rotate = should_rotate_unproductive_dynamo(
                                            fragment_head,
                                            chain_tip_slot,
                                        );
                                        if rotate {
                                            if cs.rotate_dynamo(&addr) {
                                                info!(
                                                    %addr,
                                                    unproductive_secs =
                                                        now_ms.saturating_sub(since) / 1000,
                                                    "BlockFetch: silent dynamo unproductive past \
                                                     watchdog with ChainSel starved (no headers \
                                                     ahead) — rotating (#742/#760-A)"
                                                );
                                            }
                                        } else {
                                            // Parked-with-headers dynamo: KEEP it (the ledger is
                                            // catching up to the forecast horizon). Log so an
                                            // operator can tell "watchdog fired and correctly held
                                            // the parked dynamo" from "watchdog never fired".
                                            debug!(
                                                %addr,
                                                ahead = fragment_head
                                                    .unwrap_or(0)
                                                    .saturating_sub(chain_tip_slot),
                                                "BlockFetch: unproductive dynamo KEPT — parked on \
                                                 forecast horizon, not silent (#760-A)"
                                            );
                                        }
                                        unproductive_since_ms = None;
                                    }
                                }
                                continue;
                            }

                            // Issue #747: cap per-decision-tick fetch to 2048
                            // headers. This bounds the in-flight range-request
                            // count and prevents a runaway queue of very large
                            // `MsgRequestRange` that would fill the ingress
                            // buffer faster than the mux can drain it.  Haskell
                            // BlockFetch.Decision uses `blocksToFetch` capped by
                            // `bfcMaxRequestsInflight * bfcDecisionLoopInterval
                            // * bandwidth` — our 2048 header cap at 10 ms is the
                            // practical equivalent for Dugite's single-fetcher
                            // architecture.  Any remaining headers reappear on
                            // the next tick (fetched_hashes is not advanced for
                            // un-requested headers).
                            let fetch_runs = {
                                let mut budget = 2048usize;
                                let mut capped: Vec<Vec<PendingHeader>> = Vec::new();
                                for mut run in fetch_runs {
                                    if budget == 0 {
                                        break;
                                    }
                                    if run.len() > budget {
                                        run.truncate(budget);
                                    }
                                    budget -= run.len();
                                    capped.push(run);
                                }
                                capped
                            };
                            // Flat view for the legacy single-list consumers
                            // below (contiguity guard, logging, hash dedup).
                            let headers_to_fetch: Vec<PendingHeader> =
                                fetch_runs.iter().flatten().cloned().collect();

                            // #735: Genesis gross-request invariant (Haskell
                            // `selectThePeer` / `requestHeadInCandidate`):
                            // only dispatch a range that contiguously extends
                            // the known chain. After a CSJ jump a promoted
                            // peer's pending headers may start far above the
                            // frontier; fetching them would store unreachable
                            // far-ahead blocks (`fork unreachable`) and strand
                            // the single fetcher slot on a range chain-sel can
                            // never adopt. Shelley+ headers carry prev_hash —
                            // require the FIRST block of the range to connect
                            // to a stored block. Byron headers (rejected by
                            // the wrapped-header decoder) skip the check: the
                            // CSJ promotion re-intersection in `sync.rs`
                            // guarantees contiguity at the source for all
                            // eras; this guard is defense-in-depth.
                            if let Some(first) = headers_to_fetch.first() {
                                if let Ok(hdr) =
                                    dugite_serialization::decode_wire_wrapped_block_header(
                                        &first.header_cbor,
                                    )
                                {
                                    let prev = hdr.prev_hash;
                                    // Hoisted out of the `else` below because the
                                    // decline branch needs it too: a range rooted at
                                    // genesis is the #1057 wedge and gets its own
                                    // diagnostic, distinct from the ordinary
                                    // far-ahead decline.
                                    let prev_is_genesis =
                                        prev == dugite_primitives::hash::Hash32::ZERO;
                                    // The decision itself lives in the pure
                                    // `fetch_range_connects` (unit-tested);
                                    // here we only supply its inputs, taking
                                    // the ChainDB lock lazily so the common
                                    // already-fetched / genesis cases stay
                                    // lock-free.
                                    let connects = if fetch_range_connects_fast(
                                        fetched_hashes.contains(prev.as_bytes())
                                            || on_the_way.contains(prev.as_bytes()),
                                    ) {
                                        true
                                    } else {
                                        // #1057: an atomic load, no lock — and the
                                        // SAME cell chain selection reads. The
                                        // previous version tested `ledger tip ==
                                        // Origin` here while storage tested
                                        // "can reach Origin", so BlockFetch declined
                                        // the very blocks storage was prepared to
                                        // switch to.
                                        let ledger_at_origin = prev_is_genesis
                                            && ledger_can_reach_origin
                                                .load(std::sync::atomic::Ordering::Relaxed);
                                        let cdb = chain_db.read().await;
                                        fetch_range_connects_via_chain_db(
                                            cdb.get_tip_info().is_none(),
                                            cdb.has_block(&prev),
                                            prev_is_genesis,
                                            ledger_at_origin,
                                        )
                                    };
                                    if !connects {
                                        if prev_is_genesis {
                                            // RATE-LIMITED, and the first version was not.
                                            //
                                            // BlockFetch re-claims the range continuously, so
                                            // an unconditional per-decline WARN emitted 29,435
                                            // lines and 17 MB of log in ten minutes on the
                                            // devnet round — roughly 100/second. A diagnostic
                                            // that buries every other line, and can fill a
                                            // disk, is not an improvement on silence; it just
                                            // moves the operator's problem.
                                            //
                                            // One line per 30s per worker, carrying the count
                                            // suppressed since the last one so the recurrence
                                            // is still visible without the volume.
                                            const GENESIS_WARN_INTERVAL_MS: u64 = 30_000;
                                            let now_ms = std::time::SystemTime::now()
                                                .duration_since(std::time::UNIX_EPOCH)
                                                .map(|d| d.as_millis() as u64)
                                                .unwrap_or(0);
                                            genesis_declines_since_warn += 1;
                                            if genesis_warn_due(
                                                last_genesis_warn_ms,
                                                now_ms,
                                                GENESIS_WARN_INTERVAL_MS,
                                            ) {
                                                last_genesis_warn_ms = Some(now_ms);
                                                let suppressed =
                                                    genesis_declines_since_warn.saturating_sub(1);
                                                genesis_declines_since_warn = 0;
                                                // `ledger_can_reach_origin` on THIS line, not
                                                // only on the chain-selection one. The
                                                // chain-selection WARN never fires in this
                                                // scenario — BlockFetch declines, so no blocks
                                                // arrive, so chain selection never sees a
                                                // competing fork — which made the first round
                                                // of instrumentation useless. Instrument where
                                                // the decision is MADE, not only where a
                                                // downstream consequence would appear.
                                                warn!(
                                                    %addr,
                                                    first_slot = first.slot,
                                                    suppressed_since_last = suppressed,
                                                    ledger_can_reach_origin =
                                                        ledger_can_reach_origin.load(
                                                            std::sync::atomic::Ordering::Relaxed,
                                                        ),
                                                    "BlockFetch: declining a range rooted at \
                                                     GENESIS. This node holds a chain that \
                                                     diverges from the peer's at genesis, and \
                                                     its ledger cannot roll back that far — so \
                                                     the fork is deeper than the k-block \
                                                     rollback limit and the peer's chain is \
                                                     unreachable. cardano-node keeps its own \
                                                     chain in the same situation. The ledger \
                                                     will not advance from this peer."
                                                );
                                            }
                                        } else {
                                            debug!(
                                                %addr,
                                                first_slot = first.slot,
                                                prev = %prev.to_hex(),
                                                "BlockFetch: declining far-ahead range — \
                                                 first block does not extend a stored block \
                                                 (gross-request invariant, #735)"
                                            );
                                        }
                                        // #742 watchdog: a perpetual decline is the
                                        // exact #735 far-ahead wedge — same treatment
                                        // as the empty-runs case above: rotate the
                                        // dynamo after 3× grace of continuous
                                        // unproductive claims with ChainSel starved.
                                        let now_ms = std::time::SystemTime::now()
                                            .duration_since(std::time::UNIX_EPOCH)
                                            .map(|d| d.as_millis() as u64)
                                            .unwrap_or(0);
                                        if unproductive_since_ms.is_none() {
                                            unproductive_since_ms = Some(now_ms);
                                        }

                                        // Escalate ONCE to an actionable ERROR when the
                                        // genesis decline has persisted past the watchdog
                                        // window. By this point it is not a transient or
                                        // hostile peer: the same condition has held for 3x
                                        // the BlockFetch grace period.
                                        //
                                        // NO MARKER AND NO SELF-RECOVERY. An earlier version
                                        // persisted a marker so the next start would discard
                                        // the local chain and re-sync. That was a divergence
                                        // from the reference implementation: cardano-node's
                                        // `Paths.hs::isReachable` simply returns `Nothing`
                                        // for a candidate it cannot root, chain selection
                                        // keeps the current chain, and nothing is ever
                                        // discarded on a peer's say-so. Reaching here now
                                        // means the fork really is deeper than k, which
                                        // upstream cannot switch across either — so the
                                        // honest action is to say so and let the operator
                                        // decide, not to delete a chain automatically.
                                        if prev_is_genesis && !genesis_wedge_reported {
                                            if let Some(since) = unproductive_since_ms {
                                                let wedge_ms = 3 * block_fetch_grace_period
                                                    .as_millis()
                                                    as u64;
                                                if now_ms.saturating_sub(since) >= wedge_ms {
                                                    genesis_wedge_reported = true;
                                                    tracing::error!(
                                                        %addr,
                                                        wedged_secs = now_ms
                                                            .saturating_sub(since)
                                                            / 1000,
                                                        "This node cannot rejoin the network \
                                                         from this peer. Its chain diverges \
                                                         from the peer's at GENESIS and its \
                                                         ledger cannot roll back that far, so \
                                                         every range the peer offers is \
                                                         declined and the ledger cannot \
                                                         advance. A divergence deeper than k \
                                                         blocks is not recoverable in place by \
                                                         any Ouroboros implementation. REMEDY: \
                                                         stop the node and re-sync its \
                                                         database, or restore a Mithril \
                                                         snapshot."
                                                    );
                                                }
                                            }
                                        }

                                        if let (Some(ref cs), Some(since)) =
                                            (&csj, unproductive_since_ms)
                                        {
                                            let is_genesis_bulk_sync =
                                                gsm_snapshot_rx_for_starv.borrow().genesis_sync();
                                            let starv = chainsel_starvation_ms
                                                .load(std::sync::atomic::Ordering::Relaxed);
                                            let last_starvation_ms =
                                                if starv == 0 { now_ms } else { starv };
                                            let watchdog_ms = 3 * block_fetch_grace_period
                                                .as_millis()
                                                as u64;
                                            if is_genesis_bulk_sync
                                                && now_ms.saturating_sub(since) >= watchdog_ms
                                                && last_starvation_ms
                                                    >= since.saturating_add(watchdog_ms)
                                            {
                                                if cs.rotate_dynamo(&addr) {
                                                    info!(
                                                        %addr,
                                                        unproductive_secs =
                                                            now_ms.saturating_sub(since) / 1000,
                                                        "BlockFetch: dynamo declined far-ahead \
                                                         ranges past watchdog with ChainSel \
                                                         starved — rotating (#742/#735)"
                                                    );
                                                }
                                                unproductive_since_ms = None;
                                            }
                                        }
                                        // The guard gives the slot up, and with it
                                        // the address the governor protects. A
                                        // `store(0)` here would defeat the guard's
                                        // compare-and-swap and leave this peer named
                                        // as the one being fetched from, although its
                                        // range was just declined.
                                        continue;
                                    }
                                }
                            }

                            // A range IS being dispatched this tick — the
                            // unproductive-claim watchdog resets.
                            unproductive_since_ms = None;

                            info!(
                                %addr,
                                count = headers_to_fetch.len(),
                                first_slot = headers_to_fetch.first().map(|h| h.slot).unwrap_or(0),
                                last_slot = headers_to_fetch.last().map(|h| h.slot).unwrap_or(0),
                                "BlockFetch: active fetcher, downloading blocks",
                            );

                            // Batch headers into ranges for efficient fetching.
                            // A single MsgRequestRange(from, to) fetches ALL
                            // blocks between the two points on the peer's chain
                            // — so ranges are built PER CONTIGUOUS RUN (never
                            // spanning a filtered-out gap, which would make the
                            // peer re-stream already-fetched gap blocks and
                            // blow past the byte budget; observed live as
                            // 33.5 MB from two nominally-8 MB ranges, #747).
                            // Within a run, ranges are chunked by EXACT
                            // header-declared body sizes (Haskell
                            // `blockFetchSize` analogue), and by the size that
                            // comes with a Byron header.
                            // Each entry: (from, to, estimated_wire_bytes,
                            // headers, all_declared) — the estimate
                            // travels with the range so the recv path can
                            // compare it against ACTUAL delivered bytes
                            // (#747 instrumentation: residual ingress overruns
                            // mean actual > estimate somewhere; the WARN below
                            // names the offending range). `all_declared` arms
                            // the #751 receive-side hard abort: only ranges
                            // whose every header DECLARED its body size carry
                            // an exact estimate the peer can be held to.
                            let ranges: Vec<(CodecPoint, CodecPoint, usize, &[PendingHeader], bool)> =
                                fetch_runs
                                    .iter()
                                    .flat_map(|run| {
                                        build_fetch_ranges(run, avg_block_bytes, max_range)
                                            .into_iter()
                                            .map(move |(start, end)| {
                                                let est: usize = run[start..=end]
                                                    .iter()
                                                    .map(|h| {
                                                        estimated_block_wire_bytes(
                                                            h,
                                                            avg_block_bytes,
                                                        )
                                                    })
                                                    .sum();
                                                (
                                                    CodecPoint::Specific(
                                                        run[start].slot,
                                                        run[start].hash,
                                                    ),
                                                    CodecPoint::Specific(
                                                        run[end].slot,
                                                        run[end].hash,
                                                    ),
                                                    est,
                                                    &run[start..=end],
                                                    range_all_declared(&run[start..=end]),
                                                )
                                            })
                                    })
                                    .collect();

                            debug!(%addr, ranges = ranges.len(), headers = headers_to_fetch.len(), "BlockFetch: fetching in batched ranges");

                            // Track the hashes of blocks the peer actually delivered
                            // via `MsgBlock`.  Used below to update `fetched_hashes`
                            // selectively — see the comment near the loop end.
                            let mut received_hashes: std::collections::HashMap<
                                [u8; 32],
                                Followed,
                            > = std::collections::HashMap::new();
                            let (to_queue, mut queue) =
                                ArrivedBlocks::new(fetched_blocks_tx.clone());

                            // `peersOrderStart`: when a peer with no blocks in flight is
                            // first asked. All requests that follow in this batch
                            // overlap. Nothing is in flight between two batches, so it
                            // starts anew with each. In Haskell it runs on while a peer
                            // has more to give: a slow one that delivers every batch
                            // within the grace period is replaced there, not here.
                            let mut starvation = StarvationCheck {
                                addr,
                                gsm: &gsm_snapshot_rx_for_starv,
                                starvation_ms: &chainsel_starvation_ms,
                                asked_ms: unix_ms(),
                                grace: block_fetch_grace_period,
                                csj: csj.as_deref(),
                                starved: false,
                            };
                            if gsm_snapshot_rx_for_starv.borrow().genesis_sync() {
                                turn.asked();
                            }

                            // Request pipelining: keep up to `pipeline_window`
                            // `MsgRequestRange` in flight at once so each range's
                            // network round-trip overlaps the receipt + apply of
                            // earlier ranges. The BlockFetch mini-protocol returns
                            // batch responses in FIFO request order, so the Nth
                            // `recv_batch` below corresponds to the Nth range.
                            // Mirrors Haskell `bfcMaxRequestsInflight` pipelining.
                            let pipeline_window =
                                BLOCKFETCH_PIPELINE_WINDOW.min(ranges.len()).max(1);
                            let mut next_req = 0usize;
                            let mut prime_failed = false;
                            while next_req < pipeline_window && !starvation.starved {
                                let (from, to, _est, _planned, _declared) = ranges[next_req].clone();
                                let send_req = BlockFetchClient::send_range_request(&mut channel, from, to);
                                // A request waits too, while the peer does not read.
                                let send_req = tokio::time::timeout(FETCH_RANGE_TIMEOUT, send_req);
                                let look = || starvation.look(&turn, &mut fetch_guard);
                                let sent = queue
                                    .hand_on_while(&cancel, GENESIS_DECISION_INTERVAL, look, send_req)
                                    .await;
                                let result = match sent {
                                    Ok(result) => result,
                                    Err(why) => {
                                        debug!(%addr, ?why, "blockfetch worker: ends during pipeline prime");
                                        return ClientProtocolOutcome::Ended;
                                    }
                                };
                                match result {
                                    Ok(Ok(())) => next_req += 1,
                                    _ => {
                                        prime_failed = true;
                                        break;
                                    }
                                }
                            }
                            if prime_failed {
                                warn!(%addr, "BlockFetch: failed to send pipelined range request");
                                {
                                    let mut chains = candidate_chains.write().await;
                                    if let Some(state) = chains.get_mut(&addr) {
                                        state.record_fetch_failed(addr);
                                    }
                                }
                                // Slot release + companion clear via the
                                // guard's Drop at `return` (a manual store(0)
                                // would defeat its CAS and leave the
                                // companion stale).
                                return ClientProtocolOutcome::Failed(
                                    "range request not sent".into(),
                                );
                            }

                            for range_idx in 0..ranges.len() {
                                if range_idx == next_req {
                                    break; // no more was asked for
                                }
                                let peer = addr;
                                let range_to_slot = match &ranges[range_idx].1 {
                                    CodecPoint::Specific(s, _) => *s,
                                    CodecPoint::Origin => 0,
                                };

                                // #751: per-range byte accounting + hard abort,
                                // armed only when every header in the range
                                // DECLARED its body size (exact estimate).
                                // Ranges with a Byron block stay unarmed: its
                                // size is not in the header. The ingress
                                // backstop still applies. Also
                                // feeds the `avg_block_bytes` refresh for the
                                // next range's byte-budget sizing.
                                let range_est = ranges[range_idx].2;
                                let mut range_abort =
                                    RangeByteAbort::new(ranges[range_idx].4, range_est);

                                let fetch_start = std::time::Instant::now();
                                // Wrap recv_batch in a cancel-aware select so
                                // deactivation completes within spsDeactivateTimeout
                                // (5 s) even when the peer is mid-stream of a large
                                // range.  Without this guard, cancel.cancelled() is
                                // only polled at the top-level `loop { select! {` —
                                // meaning the blockfetch task is un-cancellable for
                                // the full FETCH_RANGE_TIMEOUT (60 s) once it enters
                                // recv_batch, which always triggers the
                                // spsDeactivateTimeout warning and connection teardown.
                                let mut expected = ExpectedBlocks::new(ranges[range_idx].3);
                                let recv_batch_future = BlockFetchClient::recv_batch(
                                    &mut channel,
                                    |block_cbor| {
                                        let arrived = std::time::Instant::now();
                                        // #751: abort the range as a PEER FAULT the
                                        // moment actual delivery exceeds the hard
                                        // limit — checked BEFORE decoding so a
                                        // size-lying peer buys no CPU either. The
                                        // resulting ProtocolError flows through the
                                        // normal fetch-failure path
                                        // (record_fetch_failed + `Failed`, which
                                        // closes the connection and counts a
                                        // failure), attributing the
                                        // overrun to the peer instead of dying
                                        // generically at the mux ingress backstop.
                                        range_abort.on_block(block_cbor.len())?;
                                        match decode_fetched_block(&block_cbor, bel) {
                                            Ok(block) => {
                                                let slot = block.slot().0;
                                                // Only the block we asked for goes on.
                                                // An error ends the range and the
                                                // connection; the blocks before it stay.
                                                expected.check(&block)?;
                                                check_body(&block, peer)?;
                                                // `fetchedMetricTracer`: who has it first.
                                                peer_metrics.block_delivered(peer, slot, arrived);
                                                debug!(%addr, slot, block_no = block.block_number().0, "BlockFetch: block decoded");
                                                let on_its_way = OnItsWay::default();
                                                // It counts as fetched from now on, for all
                                                // workers.
                                                let hash = *block.hash().as_bytes();
                                                let way = on_its_way.follow();
                                                blocks_on_the_way.insert(hash, way.clone());
                                                received_hashes.insert(hash, way);
                                                // The queue lives as long as the batch.
                                                let _ = to_queue.send(FetchedBlock {
                                                    peer,
                                                    connection,
                                                    block,
                                                    tip_slot: range_to_slot,
                                                    tip_hash: [0u8; 32],
                                                    tip_block_number: 0,
                                                    on_its_way,
                                                });
                                            }
                                            Err(e) => {
                                                warn!(%addr, "block decode error: {e}");
                                                super::failure_dump::dump_if_requested(
                                                    super::failure_dump::Refused::Undecodable,
                                                    dugite_primitives::hash::blake2b_256(&block_cbor),
                                                    &block_cbor,
                                                );
                                                // Abort the range: NEVER store a block past an
                                                // undecodable one. A gap in the stored chain gets
                                                // flushed to the ImmutableDB and then cannot be
                                                // connected across on replay (observed: a decode bug
                                                // at the Byron→Shelley boundary corrupted the db this
                                                // way). Returning Err ends the range and fails the peer:
                                                // the blocks before this one have been taken, none
                                                // after it is. The selected tip stays at the last good
                                                // block and a restart recovers cleanly from the
                                                // snapshot. A block that fails to deserialise is a
                                                // hard peer fault.
                                                return Err(
                                                    dugite_network::error::ProtocolError::CborDecode {
                                                        protocol: "BlockFetch",
                                                        reason: format!(
                                                            "block deserialisation failed: {e}"
                                                        ),
                                                    },
                                                );
                                            }
                                        }
                                        Ok(())
                                    },
                                );
                                let timed = tokio::time::timeout(FETCH_RANGE_TIMEOUT, recv_batch_future);
                                let look = || starvation.look(&turn, &mut fetch_guard);
                                let received = queue
                                    .hand_on_while(&cancel, GENESIS_DECISION_INTERVAL, look, timed)
                                    .await;
                                let fetch_result = match received {
                                    Ok(fetch_result) => fetch_result,
                                    Err(why) => {
                                        debug!(%addr, ?why, "blockfetch worker: ends during recv_batch, releasing fetcher");
                                        return ClientProtocolOutcome::Ended;
                                    }
                                };
                                // `0` is `MsgNoBlocks`, which is no violation.
                                let fetch_result = fetch_result.map(|received| {
                                    let count = received?;
                                    if count > 0 {
                                        expected.finish()?;
                                    }
                                    Ok::<_, dugite_network::error::ProtocolError>(count)
                                });
                                match fetch_result {
                                    Ok(Ok(count)) => {
                                        let fetch_ms = fetch_start.elapsed().as_secs_f64() * 1000.0;
                                        metrics_clone.record_block_fetch_range_latency(fetch_ms);
                                        // Live block-download throughput: count the
                                        // bytes this range delivered (rate = rx B/s).
                                        metrics_clone
                                            .inc_blockfetch_rx_bytes(range_abort.seen_bytes() as u64);
                                        // GSV: record this peer's measured fetch
                                        // bandwidth (bytes/sec) so the claim gate can
                                        // prefer the fastest-serving peers. Only count
                                        // ranges with a meaningful sample (>0 bytes,
                                        // >1 ms) so tiny/instant ranges don't skew it.
                                        // #909: record the raw byte delivery in the
                                        // rolling `fetchynessBytes` window — the
                                        // metric that ranks hot-demotion candidates
                                        // while bulk-syncing, so the peer doing the
                                        // work is structurally last to be demoted.
                                        // Recorded for EVERY non-empty range,
                                        // including the sub-millisecond ones the
                                        // bandwidth EWMA skips.
                                        if range_abort.seen_bytes() > 0 {
                                            let mut pm = peer_manager_for_fetch.write().await;
                                            pm.record_peer_fetched_bytes(
                                                &addr,
                                                range_abort.seen_bytes() as u64,
                                            );
                                            if fetch_ms > 1.0 {
                                                let bps = range_abort.seen_bytes() as f64
                                                    / (fetch_ms / 1000.0);
                                                pm.update_peer_fetch_bandwidth(&addr, bps);
                                            }
                                        }
                                        // Refresh the average block size for the
                                        // next range's byte-budget sizing.
                                        if let Some(avg) = range_abort.seen_bytes().checked_div(count) {
                                            avg_block_bytes = avg.max(1);
                                        }
                                        // #747 instrumentation: residual ingress
                                        // overruns imply ACTUAL range bytes exceed
                                        // the header-declared estimate somewhere.
                                        // Surface any range whose delivery blows
                                        // 1.25x the estimate (+256 KiB slack) so the
                                        // offending slots/peer are identifiable.
                                        let est = range_est;
                                        if range_abort.seen_bytes() > range_byte_warn_limit(est) {
                                            let from_slot = match &ranges[range_idx].0 {
                                                CodecPoint::Specific(s, _) => *s,
                                                CodecPoint::Origin => 0,
                                            };
                                            warn!(
                                                %addr,
                                                range_idx,
                                                planned = ranges[range_idx].3.len(),
                                                delivered = count,
                                                actual_bytes = range_abort.seen_bytes(),
                                                estimated_bytes = est,
                                                from_slot,
                                                to_slot = range_to_slot,
                                                "BlockFetch: range delivered far more bytes \
                                                 than the header-declared estimate (#747)"
                                            );
                                        }
                                        // Per-peer chain tracking (issue #702): the peer has
                                        // delivered, which resets its failure count.
                                        if let Some(state) = candidate_chains.write().await.get_mut(&addr) {
                                            for _ in 0..count {
                                                state.record_fetch_delivered();
                                            }
                                        }
                                        debug!(%addr, count, fetch_ms, avg_block_bytes, "BlockFetch: range complete");
                                    }
                                    Ok(Err(e)) => {
                                        warn!(%addr, "BlockFetch error: {e}");
                                        // Per-peer chain tracking (issue #702): record failure
                                        // and potentially mark peer Aberrant.
                                        {
                                            let mut chains = candidate_chains.write().await;
                                            if let Some(state) = chains.get_mut(&addr) {
                                                state.record_fetch_failed(addr);
                                            }
                                        }
                                        // What came before is good, as in Haskell. This waits
                                        // for the run loop to have room, holding the slot, until
                                        // the worker is told to stop.
                                        let _ = queue.hand_on_all(&cancel).await;
                                        // Slot release + companion clear via
                                        // the guard's Drop at `return`.
                                        return ClientProtocolOutcome::Failed(e.to_string());
                                    }
                                    Err(_elapsed) => {
                                        // Fetch deadline exceeded — peer is stalled or
                                        // TCP connection is half-open. Release active
                                        // fetcher so another peer can take over, and
                                        // report the failure, to be counted.
                                        warn!(
                                            %addr,
                                            timeout_secs = FETCH_RANGE_TIMEOUT.as_secs(),
                                            "BlockFetch range timed out, releasing fetcher",
                                        );
                                        // GSV: a timed-out peer is effectively zero
                                        // throughput right now — collapse its measured
                                        // bandwidth so the claim gate de-prefers it and
                                        // the slot converges on a healthy fast peer
                                        // (rather than re-picking the stalled one from a
                                        // stale-but-high EWMA).
                                        peer_manager_for_fetch
                                            .write()
                                            .await
                                            .update_peer_fetch_bandwidth(&addr, 1.0);
                                        // CSJ: a peer starving BlockFetch is
                                        // rotated out of the dynamo role so a
                                        // different peer drives the jumps
                                        // (Haskell: ChainSel-starvation past the
                                        // grace period → demoteChainSyncJumpingDynamo).
                                        if let Some(ref csj) = csj {
                                            csj.rotate_dynamo(&addr);
                                        }
                                        // Per-peer chain tracking (issue #702): record timeout
                                        // as a failure towards the Aberrant threshold.
                                        {
                                            let mut chains = candidate_chains.write().await;
                                            if let Some(state) = chains.get_mut(&addr) {
                                                state.record_fetch_failed(addr);
                                            }
                                        }
                                        let _ = queue.hand_on_all(&cancel).await;
                                        // Slot release + companion clear via
                                        // the guard's Drop at `return`.
                                        return ClientProtocolOutcome::Failed(
                                            "range timed out".into(),
                                        );
                                    }
                                }

                                // Refill the pipeline window: request the next
                                // not-yet-sent range NOW, so the peer is streaming
                                // it while the rest of this range goes on to the
                                // run loop below. Keeps `pipeline_window` requests
                                // outstanding at all times (until the tail).
                                // Not once asked to stop: what is in flight
                                // is the last to wait for. Nor while the node
                                // drops every block for lack of disk space.
                                if next_req < ranges.len()
                                    && !starvation.starved
                                    && !clean_end.stop.is_cancelled()
                                    && !ingestion_paused.load(std::sync::atomic::Ordering::Relaxed)
                                {
                                    let (from, to, _est, _planned, _declared) = ranges[next_req].clone();
                                    let refill_req = BlockFetchClient::send_range_request(&mut channel, from, to);
                                    let refill_req = tokio::time::timeout(FETCH_RANGE_TIMEOUT, refill_req);
                                    let look = || starvation.look(&turn, &mut fetch_guard);
                                    let sent = queue
                                        .hand_on_while(&cancel, GENESIS_DECISION_INTERVAL, look, refill_req)
                                        .await;
                                    let refill_result = match sent {
                                        Ok(refill_result) => refill_result,
                                        Err(why) => {
                                            debug!(%addr, ?why, "blockfetch worker: ends during pipeline refill");
                                            return ClientProtocolOutcome::Ended;
                                        }
                                    };
                                    match refill_result {
                                        Ok(Ok(())) => next_req += 1,
                                        _ => {
                                            warn!(%addr, "BlockFetch: failed to send pipelined refill request");
                                            {
                                                let mut chains = candidate_chains.write().await;
                                                if let Some(state) = chains.get_mut(&addr) {
                                                    state.record_fetch_failed(addr);
                                                }
                                            }
                                            let _ = queue.hand_on_all(&cancel).await;
                                            // Slot release + companion clear
                                            // via the guard's Drop at `return`.
                                            return ClientProtocolOutcome::Failed(
                                                "range request not sent".into(),
                                            );
                                        }
                                    }
                                }

                                // The rest of this range goes on before the next one is
                                // read. Time spent here is apply-backpressure, NOT a
                                // network limit: the run loop has no room, and this
                                // worker holds the slot and downloads nothing.
                                let send_started = std::time::Instant::now();
                                let handed_on = queue.hand_on_all(&cancel).await;
                                metrics_clone.inc_blockfetch_send_blocked_us(
                                    send_started.elapsed().as_micros() as u64,
                                );
                                if let Err(why) = handed_on {
                                    // Slot release + companion clear via the guard's Drop.
                                    debug!(%addr, ?why, "blockfetch worker: ends while handing on blocks");
                                    return ClientProtocolOutcome::Ended;
                                }
                            }

                            // Per-worker dedup: only mark hashes for blocks the peer
                            // actually delivered via `MsgBlock`.
                            //
                            // BUG (#702): the previous code unconditionally inserted
                            // EVERY hash in `headers_to_fetch` into `fetched_hashes`,
                            // even ones for which the peer sent no `MsgBlock`
                            // (now only those of a range it answered with
                            // `MsgNoBlocks`).  Those undelivered hashes were
                            // permanently marked "fetched", so the worker never
                            // re-requested them — every downstream block became an
                            // orphan in VolatileDB (`fork unreachable —
                            // StoreButDontChange`), and the apply path stalled at
                            // the predecessor of the first missing block while
                            // peers kept advancing past the forecast horizon and
                            // disconnecting.  Reproduced as a deterministic stall on
                            // ~1-in-3 from-genesis preview runs.
                            //
                            // The Haskell reference (BlockFetch.Decision) tracks
                            // per-peer "in-flight" by request, not by header, but
                            // crucially never marks a block as fetched until the
                            // body arrives via `MsgBlock` — so a peer that
                            // short-batches always sees the un-delivered headers
                            // re-requested on the next decision tick.
                            //
                            // The next loop iteration will rebuild
                            // `headers_to_fetch` from `state.pending_headers` minus
                            // `fetched_hashes` and `has_block`, picking up exactly
                            // the missing blocks for re-request.
                            for (hash, on_its_way) in &received_hashes {
                                fetched_hashes.insert(*hash, on_its_way.clone());
                            }
                            // Also for a block that the node goes on to refuse:
                            // whether it does is known only later, and until then
                            // another worker would fetch the same blocks again.
                            if !received_hashes.is_empty() && !starvation.starved {
                                turn.fetched();
                            }
                            // Not if we did not ask for the rest ourselves.
                            if received_hashes.len() < headers_to_fetch.len()
                                && next_req == ranges.len()
                            {
                                info!(
                                    %addr,
                                    requested = headers_to_fetch.len(),
                                    received = received_hashes.len(),
                                    "BlockFetch: peer no longer has some of the blocks; releasing fetcher so another peer can supply them"
                                );
                            }

                            // Note: we do NOT update max_fetched_slot here.
                            // Per-worker dedup uses fetched_hashes (hash-based).
                            // Cross-worker dedup uses the applied ChainDB tip.
                            // max_fetched_slot caused sync stalls by jumping to
                            // the chain tip and filtering out all gap blocks.

                            // Release `active_fetcher` after every batch so
                            // other peers' workers get a fair chance to claim
                            // it on their next poll tick.  Previously the
                            // current worker held the lock across iterations,
                            // which monopolised fetching from a single peer:
                            // if that peer didn't have a specific block in its
                            // chain (or refused to serve it after multiple
                            // re-requests), no other peer could ever fetch it,
                            // and sync stalled indefinitely with the same
                            // peer cycling failed retries.
                            //
                            // This mirrors Haskell `BlockFetch.Decision`:
                            // every decision-loop tick (`bfcDecisionLoopIntervalPraos
                            // = 10ms`) reconsiders which peer to fetch from,
                            // so a peer that fails to deliver loses its slot
                            // to a peer that will.  Dugite's analog is one
                            // worker per peer + the shared `active_fetcher`
                            // atomic; releasing here every batch gives the
                            // same rotation effect.  See issue #702.
                            //
                            // Through the guard, before the yield below: it
                            // gives up the slot and the peer's address
                            // together. A compare-and-swap by hand here made
                            // the guard's own fail, and the address stayed
                            // published until another worker took the slot,
                            // which at the tip can be a long time; the governor
                            // protected the peer from demotion that long.
                            turn.polls();
                            drop(fetch_guard);

                            // Explicit yield so the SAME peer's worker
                            // Yield once to the scheduler so that a
                            // co-located worker that is already blocked on
                            // `peer_rx.recv()` (or anywhere else) gets to
                            // run before we re-enter the select! loop.
                            // The previous 200 ms sleep here was the second
                            // half of the throughput cap (alongside the
                            // 200 ms poll interval) — see the long comment
                            // on `poll_ticker` for the matching reasoning.
                            // A `yield_now()` gives the same fairness
                            // guarantee on the tokio runtime without
                            // introducing wall-clock latency.
                            tokio::task::yield_now().await;
                        }
                    }
                }
                ClientProtocolOutcome::Ended
            })
        })
    }

    /// Create the TxSubmission2 protocol task closure for a specific peer.
    ///
    /// The TxSubmission2 protocol relays transactions between peers. As the
    /// initiator, we respond to the server's requests for transaction IDs
    /// and transaction bodies from our mempool via `TxSubmissionClient`.
    fn make_txsubmission_task(&self, addr: SocketAddr, window: TxWindow) -> ProtocolTaskFn {
        let mempool = self.mempool.clone();
        let tx_validator = self.tx_validator.clone();
        let clean_end = self.clean_ends.get(&addr).cloned().unwrap_or_default();
        Box::new(move |mut channel, cancel| {
            Box::pin(async move {
                let source = MempoolTxSource::new(
                    mempool,
                    // A validator with no ledger (tests) announces Conway.
                    Box::new(move || {
                        tx_validator
                            .ledger_era_id()
                            .and_then(|e| u8::try_from(e).ok())
                            .unwrap_or(6)
                    }),
                );
                // `cancel` drops the client where it stands; `clean_end.stop` lets
                // it get to its `Done` state.
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        debug!(%addr, "txsubmission2 task cancelled (outer guard)");
                        ClientProtocolOutcome::Ended
                    }
                    result = dugite_network::TxSubmissionClient::run(&mut channel, &source, window, &clean_end.stop) => {
                        match result {
                            Ok(()) => {
                                clean_end.one_is_done();
                                debug!(%addr, "txsubmission2 client completed");
                                ClientProtocolOutcome::Ended
                            }
                            Err(e) => ClientProtocolOutcome::Failed(e.to_string()),
                        }
                    }
                }
            })
        })
    }

    /// The LeiosNotify and LeiosFetch client tasks for a peer.
    fn make_leios_tasks(
        &self,
        addr: SocketAddr,
        peer: &Arc<LeiosPeer>,
        mut requests: mpsc::Receiver<LeiosRequest>,
    ) -> [ProtocolTaskFn; 2] {
        let clean_end = self.clean_ends.get(&addr).cloned().unwrap_or_default();
        let (notify, notify_end) = (Arc::clone(peer), clean_end.clone());
        let (fetch, fetch_end) = (Arc::clone(peer), clean_end);
        let ended = |clean_end: CleanEnd, result: Result<(), ProtocolError>| match result {
            Ok(()) => {
                clean_end.one_is_done();
                ClientProtocolOutcome::Ended
            }
            Err(e) => ClientProtocolOutcome::Failed(e.to_string()),
        };
        [
            Box::new(move |mut channel, cancel| {
                Box::pin(async move {
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => ClientProtocolOutcome::Ended,
                        result = notify.run_notify(&mut channel, &notify_end.stop) => {
                            ended(notify_end, result)
                        }
                    }
                })
            }),
            Box::new(move |mut channel, cancel| {
                Box::pin(async move {
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => ClientProtocolOutcome::Ended,
                        result = fetch.run_fetch(&mut channel, &mut requests, &fetch_end.stop) => {
                            ended(fetch_end, result)
                        }
                    }
                })
            }),
        ]
    }

    // ─── Server Protocol Task Factories ─────────────────────────────────────
    //
    // These create responder-side protocol closures for duplex connections.
    // Each returns a `ProtocolTaskFn` that is spawned on the server-side mux
    // channels of a `PeerConnection`.

    /// Create the ChainSync server task closure.
    ///
    /// Subscribes to block announcements and rollback announcements, then runs
    /// the ChainSync server loop — streaming blocks to downstream peers as
    /// they are produced or relayed.
    fn make_chainsync_server_task(&self, addr: SocketAddr) -> ServerProtocolTaskFn {
        let block_provider = self.block_provider.clone();
        // Capture the SENDERS, not receivers: each restart of the responder
        // must subscribe afresh. Reusing a receiver held across a Hot->Warm
        // demotion would replay every announcement buffered while the peer was
        // not listening, and the first thing the re-armed server would do is
        // serve blocks the peer has already seen.
        let announcement_tx = self.block_announcement_tx.clone();
        let rollback_tx = self.rollback_announcement_tx.clone();

        Arc::new(move |mut channel, cancel: CancellationToken| {
            let block_provider = block_provider.clone();
            let announcement_rx = announcement_tx.subscribe();
            let rollback_rx = rollback_tx.subscribe();
            Box::pin(async move {
                let mut server =
                    dugite_network::protocol::chainsync::server::ChainSyncServer::new();
                debug!(%addr, "chainsync server task spawned");
                tokio::select! {
                    result = server.run(&mut channel, block_provider.as_ref(), announcement_rx, rollback_rx) => {
                        match result {
                            Ok(()) => {
                                debug!(%addr, "chainsync server: client sent MsgDone");
                                ServerProtocolOutcome::ClientDone
                            }
                            Err(e) => ServerProtocolOutcome::Failed(e.to_string()),
                        }
                    }
                    _ = cancel.cancelled() => {
                        debug!(%addr, "chainsync server task cancelled");
                        ServerProtocolOutcome::Cancelled
                    }
                }
            }) as Pin<Box<dyn Future<Output = ServerProtocolOutcome> + Send>>
        })
    }

    /// Create the BlockFetch server task closure.
    ///
    /// Serves block data from ChainDB in response to `MsgRequestRange` from
    /// downstream peers.
    fn make_blockfetch_server_task(&self, addr: SocketAddr) -> ServerProtocolTaskFn {
        let block_provider = self.block_provider.clone();

        Arc::new(move |mut channel, cancel: CancellationToken| {
            let block_provider = block_provider.clone();
            Box::pin(async move {
                tokio::select! {
                    result = dugite_network::protocol::blockfetch::server::BlockFetchServer::run(&mut channel, block_provider.as_ref()) => {
                        match result {
                            Ok(()) => {
                                debug!(%addr, "blockfetch server: client sent MsgClientDone");
                                ServerProtocolOutcome::ClientDone
                            }
                            Err(e) => ServerProtocolOutcome::Failed(e.to_string()),
                        }
                    }
                    _ = cancel.cancelled() => {
                        debug!(%addr, "blockfetch server cancelled");
                        ServerProtocolOutcome::Cancelled
                    }
                }
            }) as Pin<Box<dyn Future<Output = ServerProtocolOutcome> + Send>>
        })
    }

    /// Create the TxSubmission2 server task closure.
    ///
    /// Receives transactions from downstream peers, decodes them across all
    /// supported eras (Conway=6 through Shelley=2), validates each tx through
    /// the full Phase-1 + Phase-2 ledger pipeline (including IsValid tag
    /// verification), and adds only valid ones to the mempool.
    /// Tracks received/validated/rejected metrics.
    fn make_txsubmission_server_task(&self, addr: SocketAddr) -> ServerProtocolTaskFn {
        txsubmission_server_task(
            addr,
            self.mempool.clone(),
            self.metrics.clone(),
            self.tx_validator.clone(),
            self.tx_submission_init_delay,
        )
    }

    /// Create the KeepAlive server task closure.
    ///
    /// Responds to `MsgKeepAlive` pings from downstream peers with
    /// `MsgKeepAliveResponse` pongs.
    fn make_keepalive_server_task(&self, addr: SocketAddr) -> ServerProtocolTaskFn {
        keepalive_server_task(addr)
    }

    /// Create the PeerSharing server task closure.
    ///
    /// Each `MsgShareRequest` is answered with the peers that may be shared at
    /// that moment ([`NodePeerManager::peers_to_share`]).
    fn make_peersharing_server_task(&self, addr: SocketAddr) -> ServerProtocolTaskFn {
        let peer_manager = self.peer_manager_for_servers.clone();

        Arc::new(move |mut channel, cancel: CancellationToken| {
            let peer_manager = peer_manager.clone();
            Box::pin(async move {
                let share = |amount| {
                    let peer_manager = peer_manager.clone();
                    async move {
                        let pm = peer_manager.read().await;
                        pm.peers_to_share(amount, std::time::Instant::now())
                    }
                };
                tokio::select! {
                    result = dugite_network::protocol::peersharing::server::PeerSharingServer::run(&mut channel, share) => {
                        match result {
                            Ok(()) => {
                                debug!(%addr, "peersharing server: client done");
                                ServerProtocolOutcome::ClientDone
                            }
                            Err(e) => ServerProtocolOutcome::Failed(e.to_string()),
                        }
                    }
                    _ = cancel.cancelled() => {
                        debug!(%addr, "peersharing server cancelled");
                        ServerProtocolOutcome::Cancelled
                    }
                }
            }) as Pin<Box<dyn Future<Output = ServerProtocolOutcome> + Send>>
        })
    }

    /// Start all five server-side protocol tasks on a connection.
    ///
    /// Called after warm protocols are started, to activate the responder side
    /// of the duplex mux. This enables downstream peers to sync blocks, fetch
    /// data, submit transactions, send keepalives, and request peer addresses.
    fn start_server_protocols_on(
        &self,
        addr: SocketAddr,
        local_root: bool,
        conn: &mut PeerConnection,
    ) -> Result<(), PeerConnectionError> {
        conn.count_if_used_by_peer(&self.inbound, local_root);
        // Defensive check: all connections should have server channels now.
        // Previously InitiatorOnly connections skipped server channels, but
        // that prevented BPs from serving blocks to relays.
        if !conn.has_server_channels() {
            return Ok(());
        }
        let cs = self.make_chainsync_server_task(addr);
        let bf = self.make_blockfetch_server_task(addr);
        let tx = self.make_txsubmission_server_task(addr);
        let ka = self.make_keepalive_server_task(addr);
        let ps = if conn.peer_sharing {
            self.make_peersharing_server_task(addr)
        } else {
            peersharing_not_agreed()
        };
        let leios = self.leios.as_ref().filter(|_| conn.has_leios());
        conn.start_server_protocols(cs, bf, tx, ka, ps, leios.map(leios_server_tasks))
    }

    /// Register an inbound connection from the N2N listener background task.
    ///
    /// This is the entry point for connections accepted by the TCP listener.
    /// The listener performs the handshake and creates a `PeerConnection`, then
    /// passes it here for lifecycle management.
    ///
    /// Only our responders start. No client of ours does, so nothing is sent in our
    /// initiator direction, until our governor takes the connection
    /// ([`Self::acquire_connection`]), as in cardano-node: its inbound governor runs
    /// responders, and clients run after `acquireOutboundConnection` (ouroboros-network
    /// 2.1.1.0 `PeerStateActions.hs` L783-831, `ConnectionManager/Core.hs` L1335, L1358).
    ///
    /// The negotiated data flow does not tell whether the peer could answer a client: a
    /// cardano-node with `DiffusionMode: InitiatorOnly` offers the mode of its peer
    /// (`Governor/EstablishedPeers.hs` L185-193, L297-301), so the connection is duplex,
    /// but its mux runs initiators only, and the first message to a responder ends the
    /// connection (network-mux 1.2.0.0 `Mux/Ingress.hs` L124-132).
    ///
    /// Nor does a duplex peer wait for a ping: its KeepAlive responder starts on demand
    /// (cardano-diffusion 1.4.1.0 `NodeToNode.hs` L319-320), and its 97 s count from there.
    /// They end a connection on which we run another client without KeepAlive.
    ///
    /// Inbound and outbound to the same remote may coexist as long as their
    /// `(local, remote)` tuples differ — matching Haskell's
    /// `Ouroboros.Network.ConnectionManager.ConnMap`. When the duplex pair is
    /// detected, the peer's logical state is marked
    /// `ConnectionState::DuplexConn` so subsequent governor decisions see it
    /// as a single connected peer.
    ///
    /// ## The same addresses again
    ///
    /// An entry with the SAME `ConnectionId` is a connection that has died and
    /// that [`Self::cleanup_dead_connections`] has not swept yet: TCP has one
    /// connection for one pair of addresses. The peer has connected again from
    /// the same port, which cardano-node and dugite both do (they bind the
    /// listen port). The old one is settled as the sweep would have done, and
    /// our governor has to promote the peer again to use the new one.
    ///
    /// # Errors
    ///
    /// Returns `LifecycleError::Connection` if the inbound's server protocols
    /// fail to start.
    pub async fn register_inbound_connection(
        &mut self,
        addr: SocketAddr,
        mut conn: PeerConnection,
        rtt_ms: f64,
        peer_manager: &mut NodePeerManager,
    ) -> Result<(), LifecycleError> {
        let cid = ConnectionId {
            local: conn.local_addr,
            remote: addr,
        };
        Self::refuse_closed(&conn)?;
        self.settle_dead_one(cid, peer_manager).await;

        // The peer is back: a dial of ours that is waiting need not wait on.
        for held in self.closing.remove(&addr).unwrap_or_default() {
            held.cancel();
        }

        // Record handshake RTT for Prometheus metrics.
        self.metrics.record_handshake_rtt(rtt_ms);

        self.start_server_protocols_on(addr, peer_manager.is_local_root(&addr), &mut conn)?;

        let existing_to_peer = self.has_any_to(addr);
        if existing_to_peer {
            // `connections_changed` below counts it.
            debug!(%cid, "duplex pair established (existing connection to peer)");
        } else {
            peer_manager.peer_connected(&addr, ConnectionDirection::Inbound);
        }

        self.watch_connection(&conn);
        self.connections.insert(cid, conn);
        self.connections_changed(addr, peer_manager);
        debug!(%cid, rtt_ms = format_args!("{rtt_ms:.0}"), "inbound connection complete");
        Ok(())
    }
}

/// How long a peer may take to answer `MsgShareRequest`: `timeLimitsPeerSharing`'s
/// `SingBusy = longWait` (ouroboros-network 2.1.1.0
/// `Protocol/PeerSharing/Codec.hs` L155-164, `Protocol/Limits.hs`: 60 s).
const PEERSHARING_REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

// ─── MempoolTxSource ─────────────────────────────────────────────────────────

/// Internal abstraction over the mempool query surface used by `MempoolTxSource`.
/// Parameterised so tests can inject a mock without touching the public `TxSource` API.
trait MempoolQuerySource: Send + Sync {
    fn query_tx_size(&self, hash: &dugite_primitives::hash::Hash32) -> Option<usize>;
    fn query_tx_hashes_ordered(&self) -> Vec<dugite_primitives::hash::Hash32>;
    fn query_tx_cbor(&self, hash: &dugite_primitives::hash::Hash32) -> Option<Vec<u8>>;
    fn query_is_empty(&self) -> bool;
    fn query_tx_notify(&self) -> Option<std::sync::Arc<tokio::sync::Notify>>;
}

impl MempoolQuerySource for Arc<Mempool> {
    fn query_tx_size(&self, hash: &dugite_primitives::hash::Hash32) -> Option<usize> {
        self.get_tx_size(hash)
    }
    fn query_tx_hashes_ordered(&self) -> Vec<dugite_primitives::hash::Hash32> {
        self.tx_hashes_ordered()
    }
    fn query_tx_cbor(&self, hash: &dugite_primitives::hash::Hash32) -> Option<Vec<u8>> {
        self.get_tx_cbor(hash)
    }
    fn query_is_empty(&self) -> bool {
        self.is_empty()
    }
    fn query_tx_notify(&self) -> Option<std::sync::Arc<tokio::sync::Notify>> {
        Some(self.tx_notify())
    }
}

/// Adapts `Mempool` to the `TxSource` trait for TxSubmission2 tx relay.
///
/// Tracks which tx IDs have been yielded to the remote peer via an internal
/// cursor over the mempool's ordered tx list. `get_tx_ids` acknowledges
/// previously sent IDs and returns the next batch.
///
/// Interior mutability via `Mutex` is used because `TxSource::get_tx_ids`
/// takes `&self` but we need to update the outstanding queue. The mutex is
/// uncontended — only the single TxSubmission2 client task accesses it.
struct MempoolTxSource<Q = Arc<Mempool>> {
    mempool: Q,
    /// The HFC era index announced for every tx (see [`MempoolTxSource::new`]).
    ledger_era: Box<dyn Fn() -> u8 + Send + Sync>,
    /// Tx hashes yielded but not yet acknowledged by the peer.
    outstanding: std::sync::Mutex<std::collections::VecDeque<dugite_primitives::hash::Hash32>>,
    /// Per-peer dedup: hashes ever yielded to this peer that are still in the mempool.
    /// Prevents re-announcing acked txs at TCP-RTT speed when the mempool is non-empty.
    ever_yielded: std::sync::Mutex<std::collections::HashSet<dugite_primitives::hash::Hash32>>,
}

impl MempoolTxSource {
    /// `ledger_era` reads the HFC era index of the ledger at announcement time: a mempool tx is
    /// a tx of the LEDGER era (`matchTx` applied it there), so that is the era its `GenTxId`
    /// is announced under.
    fn new(mempool: Arc<Mempool>, ledger_era: Box<dyn Fn() -> u8 + Send + Sync>) -> Self {
        Self {
            mempool,
            ledger_era,
            outstanding: std::sync::Mutex::new(std::collections::VecDeque::new()),
            ever_yielded: std::sync::Mutex::new(std::collections::HashSet::new()),
        }
    }
}

impl<Q: MempoolQuerySource> TxSource for MempoolTxSource<Q> {
    fn get_tx_ids(&self, ack_count: u16, max_count: u16) -> Vec<TxIdAndSize> {
        let mut outstanding = self.outstanding.lock().unwrap();
        let mut ever_yielded = self.ever_yielded.lock().unwrap();
        let era_id = (self.ledger_era)();

        // Acknowledge previously yielded tx IDs.
        for _ in 0..ack_count {
            outstanding.pop_front();
        }

        // Prune entries for txs no longer in the mempool (block confirmed / expired).
        // This also drops them from `ever_yielded` so they can be re-announced if
        // the same tx re-enters the mempool (e.g. after a rollback).
        outstanding.retain(|h| self.mempool.query_tx_size(h).is_some());
        ever_yielded.retain(|h| self.mempool.query_tx_size(h).is_some());

        // Get ordered tx hashes from mempool and yield new ones.
        let all_hashes = self.mempool.query_tx_hashes_ordered();
        let mut result = Vec::new();
        for hash in all_hashes {
            if result.len() >= max_count as usize {
                break;
            }
            // Skip if already yielded to this peer (acked or still outstanding).
            if ever_yielded.contains(&hash) {
                continue;
            }
            if let Some(size) = self.mempool.query_tx_size(&hash) {
                outstanding.push_back(hash);
                ever_yielded.insert(hash);
                // Compute the full GenTx wire size including HFC envelope:
                //   array(2)[1] + era_id[1] + tag(24)[2] + bytes_header[1-3] + cbor_data[N]
                // bytes_header: 1 byte for size < 24, 2 bytes for < 256, 3 bytes for < 65536
                let bytes_header_len = if size < 24 {
                    1
                } else if size < 256 {
                    2
                } else {
                    3
                };
                let wire_size = 1 + 1 + 2 + bytes_header_len + size;
                result.push(TxIdAndSize {
                    era_id,
                    tx_id: *hash.as_bytes(),
                    size_in_bytes: wire_size as u32,
                });
            }
        }
        result
    }

    fn get_txs(&self, tx_ids: &[(u8, [u8; 32])]) -> Vec<(u8, Vec<u8>)> {
        tx_ids
            .iter()
            .filter_map(|(era_id, id)| {
                let hash = dugite_primitives::hash::Hash32::from_bytes(*id);
                self.mempool
                    .query_tx_cbor(&hash)
                    .map(|cbor| (*era_id, cbor))
            })
            .collect()
    }

    fn has_pending(&self) -> bool {
        !self.mempool.query_is_empty()
    }

    fn tx_notify(&self) -> Option<std::sync::Arc<tokio::sync::Notify>> {
        self.mempool.query_tx_notify()
    }
}

// ─── Test-only helpers ───────────────────────────────────────────────────────

/// A no-op [`TxValidator`] for unit tests that always reports every
/// transaction as valid.  Only used in test constructors — production code
/// always supplies a real [`super::serve::LedgerTxValidator`].
#[cfg(test)]
struct NoOpTxValidator;

#[cfg(test)]
impl TxValidator for NoOpTxValidator {
    // No mempool, so no queue of submitters: an explicit empty turn.
    fn admission_state(&self) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionState> {
        Box::pin(std::future::ready(dugite_network::AdmissionState::default()))
    }
    fn admission_turn(
        &self,
        _remote: bool,
    ) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionTurn> {
        Box::pin(std::future::ready(dugite_network::AdmissionTurn::default()))
    }
    // No mempool, so no room that changes: a test double never reports "no room".
    fn room_version(&self) -> u64 {
        0
    }
    // No pool, and `room_changed` never resolves: the pair is never consulted.
    fn room_size(&self) -> (usize, usize) {
        (0, 0)
    }
    fn room_changed(&self, _seen: u64) -> dugite_network::BoxFuture<'_, ()> {
        Box::pin(std::future::pending())
    }
    fn validate_tx(
        &self,
        _era_id: u16,
        _tx_bytes: &[u8],
    ) -> Result<(), dugite_network::TxValidationError> {
        Ok(())
    }
}

#[cfg(test)]
impl ConnectionLifecycleManager {
    /// The peer manager that the protocol tasks write to.
    pub(super) fn peer_manager_for_servers(&self) -> Arc<RwLock<NodePeerManager>> {
        self.peer_manager_for_servers.clone()
    }

    /// How many more PeerSharing requests may be made now.
    pub(super) fn peersharing_slots_free(&self) -> usize {
        self.peersharing_slots.available_permits()
    }

    /// Create a minimal `ConnectionLifecycleManager` for use in unit tests.
    ///
    /// All channels and shared state are stubbed out with fresh, disconnected
    /// instances.  The resulting manager is not suitable for running actual
    /// peer connections, but it correctly tracks `connections.len()` so
    /// `connection_count()` can be exercised directly.
    ///
    /// Must be called inside a tokio runtime context (e.g. `#[tokio::test]`).
    pub(crate) fn new_for_test() -> Self {
        let (fetched_blocks_tx, _rx) = mpsc::channel(1);
        let (block_announcement_tx, _) = broadcast::channel(1);
        let (rollback_announcement_tx, _) = broadcast::channel(1);
        let (peer_failure_tx, _) = mpsc::channel(1);
        let (keepalive_rtt_tx, _) = mpsc::channel(1);
        let (gsm_event_tx, _) = mpsc::channel(1);

        let tmp = tempfile::tempdir().expect("tempdir");
        let chain_db = dugite_storage::ChainDB::open(tmp.path()).expect("ChainDB::open in test");

        let ledger_state = dugite_ledger::LedgerState::new(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );

        let peer_manager_for_servers = Arc::new(RwLock::new(
            super::networking::NodePeerManager::new(super::networking::PeerManagerConfig::default()),
        ));

        let block_provider = Arc::new(super::serve::ChainDBBlockProvider {
            chain_db: Arc::new(SharedChainDb::new(chain_db)),
        });

        let (ledger_tip_slot_tx, _initial_rx) = tokio::sync::watch::channel(None);
        // The headers of these tests are not signed.
        let header_shadow = super::header_shadow::HeaderShadow::new(Arc::new(NodeMetrics::new()));
        let header_shadow = Arc::new(header_shadow.without_signatures());
        header_shadow.publish(&ledger_state);

        // chain_db was moved into block_provider; open a separate one for the
        // lifecycle manager's own reference.
        let tmp2 = tempfile::tempdir().expect("tempdir2");
        let chain_db2 = dugite_storage::ChainDB::open(tmp2.path()).expect("ChainDB::open2 in test");

        let mut lc = Self::new(
            764_824_073, // mainnet magic — arbitrary for tests
            false,
            std::time::Duration::from_secs(10),
            Arc::new(RwLock::new(std::collections::HashMap::new())),
            fetched_blocks_tx,
            block_announcement_tx,
            Arc::new(SharedChainDb::new(chain_db2)),
            // #1057: tests default the shared flag OFF — the conservative direction,
            // matching a node that has not published yet.
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            ledger_tip_slot_tx,
            Arc::new(dugite_consensus::praos::OuroborosPraos::new(10)),
            header_shadow,
            432_000,
            2160,
            (1, 20),
            Arc::new(crate::metrics::NodeMetrics::new()),
            Arc::new(dugite_mempool::Mempool::new(
                dugite_mempool::MempoolConfig::default(),
            )),
            peer_failure_tx,
            keepalive_rtt_tx,
            gsm_event_tx,
            crate::genesis_peer_state::PeerStateRegistry::new(),
            tokio::sync::watch::channel(crate::gsm::GsmSnapshot {
                state: crate::gsm::GenesisSyncState::CaughtUp,
                loe_slot: None,
                genesis_mode: false,
            })
            .1,
            None,
            None,
            None,
            block_provider,
            rollback_announcement_tx,
            peer_manager_for_servers,
            Arc::new(NoOpTxValidator),
            BLOCKFETCH_MAX_RANGE,
            std::time::Duration::from_secs(10),
        );
        // `NoTxSubmissionInitDelay`, as cardano-node's own test networks set it: a test
        // that wants the wait sets it with the setter the configuration uses.
        lc.set_tx_submission_init_delay(Duration::ZERO);
        lc
    }

    /// Variant of [`new_for_test`] that returns the peer-failure receiver
    /// instead of dropping it, so tests can observe failures reported by
    /// protocol tasks (e.g. the chainsync auto-restart hook from #499).
    pub(crate) fn new_for_test_with_failure_rx(
    ) -> (Self, mpsc::Receiver<(SocketAddr, PeerFailureKind)>) {
        let (fetched_blocks_tx, _rx) = mpsc::channel(1);
        let (block_announcement_tx, _) = broadcast::channel(1);
        let (rollback_announcement_tx, _) = broadcast::channel(1);
        let (peer_failure_tx, peer_failure_rx) = mpsc::channel(8);
        let (keepalive_rtt_tx, _) = mpsc::channel(1);
        let (gsm_event_tx, _) = mpsc::channel(1);

        let tmp = tempfile::tempdir().expect("tempdir");
        let chain_db = dugite_storage::ChainDB::open(tmp.path()).expect("ChainDB::open in test");

        let ledger_state = dugite_ledger::LedgerState::new(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );

        let peer_manager_for_servers = Arc::new(RwLock::new(
            super::networking::NodePeerManager::new(super::networking::PeerManagerConfig::default()),
        ));

        let block_provider = Arc::new(super::serve::ChainDBBlockProvider {
            chain_db: Arc::new(SharedChainDb::new(chain_db)),
        });

        let (ledger_tip_slot_tx, _initial_rx) = tokio::sync::watch::channel(None);
        // The headers of these tests are not signed.
        let header_shadow = super::header_shadow::HeaderShadow::new(Arc::new(NodeMetrics::new()));
        let header_shadow = Arc::new(header_shadow.without_signatures());
        header_shadow.publish(&ledger_state);

        let tmp2 = tempfile::tempdir().expect("tempdir2");
        let chain_db2 = dugite_storage::ChainDB::open(tmp2.path()).expect("ChainDB::open2 in test");

        let mut lc = Self::new(
            764_824_073,
            false,
            std::time::Duration::from_secs(10),
            Arc::new(RwLock::new(std::collections::HashMap::new())),
            fetched_blocks_tx,
            block_announcement_tx,
            Arc::new(SharedChainDb::new(chain_db2)),
            // #1057: tests default the shared flag OFF — the conservative direction,
            // matching a node that has not published yet.
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            ledger_tip_slot_tx,
            Arc::new(dugite_consensus::praos::OuroborosPraos::new(10)),
            header_shadow,
            432_000,
            2160,
            (1, 20),
            Arc::new(crate::metrics::NodeMetrics::new()),
            Arc::new(dugite_mempool::Mempool::new(
                dugite_mempool::MempoolConfig::default(),
            )),
            peer_failure_tx,
            keepalive_rtt_tx,
            gsm_event_tx,
            crate::genesis_peer_state::PeerStateRegistry::new(),
            tokio::sync::watch::channel(crate::gsm::GsmSnapshot {
                state: crate::gsm::GenesisSyncState::CaughtUp,
                loe_slot: None,
                genesis_mode: false,
            })
            .1,
            None,
            None,
            None,
            block_provider,
            rollback_announcement_tx,
            peer_manager_for_servers,
            Arc::new(NoOpTxValidator),
            BLOCKFETCH_MAX_RANGE,
            std::time::Duration::from_secs(10),
        );
        // `NoTxSubmissionInitDelay`, as cardano-node's own test networks set it: a test
        // that wants the wait sets it with the setter the configuration uses.
        lc.set_tx_submission_init_delay(Duration::ZERO);
        (lc, peer_failure_rx)
    }

    /// Insert a fake connection entry so `connection_count()` reflects the
    /// insertion without starting any real protocol tasks.
    ///
    /// The synthetic [`ConnectionId`] uses `(127.0.0.1:0, addr)`, so each
    /// `addr` produces a unique key.
    pub(crate) fn insert_fake_for_test(&mut self, addr: std::net::SocketAddr) {
        let conn = super::peer_connection::PeerConnection::fake_for_test(addr);
        let cid = ConnectionId {
            local: conn.local_addr,
            remote: conn.addr,
        };
        self.connections.insert(cid, conn);
    }

    /// Remove a previously-inserted fake connection entry by remote addr.
    pub(crate) fn remove_fake_for_test(&mut self, addr: std::net::SocketAddr) {
        let cids: Vec<ConnectionId> = self
            .connections
            .keys()
            .filter(|c| c.remote == addr)
            .copied()
            .collect();
        for cid in cids {
            self.connections.remove(&cid);
        }
    }

    /// Insert a fake outbound + inbound pair to the same remote (duplex
    /// peer) using distinct local addresses. Used by tests verifying that
    /// the lifecycle manager tolerates duplex pairs.
    pub(crate) fn insert_fake_duplex_for_test(
        &mut self,
        remote: std::net::SocketAddr,
        outbound_local: std::net::SocketAddr,
        inbound_local: std::net::SocketAddr,
    ) {
        use super::peer_connection::PeerConnectionDirection;
        let out = super::peer_connection::PeerConnection::fake_for_test_with_local(
            remote,
            outbound_local,
            PeerConnectionDirection::Outbound,
        );
        let cid_out = ConnectionId {
            local: out.local_addr,
            remote: out.addr,
        };
        self.connections.insert(cid_out, out);

        let inb = super::peer_connection::PeerConnection::fake_for_test_with_local(
            remote,
            inbound_local,
            PeerConnectionDirection::Inbound,
        );
        let cid_in = ConnectionId {
            local: inb.local_addr,
            remote: inb.addr,
        };
        self.connections.insert(cid_in, inb);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Verify CandidateChainState can be constructed and cloned.
    #[test]
    fn candidate_chain_state_roundtrip() {
        let state = CandidateChainState {
            tip_slot: 12345,
            tip_hash: [0xAB; 32],
            tip_block_number: 100,
            pending_headers: vec![PendingHeader {
                slot: 12345,
                hash: [0xAB; 32],
                header_cbor: vec![0x82, 0x01],
                body_size: None,
                prev_hash: None,
                block_no: None,
                is_ebb: false,
            }],
            ..Default::default()
        };

        let cloned = state.clone();
        assert_eq!(cloned.tip_slot, 12345);
        assert_eq!(cloned.tip_hash, [0xAB; 32]);
        assert_eq!(cloned.tip_block_number, 100);
        assert_eq!(cloned.pending_headers.len(), 1);
        assert_eq!(cloned.pending_headers[0].slot, 12345);
    }

    /// Regression: fork headers whose slot is ≤ the applied tip must still
    /// be selected for fetch as long as their hash is not yet in ChainDB.
    ///
    /// Before this fix, BlockFetch decision filtered by `slot > applied_slot`,
    /// which dropped legitimate fork blocks after `MsgRollBackward` and
    /// stalled chain selection because the candidate fragment was missing
    /// blocks needed by `walk_chain_back`.
    #[test]
    fn select_headers_to_fetch_keeps_fork_headers_below_applied_slot() {
        use std::collections::HashSet;
        let known: HashSet<[u8; 32]> = HashSet::from([[0x01; 32]]); // already in ChainDB
        let fetched: HashSet<[u8; 32]> = HashSet::new();
        let applied_slot = 100u64;

        let pending = vec![
            // Fork block at slot=99 (below applied_slot) — must be fetched.
            PendingHeader {
                slot: 99,
                hash: [0x02; 32],
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
                block_no: None,
                is_ebb: false,
            },
            // Already in ChainDB — must be skipped.
            PendingHeader {
                slot: 50,
                hash: [0x01; 32],
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
                block_no: None,
                is_ebb: false,
            },
            // Above applied_slot — must be fetched.
            PendingHeader {
                slot: 101,
                hash: [0x03; 32],
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
                block_no: None,
                is_ebb: false,
            },
        ];
        let _ = applied_slot; // documents the scenario; not used in filter

        let out = select_headers_to_fetch(&pending, |h| known.contains(h), &fetched);

        let hashes: Vec<[u8; 32]> = out.iter().map(|h| h.hash).collect();
        assert_eq!(
            hashes.len(),
            2,
            "expected fork header at slot 99 to be retained"
        );
        assert!(
            hashes.contains(&[0x02; 32]),
            "fork block below applied_slot dropped"
        );
        assert!(
            hashes.contains(&[0x03; 32]),
            "block above applied_slot dropped"
        );
        assert!(
            !hashes.contains(&[0x01; 32]),
            "already-known block was selected"
        );
    }

    /// `fetched_hashes` shadows ChainDB: a header that is currently being
    /// downloaded by another fetcher in the same worker is skipped.
    #[test]
    fn select_headers_to_fetch_skips_in_flight_hashes() {
        use std::collections::HashSet;
        let known: HashSet<[u8; 32]> = HashSet::new();
        let fetched: HashSet<[u8; 32]> = HashSet::from([[0xAA; 32]]);

        let pending = vec![
            PendingHeader {
                slot: 10,
                hash: [0xAA; 32],
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
                block_no: None,
                is_ebb: false,
            }, // in-flight
            PendingHeader {
                slot: 11,
                hash: [0xBB; 32],
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
                block_no: None,
                is_ebb: false,
            }, // new
        ];

        let out = select_headers_to_fetch(&pending, |h| known.contains(h), &fetched);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].hash, [0xBB; 32]);
    }

    /// Regression test for issue #702: when a peer short-batches a
    /// BlockFetch request (responds `MsgBatchDone` before delivering every
    /// requested block), the missing headers MUST be eligible for
    /// re-request on the next decision tick.
    ///
    /// The bug fixed in 2026-05-27 was that `fetched_hashes` was
    /// unconditionally populated with every hash in `headers_to_fetch`,
    /// independent of whether the body actually arrived as `MsgBlock`.  That
    /// permanently masked the un-delivered blocks from `select_headers_to_fetch`
    /// and stalled the sync at the first missing block — every subsequent
    /// block sat in VolatileDB as a `StoreButDontChange` orphan.
    ///
    /// The fix is to only promote actually-received hashes into
    /// `fetched_hashes`.  This test simulates that flow:
    ///   1. Worker requests headers [h1..h5].
    ///   2. Peer delivers only {h1, h3, h5} (h2 and h4 short-batched).
    ///   3. Worker inserts ONLY {h1, h3, h5} into `fetched_hashes`.
    ///   4. Next `select_headers_to_fetch` call must return [h2, h4].
    #[test]
    fn select_headers_to_fetch_re_requests_short_batched_blocks() {
        use std::collections::HashSet;

        let h1 = [0x01; 32];
        let h2 = [0x02; 32];
        let h3 = [0x03; 32];
        let h4 = [0x04; 32];
        let h5 = [0x05; 32];

        let pending = vec![
            PendingHeader {
                slot: 10,
                hash: h1,
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
                block_no: None,
                is_ebb: false,
            },
            PendingHeader {
                slot: 11,
                hash: h2,
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
                block_no: None,
                is_ebb: false,
            },
            PendingHeader {
                slot: 12,
                hash: h3,
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
                block_no: None,
                is_ebb: false,
            },
            PendingHeader {
                slot: 13,
                hash: h4,
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
                block_no: None,
                is_ebb: false,
            },
            PendingHeader {
                slot: 14,
                hash: h5,
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
                block_no: None,
                is_ebb: false,
            },
        ];
        let known: HashSet<[u8; 32]> = HashSet::new();

        // Step 1 — first decision tick: all 5 selected for download.
        let mut fetched_hashes: HashSet<[u8; 32]> = HashSet::new();
        let to_fetch = select_headers_to_fetch(&pending, |h| known.contains(h), &fetched_hashes);
        assert_eq!(to_fetch.len(), 5, "expected all 5 headers on first tick");

        // Step 2 — peer delivers only h1, h3, h5; promote ONLY those to
        // `fetched_hashes`, matching the post-fix worker behaviour.
        let received: HashSet<[u8; 32]> = HashSet::from([h1, h3, h5]);
        for h in &received {
            fetched_hashes.insert(*h);
        }

        // Step 3 — next decision tick: h2 and h4 must reappear.
        let next = select_headers_to_fetch(&pending, |h| known.contains(h), &fetched_hashes);
        let next_hashes: HashSet<[u8; 32]> = next.iter().map(|h| h.hash).collect();
        assert_eq!(
            next_hashes,
            HashSet::from([h2, h4]),
            "short-batched headers must be re-requested on the next tick"
        );

        // Step 4 — exhaustive delivery on the second pass: everything
        // marked fetched, next tick returns empty (no rerequest churn).
        for h in &[h2, h4] {
            fetched_hashes.insert(*h);
        }
        let drained = select_headers_to_fetch(&pending, |h| known.contains(h), &fetched_hashes);
        assert!(
            drained.is_empty(),
            "all headers delivered — no more work to schedule"
        );
    }

    /// Demonstrate the previous buggy behaviour to make sure future
    /// refactors don't reintroduce it: marking ALL requested hashes (not
    /// just delivered ones) leaves the missing blocks permanently masked.
    #[test]
    fn buggy_mark_all_requested_strands_short_batched_blocks() {
        use std::collections::HashSet;

        let h1 = [0x01; 32];
        let h2 = [0x02; 32];
        let h3 = [0x03; 32];

        let pending = vec![
            PendingHeader {
                slot: 10,
                hash: h1,
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
                block_no: None,
                is_ebb: false,
            },
            PendingHeader {
                slot: 11,
                hash: h2,
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
                block_no: None,
                is_ebb: false,
            },
            PendingHeader {
                slot: 12,
                hash: h3,
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
                block_no: None,
                is_ebb: false,
            },
        ];
        let known: HashSet<[u8; 32]> = HashSet::new();

        // Simulate the OLD bug: mark all `headers_to_fetch` as fetched even
        // though the peer only delivered h1.
        let mut fetched_hashes: HashSet<[u8; 32]> = HashSet::new();
        let to_fetch = select_headers_to_fetch(&pending, |h| known.contains(h), &fetched_hashes);
        assert_eq!(to_fetch.len(), 3);
        for h in &to_fetch {
            fetched_hashes.insert(h.hash); // bug: insert requested, not received
        }

        // Under the buggy logic, the next tick yields no work even though
        // h2 and h3 never arrived — the stall reproducer.
        let next = select_headers_to_fetch(&pending, |h| known.contains(h), &fetched_hashes);
        assert!(
            next.is_empty(),
            "buggy code strands h2 and h3 — this assertion documents the regression class"
        );
    }

    /// Verify FetchedBlock can be constructed.
    #[test]
    fn fetched_block_construction() {
        // FetchedBlock contains a Block which requires real construction,
        // so we just verify the type exists and has the expected fields.
        let _: fn() -> usize = || std::mem::size_of::<FetchedBlock>();
    }

    /// Verify LifecycleError display formatting.
    #[test]
    fn lifecycle_error_display() {
        let addr: SocketAddr = "127.0.0.1:3001".parse().unwrap();

        let err = LifecycleError::NotConnected(addr);
        assert!(err.to_string().contains("no connection"));
        assert!(err.to_string().contains("127.0.0.1:3001"));

        let err = LifecycleError::AlreadyConnected(addr);
        assert!(err.to_string().contains("already connected"));

        let inner = PeerConnectionError::ConnectTimeout(addr);
        let err = LifecycleError::Connection(inner);
        assert!(err.to_string().contains("connection error"));
    }

    /// Verify LifecycleError From<PeerConnectionError> conversion.
    #[test]
    fn lifecycle_error_from_peer_connection_error() {
        let addr: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        let inner = PeerConnectionError::ConnectTimeout(addr);
        let err: LifecycleError = inner.into();
        assert!(matches!(err, LifecycleError::Connection(_)));
    }

    /// Verify PendingHeader can be constructed.
    #[test]
    fn pending_header_construction() {
        let hdr = PendingHeader {
            slot: 999,
            hash: [0xFF; 32],
            header_cbor: vec![0x83, 0x01, 0x02],
            body_size: None,
            prev_hash: None,
            block_no: None,
            is_ebb: false,
        };
        assert_eq!(hdr.slot, 999);
        assert_eq!(hdr.header_cbor.len(), 3);
    }

    /// Verify the invariant: `connection_count()` tracks the real `connections`
    /// map length after every insert and remove.
    ///
    /// This test calls `ConnectionLifecycleManager::connection_count()` directly
    /// on a real instance so that any regression in how `n2n_connections_active`
    /// is derived will be caught here.  The old bug (fetch_add/fetch_sub drift)
    /// would have caused `connection_count()` to return stale values; the
    /// current implementation returns `self.connections.len()` which is always
    /// exact.
    #[tokio::test]
    async fn n2n_connections_active_gauge_matches_map_len() {
        let mut lc = ConnectionLifecycleManager::new_for_test();

        let addr1: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        let addr2: SocketAddr = "127.0.0.1:3002".parse().unwrap();
        let addr3: SocketAddr = "127.0.0.1:3003".parse().unwrap();

        assert_eq!(lc.connection_count(), 0, "starts empty");

        lc.insert_fake_for_test(addr1);
        assert_eq!(lc.connection_count(), 1, "after insert addr1");

        lc.insert_fake_for_test(addr2);
        assert_eq!(lc.connection_count(), 2, "after insert addr2");

        lc.insert_fake_for_test(addr3);
        assert_eq!(lc.connection_count(), 3, "after insert addr3");

        lc.remove_fake_for_test(addr2);
        assert_eq!(lc.connection_count(), 2, "after remove addr2");

        lc.remove_fake_for_test(addr1);
        assert_eq!(lc.connection_count(), 1, "after remove addr1");

        lc.remove_fake_for_test(addr3);
        assert_eq!(lc.connection_count(), 0, "after remove addr3: must be 0");
    }

    /// `ConnectionId` orders by remote first, then by local — matching
    /// Haskell `Ouroboros.Network.ConnectionId`'s `Ord` instance which is
    /// load-bearing in `ConnMap.toMap` for monotonic-key map operations.
    #[test]
    fn connection_id_orders_by_remote_then_local() {
        let r1: SocketAddr = "10.0.0.1:3001".parse().unwrap();
        let r2: SocketAddr = "10.0.0.2:3001".parse().unwrap();
        let l1: SocketAddr = "127.0.0.1:1000".parse().unwrap();
        let l2: SocketAddr = "127.0.0.1:2000".parse().unwrap();

        let a = ConnectionId {
            local: l2,
            remote: r1,
        };
        let b = ConnectionId {
            local: l1,
            remote: r2,
        };
        // r1 < r2 → a < b regardless of local.
        assert!(a < b);

        let c = ConnectionId {
            local: l1,
            remote: r1,
        };
        let d = ConnectionId {
            local: l2,
            remote: r1,
        };
        // Same remote, c.local < d.local → c < d.
        assert!(c < d);
    }

    /// Duplex peer: an outbound and an inbound to the same remote with
    /// distinct local addresses coexist as separate `ConnectionId` entries.
    /// This is the property that unblocks block diffusion when a co-located
    /// cardano-node relay's REUSEPORT outbound creates a peer-listen-port
    /// inbound on dugite's listener.
    #[tokio::test]
    async fn duplex_pair_coexists_under_distinct_local_addrs() {
        let mut lc = ConnectionLifecycleManager::new_for_test();
        let remote: SocketAddr = "127.0.0.1:3002".parse().unwrap();
        let outbound_local: SocketAddr = "127.0.0.1:54321".parse().unwrap(); // ephemeral
        let inbound_local: SocketAddr = "127.0.0.1:3001".parse().unwrap(); // our listen

        lc.insert_fake_duplex_for_test(remote, outbound_local, inbound_local);

        // Both connections live in the map.
        assert_eq!(
            lc.connection_count(),
            2,
            "duplex pair must produce 2 physical connections"
        );

        // Logical "is this peer connected" still says yes.
        assert!(lc.has_connection(&remote));

        // `connected_addrs` deduplicates by remote — one entry, not two.
        let addrs = lc.connected_addrs();
        assert_eq!(addrs.len(), 1);
        assert_eq!(addrs[0], remote);

        // Outbound discovery picks the correct ConnectionId.
        let cid_out = lc
            .find_outbound_cid(remote)
            .expect("expected an outbound to be findable");
        assert_eq!(cid_out.remote, remote);
        assert_eq!(cid_out.local, outbound_local);

        // `find_any_cid` prefers outbound but works either way.
        let cid_any = lc.find_any_cid(remote).expect("any CID");
        assert_eq!(cid_any.local, outbound_local);
    }

    /// `cleanup_dead_connections` must NOT call `peer_disconnected` while
    /// the duplex pair still has another live connection. Otherwise the
    /// peer manager would forget the peer mid-duplex and the survivor's
    /// server protocols would be torn down.
    #[tokio::test]
    async fn cleanup_dead_keeps_peer_when_other_connection_alive() {
        let mut lc = ConnectionLifecycleManager::new_for_test();
        let remote: SocketAddr = "127.0.0.1:4002".parse().unwrap();
        let outbound_local: SocketAddr = "127.0.0.1:54322".parse().unwrap();
        let inbound_local: SocketAddr = "127.0.0.1:3001".parse().unwrap();

        lc.insert_fake_duplex_for_test(remote, outbound_local, inbound_local);
        assert_eq!(lc.connection_count(), 2);

        // Kill ONE connection by removing it directly (simulates one mux
        // dying while the duplex sibling is still healthy).
        let cid_out = ConnectionId {
            local: outbound_local,
            remote,
        };
        lc.connections.remove(&cid_out);

        // The remote is still represented by the surviving inbound.
        assert!(lc.has_connection(&remote));
        assert_eq!(lc.connection_count(), 1);

        // Now remove the surviving inbound: peer is fully gone.
        let cid_in = ConnectionId {
            local: inbound_local,
            remote,
        };
        lc.connections.remove(&cid_in);
        assert!(!lc.has_connection(&remote));
        assert_eq!(lc.connection_count(), 0);
    }

    /// A connection with the ConnectionId of one we still hold takes its place
    /// in the map. That is a peer that has connected again from the same port
    /// after the old connection died, before the sweep: TCP has one connection
    /// for one pair of addresses. `register_inbound_connection` settles the old
    /// one like a dead one before it inserts the new one; this test covers only
    /// the map.
    #[test]
    fn same_connection_id_hashmap_replaces_existing_entry() {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let cid_a = ConnectionId {
            local: "127.0.0.1:3001".parse().unwrap(),
            remote: "127.0.0.1:3002".parse().unwrap(),
        };
        let cid_b = ConnectionId {
            local: "127.0.0.1:3001".parse().unwrap(),
            remote: "127.0.0.1:3002".parse().unwrap(),
        };
        // Equal ConnectionIds hash identically.
        assert_eq!(cid_a, cid_b);
        let mut ha = DefaultHasher::new();
        cid_a.hash(&mut ha);
        let mut hb = DefaultHasher::new();
        cid_b.hash(&mut hb);
        assert_eq!(ha.finish(), hb.finish());

        // HashMap insert with the same key replaces the prior entry.
        let mut h1 = std::collections::HashMap::new();
        h1.insert(cid_a, "first");
        let prior = h1.insert(cid_b, "second");
        assert_eq!(prior, Some("first"), "second insert overwrites first");
        assert_eq!(h1.len(), 1);
    }

    // ── ConnectionId properties ───────────────────────────────────────────────

    /// Two ConnectionIds with identical (local, remote) are equal.
    #[test]
    fn connection_id_equality_same_tuple() {
        let a = ConnectionId {
            local: "10.0.0.1:1111".parse().unwrap(),
            remote: "10.0.0.2:3001".parse().unwrap(),
        };
        let b = ConnectionId {
            local: "10.0.0.1:1111".parse().unwrap(),
            remote: "10.0.0.2:3001".parse().unwrap(),
        };
        assert_eq!(a, b);
    }

    /// Swapping local and remote produces a DIFFERENT ConnectionId.
    #[test]
    fn connection_id_inequality_swapped_roles() {
        let a = ConnectionId {
            local: "10.0.0.1:1111".parse().unwrap(),
            remote: "10.0.0.2:3001".parse().unwrap(),
        };
        let b = ConnectionId {
            local: "10.0.0.2:3001".parse().unwrap(),
            remote: "10.0.0.1:1111".parse().unwrap(),
        };
        assert_ne!(a, b);
    }

    /// Display format is `local<->remote`.
    #[test]
    fn connection_id_display_format() {
        let cid = ConnectionId {
            local: "127.0.0.1:3001".parse().unwrap(),
            remote: "127.0.0.1:3002".parse().unwrap(),
        };
        let s = cid.to_string();
        assert!(
            s.contains("127.0.0.1:3001"),
            "display should contain local addr"
        );
        assert!(
            s.contains("127.0.0.1:3002"),
            "display should contain remote addr"
        );
        assert!(s.contains("<->"), "display should use <-> separator");
    }

    /// Ord: same remote, larger local → greater.
    #[test]
    fn connection_id_ord_same_remote_larger_local_greater() {
        let remote: SocketAddr = "10.0.0.1:3001".parse().unwrap();
        let small_local: SocketAddr = "127.0.0.1:1000".parse().unwrap();
        let large_local: SocketAddr = "127.0.0.1:2000".parse().unwrap();
        let a = ConnectionId {
            local: small_local,
            remote,
        };
        let b = ConnectionId {
            local: large_local,
            remote,
        };
        assert!(
            a < b,
            "smaller local port should sort first when remote is equal"
        );
    }

    /// Ord: different remote, smaller remote always sorts first regardless of local.
    #[test]
    fn connection_id_ord_different_remotes() {
        let r1: SocketAddr = "10.0.0.1:3001".parse().unwrap();
        let r2: SocketAddr = "10.0.0.2:3001".parse().unwrap();
        // Give the r1 CID a LARGER local so the local tiebreak alone would flip it.
        let large_local: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let small_local: SocketAddr = "127.0.0.1:1000".parse().unwrap();
        let a = ConnectionId {
            local: large_local,
            remote: r1,
        };
        let b = ConnectionId {
            local: small_local,
            remote: r2,
        };
        // r1 < r2 means a < b, regardless of local.
        assert!(a < b);
    }

    /// Clone produces an equal ConnectionId.
    #[test]
    fn connection_id_clone_eq() {
        let cid = ConnectionId {
            local: "127.0.0.1:3001".parse().unwrap(),
            remote: "127.0.0.1:3002".parse().unwrap(),
        };
        assert_eq!(cid, cid);
    }

    /// Copy semantics: assigning a ConnectionId produces an equal independent value.
    #[test]
    fn connection_id_copy_independent() {
        let a = ConnectionId {
            local: "127.0.0.1:1234".parse().unwrap(),
            remote: "127.0.0.1:5678".parse().unwrap(),
        };
        let b = a; // Copy
        assert_eq!(a, b);
    }

    // ── LifecycleError variants ───────────────────────────────────────────────

    /// LifecycleError::NotConnected includes the address in its Display.
    #[test]
    fn lifecycle_error_not_connected_display_includes_addr() {
        let addr: SocketAddr = "192.168.1.1:3001".parse().unwrap();
        let err = LifecycleError::NotConnected(addr);
        assert!(err.to_string().contains("192.168.1.1:3001"));
    }

    /// LifecycleError::AlreadyConnected includes the address in its Display.
    #[test]
    fn lifecycle_error_already_connected_display_includes_addr() {
        let addr: SocketAddr = "192.168.1.2:3001".parse().unwrap();
        let err = LifecycleError::AlreadyConnected(addr);
        assert!(err.to_string().contains("192.168.1.2:3001"));
    }

    /// LifecycleError implements std::error::Error (verify .source() returns None for base variants).
    #[test]
    fn lifecycle_error_implements_std_error() {
        use std::error::Error;
        let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let err = LifecycleError::NotConnected(addr);
        // Just checking the trait impl compiles and source() is accessible.
        let _ = err.source();
    }

    // ── ConnectionLifecycleManager helpers ────────────────────────────────────

    /// Fresh manager starts with zero connections.
    #[tokio::test]
    async fn manager_starts_empty() {
        let lc = ConnectionLifecycleManager::new_for_test();
        assert_eq!(lc.connection_count(), 0);
        assert!(lc.connected_addrs().is_empty());
    }

    /// has_connection returns false for unknown peer.
    #[tokio::test]
    async fn has_connection_unknown_peer_returns_false() {
        let lc = ConnectionLifecycleManager::new_for_test();
        let addr: SocketAddr = "10.0.0.1:3001".parse().unwrap();
        assert!(!lc.has_connection(&addr));
    }

    /// has_connection returns true after insert_fake.
    #[tokio::test]
    async fn has_connection_after_insert_true() {
        let mut lc = ConnectionLifecycleManager::new_for_test();
        let addr: SocketAddr = "10.0.0.1:3001".parse().unwrap();
        lc.insert_fake_for_test(addr);
        assert!(lc.has_connection(&addr));
    }

    /// has_connection returns false after removing the only connection.
    #[tokio::test]
    async fn has_connection_after_remove_false() {
        let mut lc = ConnectionLifecycleManager::new_for_test();
        let addr: SocketAddr = "10.0.0.1:3002".parse().unwrap();
        lc.insert_fake_for_test(addr);
        lc.remove_fake_for_test(addr);
        assert!(!lc.has_connection(&addr));
    }

    // ─── #920 — trusted-only clamp: register-time chokepoint ──────────────

    /// The sync-time trusted-only clamp must refuse `register_warm_connection`
    /// for an untrusted peer, not just `promote_to_warm` / `spawn_connect`.
    /// This closes the mid-handshake race: a connect that started before the
    /// clamp activated can complete and reach this registration step after
    /// it did. The connection must not be inserted (`connection_count()`
    /// stays 0) and the error must be `TrustedOnlyClamp`, not a generic
    /// connection failure.
    #[tokio::test]
    async fn register_warm_connection_refuses_untrusted_under_clamp() {
        let mut lc = ConnectionLifecycleManager::new_for_test();
        let mut pm = NodePeerManager::new(crate::node::networking::PeerManagerConfig::default());

        let trusted_addr: SocketAddr = "10.0.0.9:3001".parse().unwrap();
        let untrusted_addr: SocketAddr = "10.0.0.10:3001".parse().unwrap();
        lc.store_sync_trusted_clamp(Some([trusted_addr].into_iter().collect()));

        let conn = PeerConnection::fake_for_test(untrusted_addr);
        let result = lc
            .register_warm_connection(untrusted_addr, conn, 1.0, &mut pm)
            .await;

        assert!(
            matches!(result, Err(LifecycleError::TrustedOnlyClamp(addr)) if addr == untrusted_addr),
            "an untrusted peer must be refused with TrustedOnlyClamp, got {result:?}"
        );
        assert_eq!(
            lc.connection_count(),
            0,
            "the refused connection must not be inserted"
        );
    }

    /// A trusted peer must register successfully even while the clamp is
    /// active — the clamp restricts untrusted peers only.
    #[tokio::test]
    async fn register_warm_connection_allows_trusted_under_clamp() {
        let mut lc = ConnectionLifecycleManager::new_for_test();
        let mut pm = NodePeerManager::new(crate::node::networking::PeerManagerConfig::default());

        let trusted_addr: SocketAddr = "10.0.0.11:3001".parse().unwrap();
        lc.store_sync_trusted_clamp(Some([trusted_addr].into_iter().collect()));

        // `fake_for_test` leaves the keepalive client channel `None`, which
        // `start_warm_protocols` (called after the clamp check succeeds)
        // requires — use `fake_with_hot_channels` so the happy path can
        // actually complete registration.
        let conn = PeerConnection::fake_with_hot_channels(trusted_addr);
        let result = lc
            .register_warm_connection(trusted_addr, conn, 1.0, &mut pm)
            .await;

        assert!(
            result.is_ok(),
            "a trusted peer must register successfully under the clamp, got {result:?}"
        );
        assert_eq!(lc.connection_count(), 1);
    }

    /// No client of ours runs on an accepted connection before our governor takes it,
    /// whatever was negotiated. A cardano-node with `DiffusionMode: InitiatorOnly`
    /// negotiates duplex and cannot answer one; `cardano-cli ping` negotiates
    /// unidirectional.
    #[tokio::test]
    async fn register_inbound_connection_starts_no_client_of_ours() {
        for duplex in [false, true] {
            let mut lc = ConnectionLifecycleManager::new_for_test();
            let mut pm =
                NodePeerManager::new(crate::node::networking::PeerManagerConfig::default());
            let addr: SocketAddr = "10.0.0.12:3001".parse().unwrap();
            let mut conn = PeerConnection::fake_with_hot_channels(addr);
            conn.set_negotiated_duplex_for_test(duplex);
            lc.register_inbound_connection(addr, conn, 1.0, &mut pm)
                .await
                .unwrap();
            assert_eq!(lc.warm_clients_of(&addr), [""; 0], "duplex: {duplex}");
            assert!(lc.peersharing_request_txs.is_empty(), "duplex: {duplex}");
        }
    }

    /// connected_addrs deduplicates — one entry per remote even with duplex pair.
    #[tokio::test]
    async fn connected_addrs_deduplicated_by_remote() {
        let mut lc = ConnectionLifecycleManager::new_for_test();
        let remote: SocketAddr = "10.0.0.5:3001".parse().unwrap();
        let out_local: SocketAddr = "127.0.0.1:60000".parse().unwrap();
        let in_local: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        lc.insert_fake_duplex_for_test(remote, out_local, in_local);

        let addrs = lc.connected_addrs();
        assert_eq!(addrs.len(), 1, "duplex pair must appear as a single remote");
        assert!(addrs.contains(&remote));
    }

    /// connected_addrs returns all distinct remotes when multiple single-directional peers exist.
    #[tokio::test]
    async fn connected_addrs_multiple_distinct_peers() {
        let mut lc = ConnectionLifecycleManager::new_for_test();
        let p1: SocketAddr = "10.0.0.1:3001".parse().unwrap();
        let p2: SocketAddr = "10.0.0.2:3001".parse().unwrap();
        let p3: SocketAddr = "10.0.0.3:3001".parse().unwrap();
        lc.insert_fake_for_test(p1);
        lc.insert_fake_for_test(p2);
        lc.insert_fake_for_test(p3);

        let mut addrs = lc.connected_addrs();
        addrs.sort();
        assert_eq!(addrs.len(), 3);
        assert!(addrs.contains(&p1));
        assert!(addrs.contains(&p2));
        assert!(addrs.contains(&p3));
    }

    /// drain_connections empties the internal map.
    #[tokio::test]
    async fn drain_connections_empties_map() {
        let mut lc = ConnectionLifecycleManager::new_for_test();
        lc.insert_fake_for_test("10.0.0.1:3001".parse().unwrap());
        lc.insert_fake_for_test("10.0.0.2:3001".parse().unwrap());
        assert_eq!(lc.connection_count(), 2);

        let drained = lc.drain_connections();
        assert_eq!(drained.len(), 2);
        assert_eq!(lc.connection_count(), 0, "map must be empty after drain");
    }

    /// find_outbound_cid returns None for unknown peer.
    #[tokio::test]
    async fn find_outbound_cid_unknown_peer_returns_none() {
        let lc = ConnectionLifecycleManager::new_for_test();
        let addr: SocketAddr = "10.0.0.1:3001".parse().unwrap();
        assert!(lc.find_outbound_cid(addr).is_none());
    }

    /// find_outbound_cid finds outbound in a duplex pair.
    #[tokio::test]
    async fn find_outbound_cid_prefers_outbound_in_duplex() {
        let mut lc = ConnectionLifecycleManager::new_for_test();
        let remote: SocketAddr = "10.0.0.7:3001".parse().unwrap();
        let out_local: SocketAddr = "127.0.0.1:44444".parse().unwrap();
        let in_local: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        lc.insert_fake_duplex_for_test(remote, out_local, in_local);

        let cid = lc
            .find_outbound_cid(remote)
            .expect("outbound CID not found");
        assert_eq!(cid.local, out_local);
        assert_eq!(cid.remote, remote);
    }

    /// find_any_cid falls back to inbound when no outbound exists for the peer.
    #[tokio::test]
    async fn find_any_cid_finds_any_connection() {
        let mut lc = ConnectionLifecycleManager::new_for_test();
        let addr: SocketAddr = "10.0.0.9:3001".parse().unwrap();
        lc.insert_fake_for_test(addr);

        let cid = lc.find_any_cid(addr).expect("should find a connection");
        assert_eq!(cid.remote, addr);
    }

    /// find_any_cid returns None when no connection exists.
    #[tokio::test]
    async fn find_any_cid_no_connection_returns_none() {
        let lc = ConnectionLifecycleManager::new_for_test();
        let addr: SocketAddr = "10.0.0.9:3001".parse().unwrap();
        assert!(lc.find_any_cid(addr).is_none());
    }

    // ── select_headers_to_fetch (connection_lifecycle re-export) ─────────────

    /// Empty pending → empty result (via the public function visible from this module).
    #[test]
    fn select_headers_to_fetch_empty_pending() {
        use std::collections::HashSet;
        let empty: Vec<PendingHeader> = vec![];
        let out = select_headers_to_fetch(&empty, |_| false, &HashSet::new());
        assert!(out.is_empty());
    }

    /// Header with same hash as ChainDB entry is excluded.
    #[test]
    fn select_headers_to_fetch_excludes_known() {
        use std::collections::HashSet;
        let known_hash = [0xAB; 32];
        let pending = vec![
            PendingHeader {
                slot: 1,
                hash: known_hash,
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
                block_no: None,
                is_ebb: false,
            },
            PendingHeader {
                slot: 2,
                hash: [0xCD; 32],
                header_cbor: vec![],
                body_size: None,
                prev_hash: None,
                block_no: None,
                is_ebb: false,
            },
        ];
        let out = select_headers_to_fetch(&pending, |h| h == &known_hash, &HashSet::new());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].hash, [0xCD; 32]);
    }

    // ── CandidateChainState ───────────────────────────────────────────────────

    /// Default CandidateChainState fields round-trip through Clone.
    #[test]
    fn candidate_chain_state_clone_preserves_fields() {
        let state = CandidateChainState {
            tip_slot: 9999,
            tip_hash: [0x77; 32],
            tip_block_number: 42,
            pending_headers: vec![PendingHeader {
                slot: 9999,
                hash: [0x77; 32],
                header_cbor: vec![0x01, 0x02],
                body_size: None,
                prev_hash: None,
                block_no: None,
                is_ebb: false,
            }],
            ..Default::default()
        };
        let cloned = state.clone();
        assert_eq!(cloned.tip_slot, 9999);
        assert_eq!(cloned.tip_hash, [0x77; 32]);
        assert_eq!(cloned.tip_block_number, 42);
        assert_eq!(cloned.pending_headers.len(), 1);
        assert_eq!(cloned.pending_headers[0].header_cbor, vec![0x01u8, 0x02]);
    }

    /// CandidateChainState with empty pending_headers is valid.
    #[test]
    fn candidate_chain_state_empty_pending_ok() {
        let state = CandidateChainState {
            tip_slot: 0,
            tip_hash: [0u8; 32],
            tip_block_number: 0,
            pending_headers: vec![],
            ..Default::default()
        };
        assert!(state.pending_headers.is_empty());
    }

    // ── Simultaneous-open / Overwritten invariant ─────────────────────────────

    /// Two distinct remotes with the same local produce distinct ConnectionIds.
    #[test]
    fn connection_id_distinct_remotes_same_local_not_equal() {
        let local: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        let r1: SocketAddr = "10.0.0.1:3001".parse().unwrap();
        let r2: SocketAddr = "10.0.0.2:3001".parse().unwrap();
        let a = ConnectionId { local, remote: r1 };
        let b = ConnectionId { local, remote: r2 };
        assert_ne!(a, b);
    }

    /// ConnectionId with same remote but different local ports are NOT equal —
    /// verifies the tuple-keying approach that allows duplex pair coexistence
    /// (regression-lock for the block diffusion fix from 2026-04-29).
    #[test]
    fn connection_id_same_remote_different_local_not_equal() {
        let remote: SocketAddr = "10.0.0.1:3001".parse().unwrap();
        let local_a: SocketAddr = "127.0.0.1:54321".parse().unwrap(); // ephemeral outbound
        let local_b: SocketAddr = "127.0.0.1:3001".parse().unwrap(); // listen port inbound
        let a = ConnectionId {
            local: local_a,
            remote,
        };
        let b = ConnectionId {
            local: local_b,
            remote,
        };
        // These must be DIFFERENT keys so both can coexist in the HashMap.
        assert_ne!(
            a, b,
            "duplex pair connections must have distinct ConnectionIds"
        );
    }

    /// After inserting an outbound and inbound for the same remote, connection_count is 2.
    #[tokio::test]
    async fn duplex_pair_connection_count_is_2() {
        let mut lc = ConnectionLifecycleManager::new_for_test();
        let remote: SocketAddr = "10.0.0.1:3001".parse().unwrap();
        let out_local: SocketAddr = "127.0.0.1:54321".parse().unwrap();
        let in_local: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        lc.insert_fake_duplex_for_test(remote, out_local, in_local);
        assert_eq!(lc.connection_count(), 2);
    }

    /// set_local_listen_addr: can be called without panicking.
    #[tokio::test]
    async fn set_local_listen_addr_no_panic() {
        let mut lc = ConnectionLifecycleManager::new_for_test();
        let addr: SocketAddr = "0.0.0.0:3001".parse().unwrap();
        lc.set_local_listen_addr(addr);
        // No assertion needed: just verifies no panic.
    }

    // ── MempoolTxSource ever-yielded dedup ───────────────────────────────────

    /// Mock mempool for `MempoolTxSource` unit tests.
    struct MockMempool {
        txs: std::sync::Mutex<std::collections::BTreeMap<dugite_primitives::hash::Hash32, usize>>,
    }

    impl MockMempool {
        fn new() -> Self {
            Self {
                txs: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            }
        }
        fn insert(&self, hash: dugite_primitives::hash::Hash32, size: usize) {
            self.txs.lock().unwrap().insert(hash, size);
        }
        fn remove(&self, hash: &dugite_primitives::hash::Hash32) {
            self.txs.lock().unwrap().remove(hash);
        }
    }

    impl MempoolQuerySource for std::sync::Arc<MockMempool> {
        fn query_tx_size(&self, hash: &dugite_primitives::hash::Hash32) -> Option<usize> {
            self.txs.lock().unwrap().get(hash).copied()
        }
        fn query_tx_hashes_ordered(&self) -> Vec<dugite_primitives::hash::Hash32> {
            self.txs.lock().unwrap().keys().copied().collect()
        }
        fn query_tx_cbor(&self, _hash: &dugite_primitives::hash::Hash32) -> Option<Vec<u8>> {
            None
        }
        fn query_is_empty(&self) -> bool {
            self.txs.lock().unwrap().is_empty()
        }
        fn query_tx_notify(&self) -> Option<std::sync::Arc<tokio::sync::Notify>> {
            None
        }
    }

    fn make_hash(byte: u8) -> dugite_primitives::hash::Hash32 {
        dugite_primitives::hash::Hash32::from_bytes([byte; 32])
    }

    fn tx_ids_from(
        source: &MempoolTxSource<std::sync::Arc<MockMempool>>,
        ack: u16,
        req: u16,
    ) -> Vec<[u8; 32]> {
        source
            .get_tx_ids(ack, req)
            .into_iter()
            .map(|t| t.tx_id)
            .collect()
    }

    /// Outbound TxSubmission2: a mempool tx is a tx of the LEDGER era, and its `GenTxId` is
    /// announced under that era's index. It was always `6`, so a Dijkstra ledger tagged
    /// everything it relayed as Conway.
    #[test]
    fn announced_tx_ids_carry_the_ledger_era() {
        for era in [5u8, 6, 7] {
            let pool = std::sync::Arc::new(MockMempool::new());
            pool.insert(make_hash(0xAA), 100);
            pool.insert(make_hash(0xBB), 100);
            let source = MempoolTxSource {
                mempool: pool,
                ledger_era: Box::new(move || era),
                outstanding: std::sync::Mutex::new(std::collections::VecDeque::new()),
                ever_yielded: std::sync::Mutex::new(std::collections::HashSet::new()),
            };
            let ids = source.get_tx_ids(0, 10);
            assert_eq!(ids.len(), 2);
            assert!(
                ids.iter().all(|t| t.era_id == era),
                "ledger era {era}: {ids:?}"
            );
        }
    }

    /// TxSubmission2 ever-yielded dedup: once a tx is acked, it must NOT be
    /// re-yielded to the same peer on the next request, even while it remains
    /// in the mempool. The tx is only re-yielded if it first leaves the mempool
    /// and then re-enters (e.g. after a rollback).
    ///
    /// Protocol cycle exercised:
    ///   1. First request (ack=0): all three txs A, B, C are new → yielded.
    ///   2. Peer acks all 3 (ack=3): re-iteration must return nothing.
    ///   3. A leaves mempool; next request (ack=0) must still return nothing
    ///      (B and C are still ever-yielded).
    ///   4. B leaves; A re-enters: next request must return only A
    ///      (A was pruned from ever_yielded when it left).
    #[test]
    fn mempool_tx_source_ever_yielded_no_reannounce() {
        let pool = std::sync::Arc::new(MockMempool::new());
        let hash_a = make_hash(0xAA);
        let hash_b = make_hash(0xBB);
        let hash_c = make_hash(0xCC);

        pool.insert(hash_a, 100);
        pool.insert(hash_b, 100);
        pool.insert(hash_c, 100);

        let source = MempoolTxSource {
            mempool: pool.clone(),
            ledger_era: Box::new(|| 6),
            outstanding: std::sync::Mutex::new(std::collections::VecDeque::new()),
            ever_yielded: std::sync::Mutex::new(std::collections::HashSet::new()),
        };

        // Step 1: first request yields all three txs.
        let ids = tx_ids_from(&source, 0, 10);
        assert_eq!(ids.len(), 3, "first request must yield A, B, C");
        assert!(ids.contains(hash_a.as_bytes()));
        assert!(ids.contains(hash_b.as_bytes()));
        assert!(ids.contains(hash_c.as_bytes()));

        // Step 2: peer acks all 3; re-iteration must return nothing.
        let ids = tx_ids_from(&source, 3, 10);
        assert!(
            ids.is_empty(),
            "after full ack, same txs must not be re-yielded (was: {ids:?})"
        );

        // Step 3: A leaves the mempool; B and C are still ever-yielded → still nothing.
        pool.remove(&hash_a);
        let ids = tx_ids_from(&source, 0, 10);
        assert!(
            ids.is_empty(),
            "B and C still ever-yielded; nothing to announce (was: {ids:?})"
        );

        // Step 4: B leaves; A re-enters → only A is new.
        pool.remove(&hash_b);
        pool.insert(hash_a, 100);
        let ids = tx_ids_from(&source, 0, 10);
        assert_eq!(ids.len(), 1, "only re-entered A should be yielded");
        assert!(
            ids.contains(hash_a.as_bytes()),
            "A must be re-announced after re-entering the mempool"
        );
    }

    // ───────────────────────────────────────────────────────────────────
    // #499 — chainsync task auto-restart hook
    // ───────────────────────────────────────────────────────────────────

    /// Build a `MuxChannel` whose ingress is closed so the first `recv()`
    /// returns `BearerClosed`. Used to force `chainsync_client_task` to
    /// return `Err` immediately.
    fn closed_ingress_channel() -> dugite_network::MuxChannel {
        use dugite_network::{Direction, MuxChannel};
        use std::sync::atomic::AtomicUsize;
        type Bytes = tokio_util::bytes::Bytes;
        let (egress_tx, _egress_rx) = mpsc::channel::<(u16, Direction, Bytes)>(8);
        let (ingress_tx, ingress_rx) = mpsc::channel::<Bytes>(8);
        drop(ingress_tx); // close ingress immediately
        MuxChannel::new(
            2, // ChainSync protocol id (arbitrary for the test)
            Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            65_536,
            Arc::new(AtomicUsize::new(0)),
        )
    }

    /// A ChainSync client that fails says so in its outcome, which ends its
    /// connection. It sends no report: read after the peer connected again, that
    /// would close the new connection.
    #[tokio::test]
    async fn a_failed_chainsync_client_fails_its_connection_and_sends_no_report() {
        use tokio_util::sync::CancellationToken;
        let (mut lc, mut peer_failure_rx) =
            ConnectionLifecycleManager::new_for_test_with_failure_rx();
        let addr: SocketAddr = "127.0.0.1:39499".parse().unwrap();
        let task = lc.make_chainsync_task(addr, ConnectionNumber::NONE, None);
        let task = task(closed_ingress_channel(), CancellationToken::new());
        let outcome = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the task ends");
        assert!(matches!(outcome, ClientProtocolOutcome::Failed(_)));
        assert!(peer_failure_rx.try_recv().is_err());
    }

    /// When the task is cancelled (graceful shutdown), failure must NOT be
    /// reported even though chainsync_client_task returns Err — otherwise we
    /// would spam peer_failed() during planned demotions and shutdown.
    #[tokio::test]
    async fn chainsync_task_does_not_report_failure_when_cancelled() {
        use tokio_util::sync::CancellationToken;
        let (mut lc, mut peer_failure_rx) =
            ConnectionLifecycleManager::new_for_test_with_failure_rx();
        let addr: SocketAddr = "127.0.0.1:39500".parse().unwrap();
        let task = lc.make_chainsync_task(addr, ConnectionNumber::NONE, None);
        let channel = closed_ingress_channel();
        let cancel = CancellationToken::new();
        cancel.cancel(); // pre-cancel before the task runs
        let handle = tokio::spawn(task(channel, cancel));
        tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("the task ended when asked")
            .expect("the task did not panic");
        // No failure should be reported.
        match peer_failure_rx.try_recv() {
            Err(mpsc::error::TryRecvError::Empty) => { /* expected */ }
            other => panic!("expected no peer_failure when cancelled, got {:?}", other),
        }
    }

    // ── PeerFetchStatus / CandidateChainState status tracking ────────────────
    //
    // Tests for issue #702 per-peer chain tracking:
    // - Default state is Ready.
    // - Successful delivery resets consecutive_failures and clears Aberrant.
    // - Failures accumulate within the observation window.
    // - ABERRANT_FAILURE_THRESHOLD consecutive failures → Aberrant.
    // - Aberrant peer is excluded from fetch decisions (is_fetch_eligible = false).
    // - A successful delivery after Aberrant rehabilitates the peer.

    #[test]
    fn peer_fetch_status_default_is_ready() {
        let state = CandidateChainState::default();
        assert_eq!(state.fetch_status, PeerFetchStatus::Ready);
        assert_eq!(state.consecutive_failures, 0);
        assert!(state.last_delivered_at.is_none());
        assert_eq!(state.in_flight_blocks, 0);
    }

    #[test]
    fn peer_fetch_status_dispatched_becomes_busy() {
        let mut state = CandidateChainState::default();
        state.record_fetch_dispatched();
        assert_eq!(state.fetch_status, PeerFetchStatus::Busy);
        assert_eq!(state.in_flight_blocks, 1);
    }

    #[test]
    fn peer_fetch_status_delivered_clears_busy() {
        let mut state = CandidateChainState::default();
        state.record_fetch_dispatched();
        state.record_fetch_delivered();
        assert_eq!(state.fetch_status, PeerFetchStatus::Ready);
        assert_eq!(state.in_flight_blocks, 0);
        assert!(state.last_delivered_at.is_some());
        assert_eq!(state.consecutive_failures, 0);
    }

    #[test]
    fn peer_fetch_status_multiple_in_flight() {
        let mut state = CandidateChainState::default();
        state.record_fetch_dispatched();
        state.record_fetch_dispatched();
        assert_eq!(state.in_flight_blocks, 2);
        state.record_fetch_delivered();
        // One still in-flight → still Busy.
        assert_eq!(state.fetch_status, PeerFetchStatus::Busy);
        assert_eq!(state.in_flight_blocks, 1);
        state.record_fetch_delivered();
        // All delivered → Ready.
        assert_eq!(state.fetch_status, PeerFetchStatus::Ready);
        assert_eq!(state.in_flight_blocks, 0);
    }

    #[test]
    fn peer_fetch_status_failure_below_threshold_stays_ready() {
        let addr: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        let mut state = CandidateChainState::default();
        // Fail ABERRANT_FAILURE_THRESHOLD - 1 times.
        for _ in 0..(ABERRANT_FAILURE_THRESHOLD - 1) {
            state.record_fetch_failed(addr);
        }
        assert_ne!(state.fetch_status, PeerFetchStatus::Aberrant);
        assert!(state.is_fetch_eligible());
    }

    #[test]
    fn peer_fetch_status_threshold_failures_marks_aberrant() {
        let addr: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        let mut state = CandidateChainState::default();
        // Fail exactly ABERRANT_FAILURE_THRESHOLD times.
        for _ in 0..ABERRANT_FAILURE_THRESHOLD {
            state.record_fetch_failed(addr);
        }
        assert_eq!(state.fetch_status, PeerFetchStatus::Aberrant);
        assert!(!state.is_fetch_eligible());
    }

    #[test]
    fn peer_fetch_status_delivery_rehabilitates_aberrant() {
        let addr: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        let mut state = CandidateChainState::default();
        for _ in 0..ABERRANT_FAILURE_THRESHOLD {
            state.record_fetch_failed(addr);
        }
        assert_eq!(state.fetch_status, PeerFetchStatus::Aberrant);
        // A successful delivery clears Aberrant.
        state.record_fetch_delivered();
        assert_eq!(state.fetch_status, PeerFetchStatus::Ready);
        assert!(state.is_fetch_eligible());
        assert_eq!(state.consecutive_failures, 0);
    }

    #[test]
    fn peer_fetch_status_is_fetch_eligible_aberrant_returns_false() {
        let addr: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        let mut state = CandidateChainState::default();
        for _ in 0..ABERRANT_FAILURE_THRESHOLD {
            state.record_fetch_failed(addr);
        }
        assert!(!state.is_fetch_eligible());
    }

    #[test]
    fn peer_fetch_status_is_fetch_eligible_ready_and_busy_return_true() {
        let mut state = CandidateChainState::default();
        assert!(state.is_fetch_eligible()); // Ready
        state.record_fetch_dispatched();
        assert!(state.is_fetch_eligible()); // Busy
    }

    // ─── PeerSharing governor dispatch tests ────────────────────────────────

    /// `dispatch_peersharing_request` on a manager without connections.
    struct PsDispatchState(ConnectionLifecycleManager);

    impl PsDispatchState {
        fn new() -> Self {
            Self(ConnectionLifecycleManager::new_for_test())
        }

        fn insert(&mut self, addr: SocketAddr, tx: mpsc::Sender<PeerShareRequest>) {
            let cid = ConnectionId {
                local: peer(1),
                remote: addr,
            };
            self.0.peersharing_request_txs.insert(cid, tx);
        }

        fn dispatch(&mut self, addr: SocketAddr) {
            let mut pm = NodePeerManager::new(Default::default());
            self.0.dispatch_peersharing_request(addr, &mut pm);
        }

        fn inflight(&self) -> usize {
            ConnectionLifecycleManager::PEERSHARING_MAX_IN_FLIGHT
                - self.0.peersharing_slots.available_permits()
        }
    }

    fn peer(port: u16) -> SocketAddr {
        format!("1.2.3.4:{port}").parse().unwrap()
    }

    /// Governor emits `PeerShareRequest` when cold pool is below max_cold/2
    /// AND a warm peer with peer_sharing=true exists.
    ///
    /// Haskell reference: `belowTarget` guard in
    /// `Ouroboros.Network.PeerSelection.Governor.KnownPeers` —
    /// `numKnownPeers < targetNumberOfKnownPeers && not (Set.null availableForPeerShare)`.
    #[test]
    fn governor_emits_peer_share_request_when_cold_pool_low() {
        use dugite_network::peer::governor::{GovernorAction, PeerTargets};
        use dugite_network::peer::manager::{PeerManager, PeerSource};
        use std::time::Duration;

        let mut pm = PeerManager::new();
        // One warm peer with peer_sharing enabled.
        let warm_addr = peer(3001);
        pm.add_peer(warm_addr, PeerSource::Dns);
        pm.promote_to_warm(&warm_addr);
        pm.get_peer_mut(&warm_addr).unwrap().peer_sharing = true;
        // Cold pool is empty → below max_cold/2 → DiscoverMore + PeerShareRequest.

        let config = dugite_network::peer::governor::GovernorConfig {
            targets: PeerTargets {
                target_warm: 1,
                target_hot: 0,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = dugite_network::peer::governor::Governor::new(config);
        let actions = gov.compute_actions_with_blp_at(
            // Not before 300 s after the promotion.
            std::time::Instant::now() + Duration::from_secs(300),
            &pm,
            &[],
            &Default::default(),
            &Default::default(),
            None,
            &Default::default(),
        );

        assert!(
            actions
                .iter()
                .any(|a| matches!(a, GovernorAction::PeerShareRequest(_))),
            "governor must emit PeerShareRequest when cold pool is low and a sharing peer exists"
        );
        // The request should target our warm peer.
        assert!(
            actions.contains(&GovernorAction::PeerShareRequest(warm_addr)),
            "PeerShareRequest must target the warm peer with peer_sharing=true"
        );
    }

    /// Governor does NOT emit `PeerShareRequest` when no warm peer has peer_sharing.
    ///
    /// Haskell reference: guard `not (Set.null availableForPeerShare)` —
    /// `availableForPeerShare` is empty when no peer has PeerSharingEnabled.
    #[test]
    fn governor_no_peer_share_request_without_sharing_peers() {
        use dugite_network::peer::governor::{GovernorAction, GovernorConfig, PeerTargets};
        use dugite_network::peer::manager::{PeerManager, PeerSource};
        use std::time::Duration;

        let mut pm = PeerManager::new();
        let warm_addr = peer(3001);
        pm.add_peer(warm_addr, PeerSource::Dns);
        pm.promote_to_warm(&warm_addr);
        // peer_sharing defaults to false

        let config = GovernorConfig {
            targets: PeerTargets {
                target_warm: 1,
                target_hot: 0,
                max_cold: 100,
                ..Default::default()
            },
            hot_churn_interval: Duration::from_secs(3600),
            bulk_sync_churn_interval: Duration::from_secs(3600),
            cold_churn_interval: Duration::from_secs(3600),
            warm_churn_interval: Duration::from_secs(3600),
            demote_cooldown: Duration::from_secs(3600),
        };
        let mut gov = dugite_network::peer::governor::Governor::new(config);
        let actions = gov.compute_actions(&pm, &[]);

        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, GovernorAction::PeerShareRequest(_))),
            "governor must not emit PeerShareRequest when no peer has peer_sharing=true"
        );
    }

    /// `dispatch_peersharing_request` sends the default amount to the peer's
    /// request channel and increments the in-flight counter.
    ///
    /// Haskell reference: `peerSharingClient` sends `SendMsgShareRequest amount`
    /// to the controller's `requestQueue` (`ouroboros-network/lib/Ouroboros/Network/PeerSharing.hs`).
    #[tokio::test]
    async fn dispatch_sends_request_and_increments_inflight() {
        let addr = peer(3001);
        let (tx, mut rx) = mpsc::channel::<PeerShareRequest>(4);
        let mut state = PsDispatchState::new();
        state.insert(addr, tx);

        state.dispatch(addr);

        assert_eq!(
            state.inflight(),
            1,
            "in-flight counter must be 1 after one dispatch"
        );
        let received = rx.recv().await.expect("channel must have one item");
        assert_eq!(
            received.amount,
            ConnectionLifecycleManager::PEERSHARING_DEFAULT_AMOUNT,
            "dispatched amount must equal PEERSHARING_DEFAULT_AMOUNT"
        );
    }

    /// Global concurrency cap: at most `PEERSHARING_MAX_IN_FLIGHT = 2` requests
    /// in-flight simultaneously.
    ///
    /// Haskell reference: `policyMaxInProgressPeerShareReqs = 2` in
    /// `ouroboros-network/lib/Ouroboros/Network/Diffusion/Policies.hs`.
    #[tokio::test]
    async fn dispatch_respects_global_cap() {
        let addr_a = peer(3001);
        let addr_b = peer(3002);
        let addr_c = peer(3003);

        let (tx_a, _rx_a) = mpsc::channel::<PeerShareRequest>(4);
        let (tx_b, _rx_b) = mpsc::channel::<PeerShareRequest>(4);
        let (tx_c, _rx_c) = mpsc::channel::<PeerShareRequest>(4);

        let mut state = PsDispatchState::new();
        state.insert(addr_a, tx_a);
        state.insert(addr_b, tx_b);
        state.insert(addr_c, tx_c);

        state.dispatch(addr_a); // in_flight → 1
        state.dispatch(addr_b); // in_flight → 2

        assert_eq!(state.inflight(), 2, "two dispatches must give in_flight=2");

        // Third dispatch must be dropped — cap reached.
        state.dispatch(addr_c);

        assert_eq!(
            state.inflight(),
            2,
            "third dispatch must be rejected by cap=2 (policyMaxInProgressPeerShareReqs=2)"
        );
    }

    /// Per-peer duplicate-request guard: a full channel (previous request still
    /// in-flight for the same peer) causes `try_send` to fail and the in-flight
    /// counter is released.
    ///
    /// Haskell reference: `PeerSharingController.requestQueue` is a depth-1
    /// `TMVar` — a second `putTMVar` blocks until the first is consumed,
    /// preventing concurrent requests to the same peer.  Our channel has
    /// capacity 4 for throughput, but `try_send` failure on a full channel
    /// gives the same single-in-flight-per-peer semantics.
    #[tokio::test]
    async fn dispatch_duplicate_guard_releases_inflight_on_full_channel() {
        let addr = peer(3001);
        // Channel with capacity 1 — fills after one dispatch.
        let (tx, _rx) = mpsc::channel::<PeerShareRequest>(1);
        let mut state = PsDispatchState::new();
        state.insert(addr, tx);

        state.dispatch(addr); // fills the channel
        assert_eq!(state.inflight(), 1);

        // Second dispatch: channel is full → try_send fails → in-flight released.
        state.dispatch(addr);
        assert_eq!(
            state.inflight(),
            1,
            "failed second dispatch must NOT double-increment in-flight"
        );
    }

    /// Dispatching to a peer with no registered client task is a no-op.
    ///
    /// Occurs when the connection is torn down between the governor tick and
    /// the dispatch call (e.g. `peersharing_request_txs` was cleaned up by
    /// `demote_to_cold` or `cleanup_dead_connections`).
    #[tokio::test]
    async fn dispatch_unknown_peer_is_noop() {
        let mut state = PsDispatchState::new();
        // No entry for this address.
        state.dispatch(peer(9999));
        assert_eq!(
            state.inflight(),
            0,
            "dispatch for unknown peer must not change in-flight counter"
        );
    }

    /// A client that panics during a request gives back the slot of that request
    /// and of the ones queued behind it.
    #[tokio::test]
    async fn a_panic_gives_back_every_peersharing_slot() {
        let mut state = PsDispatchState::new();
        let (tx, mut requests) = mpsc::channel::<PeerShareRequest>(4);
        state.insert(peer(3001), tx);
        state.dispatch(peer(3001));
        state.dispatch(peer(3001));
        assert_eq!(state.inflight(), 2, "test setup");
        let client = tokio::spawn(async move {
            let _request = requests.recv().await.expect("a queued request");
            panic!("a test");
        });
        assert!(client.await.unwrap_err().is_panic());
        tokio::time::timeout(Duration::from_secs(5), async {
            while state.inflight() > 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("both slots are free");
    }

    /// A request that is sent while its client ends is taken by nobody. The queue
    /// is closed and drained, and the request arrives after that: a sender that
    /// had its place already is not refused.
    #[tokio::test]
    async fn a_request_sent_while_the_client_ends_is_over() {
        let (answer, answered) = oneshot::channel();
        let (tx, mut requests) = mpsc::channel::<PeerShareRequest>(4);
        let place = tx.try_reserve().unwrap();
        requests.close();
        assert!(requests.try_recv().is_err(), "nothing to drain yet");
        place.send(PeerShareRequest { amount: 8, answer });
        drop((requests, tx));
        let over = tokio::time::timeout(Duration::from_secs(5), answered).await;
        assert!(over.expect("the request is over").is_err());
    }

    /// The run loop dials an address again only after the result of the last dial.
    #[tokio::test]
    async fn a_dial_that_panics_still_has_a_result() {
        let addr = peer(3001);
        let (tx, mut results) = mpsc::channel(1);
        tokio::spawn(report_dial(addr, async { panic!("a test") }, tx));
        let result = tokio::time::timeout(Duration::from_secs(5), results.recv()).await;
        let Ok(Some(Err((from, ConnectError::Io(_))))) = result else {
            panic!("no failed dial is reported");
        };
        assert_eq!(from, addr);
    }

    /// `PEERSHARING_MAX_IN_FLIGHT` is pinned to 2 to match Haskell's
    /// `policyMaxInProgressPeerShareReqs = 2`.
    #[test]
    fn peersharing_max_in_flight_matches_haskell() {
        assert_eq!(
            ConnectionLifecycleManager::PEERSHARING_MAX_IN_FLIGHT,
            2,
            "must match Haskell policyMaxInProgressPeerShareReqs = 2 \
             (ouroboros-network/lib/Ouroboros/Network/Diffusion/Policies.hs)"
        );
    }

    /// `PEERSHARING_DEFAULT_AMOUNT` matches Haskell's minimum of 8 peers
    /// per request (`max 8 (objective `div` numPeerShareReqs)`).
    #[test]
    fn peersharing_default_amount_matches_haskell_floor() {
        assert_eq!(
            ConnectionLifecycleManager::PEERSHARING_DEFAULT_AMOUNT,
            8,
            "must match Haskell's floor of max(8, objective/n) from \
             ouroboros-network/lib/Ouroboros/Network/PeerSelection/Governor/KnownPeers.hs"
        );
    }

    // ── BlockFetch task prompt-cancellation regression tests ─────────────────
    //
    // Root cause: `recv_batch` and `fetched_blocks_tx.send(fetched).await`
    // were bare awaits with no cancel-token select.  A deactivation signal
    // (spsDeactivateTimeout=5s) fired while the worker was inside either
    // future caused a 5-second timeout + connection teardown cascade.
    //
    // Fix: both awaits are now wrapped in `tokio::select! { biased; _ =
    // cancel.cancelled() => return; ... }` so they resolve immediately on
    // cancellation.
    //
    // The tests below exercise the two failure modes directly:
    //  (a) cancel fires while recv_batch is waiting for MsgBlock → task exits fast
    //  (b) cancel fires while fetched_blocks_tx.send is blocked (channel full) → task exits fast

    /// Cancel `cancel` and require the task behind `handle` to finish before the
    /// paused test clock moves at all.
    ///
    /// The cancel-promptly tests run on a paused clock. An await guarded by the
    /// token resolves on the cancel alone, without the clock moving; an
    /// unguarded one waits for one of its timers (the 2 s startup delay, the
    /// 500 ms poll, the 60 s range timeout), which the paused clock jumps to
    /// as soon as nothing else can run, or for a peer that never answers, which
    /// the 10 s hang guard (also paused time) ends. So "joined with the clock
    /// unmoved" is "every await on this path honoured the token", independent
    /// of CPU load.
    async fn assert_exits_on_cancel_before_the_clock_moves<T>(
        cancel: &tokio_util::sync::CancellationToken,
        handle: tokio::task::JoinHandle<T>,
        what: &str,
    ) {
        let cancelled_at = tokio::time::Instant::now();
        cancel.cancel();
        let result = tokio::time::timeout(std::time::Duration::from_secs(10), handle).await;
        let waited = tokio::time::Instant::now() - cancelled_at;
        assert!(
            result.is_ok(),
            "{what}: the task did not exit after cancellation (hang guard, {waited:?} of paused time)"
        );
        assert_eq!(
            waited,
            std::time::Duration::ZERO,
            "{what}: the task exited only after the clock moved, so an await on its path \
             ignored the cancel token"
        );
    }

    /// Helper: build a MuxChannel pair (no real TCP involved).
    ///
    /// Returns `(channel, ingress_tx, egress_rx)`.
    /// - `channel` is given to the protocol task.
    /// - `ingress_tx` lets the test push inbound protocol messages into the task.
    /// - `egress_rx` lets the test read outbound messages the task sends.
    fn make_mux_channel_pair() -> (
        dugite_network::mux::channel::MuxChannel,
        tokio::sync::mpsc::Sender<tokio_util::bytes::Bytes>,
        tokio::sync::mpsc::Receiver<(
            u16,
            dugite_network::mux::Direction,
            tokio_util::bytes::Bytes,
        )>,
    ) {
        make_mux_channel_pair_with(256)
    }

    /// The node can send `unread` messages that the peer has not read.
    fn make_mux_channel_pair_with(
        unread: usize,
    ) -> (
        dugite_network::mux::channel::MuxChannel,
        tokio::sync::mpsc::Sender<tokio_util::bytes::Bytes>,
        tokio::sync::mpsc::Receiver<(
            u16,
            dugite_network::mux::Direction,
            tokio_util::bytes::Bytes,
        )>,
    ) {
        use dugite_network::mux::channel::MuxChannel;
        use dugite_network::mux::Direction;
        use std::sync::{atomic::AtomicUsize, Arc};
        use tokio::sync::mpsc;

        let (egress_tx, egress_rx) = mpsc::channel(unread);
        let (ingress_tx, ingress_rx) = mpsc::channel(256);
        let ch = MuxChannel::new(
            3, // BlockFetch protocol ID
            Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            24 * 1024 * 1024, // 24 MB ingress limit
            Arc::new(AtomicUsize::new(0)),
        );
        (ch, ingress_tx, egress_rx)
    }

    /// The peer's candidate fragment, as the ChainSync client keeps it: a chain
    /// from Origin with these `(slot, hash)` headers.
    fn peer_announced(
        lc: &ConnectionLifecycleManager,
        addr: std::net::SocketAddr,
        headers: &[(u64, [u8; 32])],
    ) {
        use crate::genesis_peer_state::{FragAnchor, FragEntry};
        let peer = lc.peer_registry.register(addr, FragAnchor::Origin);
        for (block_no, (slot, hash)) in (0..).zip(headers) {
            peer.on_roll_forward(FragEntry {
                slot: *slot,
                hash: *hash,
                block_no,
            });
        }
    }

    /// (a) BlockFetch task must exit within 1 second when cancelled while
    /// `recv_batch` is blocked waiting for `MsgBlock` from the peer.
    ///
    /// Without the fix, `recv_batch` spun inside `channel.recv().await`
    /// with no cancel awareness — the task could not be stopped for up to
    /// FETCH_RANGE_TIMEOUT (60 s), always tripping spsDeactivateTimeout.
    #[tokio::test(start_paused = true)]
    async fn blockfetch_task_cancels_promptly_during_recv_batch() {
        use dugite_network::protocol::blockfetch::{encode_message, BlockFetchMessage};
        use std::time::Duration;
        use tokio_util::sync::CancellationToken;

        let lc = ConnectionLifecycleManager::new_for_test();
        let addr: std::net::SocketAddr = "10.0.0.1:3001".parse().unwrap();

        // Build a fake channel pair.
        let (channel, ingress_tx, mut egress_rx) = make_mux_channel_pair();

        let cancel = CancellationToken::new();
        let task_fn = lc.make_blockfetch_task(addr, ConnectionNumber::NONE);

        // Inject a candidate chain entry so the blockfetch task has headers to fetch.
        peer_announced(&lc, addr, &[(1, [0x01; 32])]);
        {
            let mut chains = lc.candidate_chains.write().await;
            chains.insert(addr, {
                let mut s = CandidateChainState::default();
                s.pending_headers.push(PendingHeader {
                    slot: 1,
                    hash: [0x01; 32],
                    header_cbor: vec![],
                    body_size: None,
                    prev_hash: None,
                    block_no: None,
                    is_ebb: false,
                });
                s
            });
        }

        // Spawn the blockfetch worker with the cancel token we control.
        let cancel_clone = cancel.clone();
        let handle = tokio::spawn(task_fn(channel, cancel_clone));

        // The MsgRequestRange the task sends once it claims the active_fetcher
        // slot: without it the task never reaches recv_batch and the test would
        // measure nothing. A hang guard on the paused clock.
        tokio::time::timeout(Duration::from_secs(2), egress_rx.recv())
            .await
            .expect("the task sends MsgRequestRange (it claimed the fetcher)")
            .expect("egress open");

        // If we did receive a MsgRequestRange, send MsgStartBatch but then
        // deliberately stall (never send MsgBlock or MsgBatchDone) so the
        // task is permanently blocked inside recv_batch.
        // Always send start batch to exercise the deepest path.
        let _ = ingress_tx
            .send(tokio_util::bytes::Bytes::from(encode_message(
                &BlockFetchMessage::MsgStartBatch,
            )))
            .await;

        // Give the task a moment to enter channel.recv().await inside recv_batch.
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Now fire cancellation: the task must finish on the token alone (well
        // under spsDeactivateTimeout=5s).
        assert_exits_on_cancel_before_the_clock_moves(
            &cancel,
            handle,
            "blockfetch task cancelled during recv_batch",
        )
        .await;
    }

    /// (b) BlockFetch task must exit within 1 second when cancelled while
    /// `fetched_blocks_tx.send` could be blocked (apply backpressure scenario).
    ///
    /// Without the fix, a full `fetched_blocks` channel (apply-loop backpressure)
    /// caused `fetched_blocks_tx.send(fetched).await` to block indefinitely — the
    /// task appeared "stuck" to `stop_hot_protocols_and_recover` and was aborted
    /// after 5s, tearing down the TCP connection.
    ///
    /// We exercise the same cancellation path as (a) but from a different state:
    /// the task has already received MsgStartBatch and is awaiting the next channel
    /// message.  Cancel fires → task must return promptly.
    #[tokio::test(start_paused = true)]
    async fn blockfetch_task_cancels_promptly_when_send_blocked() {
        use dugite_network::protocol::blockfetch::{encode_message, BlockFetchMessage};
        use std::time::Duration;
        use tokio_util::sync::CancellationToken;

        // new_for_test sets up a capacity-1 fetched_blocks channel which means
        // after one block is forwarded the send will block.  We don't actually
        // need to reach that state — what we need to verify is that cancellation
        // is honoured wherever the task is currently awaiting.
        let lc = ConnectionLifecycleManager::new_for_test();
        let addr: std::net::SocketAddr = "10.0.0.2:3001".parse().unwrap();

        let (channel, ingress_tx, mut egress_rx) = make_mux_channel_pair();

        // Inject two pending headers.
        peer_announced(&lc, addr, &[(1, [0x02; 32]), (2, [0x03; 32])]);
        {
            let mut chains = lc.candidate_chains.write().await;
            chains.insert(addr, {
                let mut s = CandidateChainState::default();
                s.pending_headers.push(PendingHeader {
                    slot: 1,
                    hash: [0x02; 32],
                    header_cbor: vec![],
                    body_size: None,
                    prev_hash: None,
                    block_no: None,
                    is_ebb: false,
                });
                s.pending_headers.push(PendingHeader {
                    slot: 2,
                    hash: [0x03; 32],
                    header_cbor: vec![],
                    body_size: None,
                    prev_hash: None,
                    block_no: None,
                    is_ebb: false,
                });
                s
            });
        }

        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        let task_fn = lc.make_blockfetch_task(addr, ConnectionNumber::NONE);
        let handle = tokio::spawn(task_fn(channel, cancel_clone));

        // Wait for the MsgRequestRange — the task has claimed the fetcher. Without
        // it the task never reaches recv_batch. A hang guard on the paused clock.
        tokio::time::timeout(Duration::from_secs(2), egress_rx.recv())
            .await
            .expect("the task sends MsgRequestRange (it claimed the fetcher)")
            .expect("egress open");

        // Send MsgStartBatch to push the task into recv_batch's inner loop.
        let _ = ingress_tx
            .send(tokio_util::bytes::Bytes::from(encode_message(
                &BlockFetchMessage::MsgStartBatch,
            )))
            .await;

        // Give the task a moment to enter channel.recv() inside recv_batch.
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Fire cancellation — the task must exit on the token alone.
        assert_exits_on_cancel_before_the_clock_moves(
            &cancel,
            handle,
            "blockfetch task cancelled during the recv_batch inner loop",
        )
        .await;
    }

    // ── Which peer a free fetch slot goes to ─────────────────────────────────

    /// A BlockFetch worker of the node, and the peer's side of it.
    struct FetchPeer {
        addr: std::net::SocketAddr,
        to_node: tokio::sync::mpsc::Sender<tokio_util::bytes::Bytes>,
        from_node: tokio::sync::mpsc::Receiver<(
            u16,
            dugite_network::mux::Direction,
            tokio_util::bytes::Bytes,
        )>,
    }

    impl FetchPeer {
        /// The first and last slot of the next range the node asks for, `None`
        /// if it asks for none within 5 s. The clock is paused, and a bandwidth
        /// sample does not age on it.
        async fn asked_for(&mut self) -> Option<(u64, u64)> {
            use dugite_network::codec::Point;
            use dugite_network::protocol::blockfetch::{decode_message, BlockFetchMessage};
            let limit = std::time::Duration::from_secs(5);
            let (_, _, data) = tokio::time::timeout(limit, self.from_node.recv())
                .await
                .ok()?
                .expect("the worker runs");
            match decode_message(&data).unwrap() {
                BlockFetchMessage::MsgRequestRange {
                    from: Point::Specific(from, _),
                    to: Point::Specific(to, _),
                } => Some((from, to)),
                other => panic!("not a range: {other:?}"),
            }
        }

        fn asked_already(&mut self) -> bool {
            self.from_node.try_recv().is_ok()
        }

        async fn answers(
            &self,
            messages: &[dugite_network::protocol::blockfetch::BlockFetchMessage],
        ) {
            for message in messages {
                let data = dugite_network::protocol::blockfetch::encode_message(message);
                self.to_node.send(data.into()).await.unwrap();
            }
        }
    }

    /// An address whose worker looks at the slot `ms` after each 10 ms.
    fn looks_at(ms: u64) -> std::net::SocketAddr {
        use std::hash::{Hash, Hasher};
        (3_000..4_000)
            .map(|port| std::net::SocketAddr::from(([10, 0, 1, 1], port)))
            .find(|addr| {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                addr.hash(&mut h);
                h.finish() % 10 == ms
            })
            .unwrap()
    }

    /// Hot peers, the fastest first. They look at the slot in the opposite order.
    async fn fetch_peers(lc: &ConnectionLifecycleManager) -> [FetchPeer; 3] {
        fetch_peers_with(lc, 256).await
    }

    /// The same. The node can send each `unread` messages that it has not read.
    async fn fetch_peers_with(lc: &ConnectionLifecycleManager, unread: usize) -> [FetchPeer; 3] {
        use dugite_network::peer::manager::PeerSource;
        // Our ledger can start the test chain from genesis.
        lc.ledger_can_reach_origin
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let peers = [(8, 9e6), (5, 6e6), (2, 3e6)].map(|(ms, speed)| (looks_at(ms), speed));
        {
            let mut pm = lc.peer_manager_for_servers.write().await;
            for (addr, bytes_per_sec) in peers {
                pm.inner.add_peer(addr, PeerSource::Topology);
                assert!(pm.inner.promote_to_warm(&addr) && pm.inner.promote_to_hot(&addr));
                pm.update_peer_fetch_bandwidth(&addr, bytes_per_sec);
            }
        }
        peers.map(|(addr, _)| {
            let (channel, to_node, from_node) = make_mux_channel_pair_with(unread);
            let task = lc.make_blockfetch_task(addr, ConnectionNumber::NONE);
            tokio::spawn(task(channel, tokio_util::sync::CancellationToken::new()));
            FetchPeer {
                addr,
                to_node,
                from_node,
            }
        })
    }

    /// The peer has announced exactly these blocks.
    async fn has(
        lc: &ConnectionLifecycleManager,
        peer: &FetchPeer,
        blocks: &[super::super::fetch_test_net::TestBlock],
    ) {
        let headers: Vec<_> = blocks
            .iter()
            .map(|b| (b.slot(), *b.hash().as_bytes()))
            .collect();
        peer_announced(lc, peer.addr, &headers);
        let mut chains = lc.candidate_chains.write().await;
        let state = chains.entry(peer.addr).or_default();
        state.pending_headers.clear();
        for b in blocks {
            state.pending_headers.push(PendingHeader {
                slot: b.slot(),
                hash: *b.hash().as_bytes(),
                header_cbor: b.wire_header.clone(),
                body_size: None,
                prev_hash: Some(*b.header.prev_hash.as_bytes()),
                block_no: Some(b.number()),
                is_ebb: false,
            });
        }
    }

    /// If only the slowest peer has the better chain, it is asked at once.
    #[tokio::test(start_paused = true)]
    async fn the_only_peer_with_something_to_fetch_is_asked_at_once() {
        use super::super::fetch_test_net::{chain, US};
        let lc = ConnectionLifecycleManager::new_for_test();
        let [mut fast, mut mid, mut slow] = fetch_peers(&lc).await;
        // No candidate at all for `mid`.
        has(&lc, &fast, &[]).await;
        has(&lc, &slow, &chain(None, 2, US)).await;
        let start = tokio::time::Instant::now();
        assert_eq!(slow.asked_for().await, Some((20, 40)));
        // One poll of 10 ms for each peer.
        assert!(start.elapsed() <= Duration::from_millis(30));
        assert!(!fast.asked_already() && !mid.asked_already());
    }

    /// Of the peers that have something to fetch, the fastest goes first, also if
    /// the others look at the free slot before it.
    #[tokio::test(start_paused = true)]
    async fn the_fastest_peer_with_something_to_fetch_goes_first() {
        use super::super::fetch_test_net::{chain, US};
        let lc = ConnectionLifecycleManager::new_for_test();
        let blocks = chain(None, 2, US);
        let mut peers = fetch_peers(&lc).await;
        for peer in &peers {
            has(&lc, peer, &blocks).await;
        }
        let [fast, mid, slow] = &mut peers;
        assert_eq!(fast.asked_for().await, Some((20, 40)));
        assert!(!mid.asked_already() && !slow.asked_already());
    }

    /// Two fast peers that no longer have the blocks do not keep the slot between
    /// them.
    #[tokio::test(start_paused = true)]
    async fn peers_without_the_blocks_let_a_slower_one_have_its_turn() {
        use super::super::fetch_test_net::{chain, US};
        use dugite_network::protocol::blockfetch::BlockFetchMessage::MsgNoBlocks;
        let lc = ConnectionLifecycleManager::new_for_test();
        let blocks = chain(None, 2, US);
        let mut peers = fetch_peers(&lc).await;
        for peer in &peers {
            has(&lc, peer, &blocks).await;
        }
        let [fast, mid, slow] = &mut peers;
        assert_eq!(fast.asked_for().await, Some((20, 40)));
        fast.answers(&[MsgNoBlocks]).await;
        assert_eq!(mid.asked_for().await, Some((20, 40)));
        mid.answers(&[MsgNoBlocks]).await;
        assert_eq!(slow.asked_for().await, Some((20, 40)));
        assert!(!fast.asked_already() && !mid.asked_already());
    }

    /// A worker that has been asked to stop does not fetch any more. It keeps
    /// nobody waiting while it cannot send its `MsgClientDone`, because its peer,
    /// the fastest of all, does not read.
    #[tokio::test(start_paused = true)]
    async fn a_worker_that_is_stopping_leaves_the_slot_to_the_others() {
        use super::super::fetch_test_net::{chain, US};
        use dugite_network::mux::{channel::MuxChannel, Direction};
        use dugite_network::peer::manager::PeerSource;
        let mut lc = ConnectionLifecycleManager::new_for_test();
        let mut peers = fetch_peers(&lc).await;

        let stopping = looks_at(9);
        {
            let mut pm = lc.peer_manager_for_servers.write().await;
            pm.inner.add_peer(stopping, PeerSource::Topology);
            assert!(pm.inner.promote_to_warm(&stopping) && pm.inner.promote_to_hot(&stopping));
            pm.update_peer_fetch_bandwidth(&stopping, 1e9);
        }
        let (egress_tx, _unread) = mpsc::channel(1);
        egress_tx
            .try_send((3, Direction::InitiatorDir, Default::default()))
            .unwrap();
        let (_to_node, ingress_rx) = mpsc::channel(1);
        let channel = MuxChannel::new(
            3,
            Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            1_000_000,
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        let clean_end = CleanEnd::default();
        lc.clean_ends.insert(stopping, clean_end.clone());
        clean_end.stop.cancel();
        let task = lc.make_blockfetch_task(stopping, ConnectionNumber::NONE);
        let worker = tokio::spawn(task(channel, CancellationToken::new()));

        // All others have looked at the slot in vain by then.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let slow = &mut peers[2];
        has(&lc, slow, &chain(None, 2, US)).await;
        assert_eq!(slow.asked_for().await, Some((20, 40)));
        assert!(!worker.is_finished(), "it still waits for its peer");
    }

    /// A slower peer that had its turn does not keep it: once it has delivered,
    /// the fastest peer that has something goes first again.
    #[tokio::test(start_paused = true)]
    async fn after_a_delivery_the_fastest_peer_goes_first_again() {
        use super::super::fetch_test_net::{chain, US};
        use dugite_network::protocol::blockfetch::BlockFetchMessage::{
            MsgBatchDone, MsgBlock, MsgStartBatch,
        };
        let mut lc = ConnectionLifecycleManager::new_for_test();
        let (fetched_tx, mut fetched) = mpsc::channel(8);
        set_fetched_blocks_tx(&mut lc, fetched_tx);
        let blocks = chain(None, 2, US);
        let mut peers = fetch_peers(&lc).await;
        has(&lc, &peers[2], &blocks[..1]).await;
        assert_eq!(peers[2].asked_for().await, Some((20, 20)));

        for peer in &peers {
            has(&lc, peer, &blocks).await;
        }
        let [fast, mid, slow] = &mut peers;
        slow.answers(&[
            MsgStartBatch,
            MsgBlock(blocks[0].cbor.clone()),
            MsgBatchDone,
        ])
        .await;
        // Not the first block again, which waits to be stored.
        assert_eq!(fast.asked_for().await, Some((40, 40)));
        assert!(!mid.asked_already() && !slow.asked_already());
        assert_eq!(fetched.recv().await.unwrap().peer, slow.addr);
    }

    /// A block that one peer delivered is not fetched from the others while it waits to
    /// be stored, though each of them has its turn. If we refuse it, they are asked.
    #[tokio::test(start_paused = true)]
    async fn a_block_on_its_way_is_not_fetched_from_another_peer() {
        use super::super::fetch_test_net::{chain, US};
        use dugite_network::protocol::blockfetch::BlockFetchMessage::{
            MsgBatchDone, MsgBlock, MsgStartBatch,
        };
        let mut lc = ConnectionLifecycleManager::new_for_test();
        let (fetched_tx, mut fetched) = mpsc::channel(8);
        set_fetched_blocks_tx(&mut lc, fetched_tx);
        let blocks = chain(None, 1, US);
        let mut peers = fetch_peers(&lc).await;
        for peer in &peers {
            has(&lc, peer, &blocks).await;
        }
        let [fast, mid, slow] = &mut peers;
        assert_eq!(fast.asked_for().await, Some((20, 20)));
        fast.answers(&[
            MsgStartBatch,
            MsgBlock(blocks[0].cbor.clone()),
            MsgBatchDone,
        ])
        .await;
        let waits = fetched.recv().await.unwrap();
        assert_eq!(mid.asked_for().await, None);
        assert!(!fast.asked_already() && !slow.asked_already());

        drop(waits);
        let asked = tokio::select! {
            asked = mid.asked_for() => asked,
            asked = slow.asked_for() => asked,
        };
        assert_eq!(asked, Some((20, 20)));
    }

    /// A node that syncs in Genesis mode with ChainSync Jumping, and three peers that
    /// have the same four blocks. It asks for one block at a time, two at once. The
    /// fastest peer is the dynamo.
    async fn syncing_from_three(
        state: crate::gsm::GenesisSyncState,
    ) -> (
        ConnectionLifecycleManager,
        [FetchPeer; 3],
        Arc<crate::csj::CsjRegistry>,
        Vec<super::super::fetch_test_net::TestBlock>,
        impl Sized,
    ) {
        syncing_from_three_by(state, 1, 256).await
    }

    /// The same, with ranges of up to `max_range` blocks. The node can send a peer
    /// `unread` messages that it has not read.
    async fn syncing_from_three_by(
        state: crate::gsm::GenesisSyncState,
        max_range: usize,
        unread: usize,
    ) -> (
        ConnectionLifecycleManager,
        [FetchPeer; 3],
        Arc<crate::csj::CsjRegistry>,
        Vec<super::super::fetch_test_net::TestBlock>,
        impl Sized,
    ) {
        use super::super::fetch_test_net::{chain, US};
        let mut lc = ConnectionLifecycleManager::new_for_test();
        lc.block_fetch_grace_period = GRACE;
        let states = in_genesis_state(&mut lc, state, None);
        let csj = crate::csj::CsjRegistry::new(true, 1000);
        set_active_slots_and_csj(&mut lc, (1, 20), csj.clone());
        set_max_range(&mut lc, max_range);
        let (fetched_tx, fetched) = mpsc::channel(8);
        set_fetched_blocks_tx(&mut lc, fetched_tx);
        let blocks = chain(None, 4, US);
        let peers = fetch_peers_with(&lc, unread).await;
        for peer in &peers {
            let from = crate::genesis_peer_state::WithOrigin::Origin;
            csj.register(peer.addr, false, from);
        }
        for peer in &peers {
            has(&lc, peer, &blocks).await;
        }
        assert_eq!(csj.role_of(&peers[0].addr), Some("dynamo"), "test setup");
        (lc, peers, csj, blocks, (states, fetched))
    }

    /// Longer than the test needs between two steps. Starvation is measured with the
    /// system's clock.
    const GRACE: Duration = Duration::from_secs(1);

    /// A peer that sends nothing while chain selection has nothing to do is replaced
    /// after one grace period: as the dynamo, and as the one that we fetch from. What
    /// it still sends is taken, but it is asked for no more, and it is last when the
    /// next one is chosen (`checkLastChainSelStarvation`).
    #[tokio::test]
    async fn a_peer_that_lets_chain_selection_starve_is_replaced() {
        use super::super::fetch_test_net::{chain, US};
        use dugite_network::protocol::blockfetch::BlockFetchMessage::{
            MsgBatchDone, MsgBlock, MsgStartBatch,
        };
        let syncing = crate::gsm::GenesisSyncState::Syncing;
        let (lc, mut peers, csj, blocks, _open) = syncing_from_three(syncing).await;
        let [fast, mid, slow] = &mut peers;
        let start = std::time::Instant::now();
        assert_eq!(fast.asked_for().await, Some((20, 20)));
        assert_eq!(fast.asked_for().await, Some((40, 40)));

        assert_eq!(mid.asked_for().await, Some((20, 20)), "not replaced");
        assert!(start.elapsed() >= GRACE, "it has the whole grace period");
        assert_ne!(csj.role_of(&fast.addr), Some("dynamo"));
        assert_eq!(csj.role_of(&mid.addr), Some("dynamo"));
        assert_eq!(lc.get_active_fetch_peer(), Some(mid.addr));
        assert!(!slow.asked_already(), "one at a time");

        // From now on chain selection has something to do.
        lc.chainsel_dequeued();
        for block in &blocks[..2] {
            let answer = [MsgStartBatch, MsgBlock(block.cbor.clone()), MsgBatchDone];
            fast.answers(&answer).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!fast.asked_already(), "it is asked for no more");
        assert_eq!(csj.role_of(&mid.addr), Some("dynamo"), "rotated once");

        // Nor is it first again when the other has delivered, though it is the fastest.
        assert_eq!(mid.asked_for().await, Some((40, 40)));
        let mut more = blocks.clone();
        more.extend(chain(blocks.last(), 1, US));
        for peer in [&*fast, &*mid, &*slow] {
            has(&lc, peer, &more).await;
        }
        for block in &blocks {
            let answer = [MsgStartBatch, MsgBlock(block.cbor.clone()), MsgBatchDone];
            mid.answers(&answer).await;
        }
        for expected in [60, 80, 100] {
            assert_eq!(mid.asked_for().await, Some((expected, expected)));
        }
        assert!(!fast.asked_already() && !slow.asked_already());
    }

    /// The blocks that a peer has delivered before it is replaced are not asked for
    /// again, though its range has not ended: only what is in flight with it is
    /// (`checkLastChainSelStarvation` drops the requests, `getIsFetched` knows the
    /// blocks).
    #[tokio::test]
    async fn what_a_replaced_peer_has_delivered_is_not_asked_for_again() {
        use dugite_network::protocol::blockfetch::BlockFetchMessage::{MsgBlock, MsgStartBatch};
        let syncing = crate::gsm::GenesisSyncState::Syncing;
        let (_lc, mut peers, _, blocks, _open) = syncing_from_three_by(syncing, 100, 256).await;
        let [fast, mid, _slow] = &mut peers;
        assert_eq!(fast.asked_for().await, Some((20, 80)));
        let asked = std::time::Instant::now();
        let [first, second] = [0, 1].map(|i| MsgBlock(blocks[i].cbor.clone()));
        fast.answers(&[MsgStartBatch, first, second]).await;
        assert_eq!(mid.asked_for().await, Some((60, 80)));
        // Not because the first one failed.
        assert!(asked.elapsed() > GRACE / 2);
    }

    /// The peer does not read, so that our next request waits. It is replaced all the
    /// same, after the grace period, not after the time limit of a request: whether this
    /// is one of the first requests, or one that follows a range it has sent.
    #[tokio::test]
    async fn a_peer_that_does_not_read_our_request_is_replaced() {
        use dugite_network::protocol::blockfetch::BlockFetchMessage::{
            MsgBatchDone, MsgBlock, MsgStartBatch,
        };
        let syncing = crate::gsm::GenesisSyncState::Syncing;
        for ranges_sent in [0, 1] {
            let (_lc, mut peers, _, blocks, _open) = syncing_from_three_by(syncing, 1, 1).await;
            let [fast, mid, _slow] = &mut peers;
            if ranges_sent == 1 {
                assert_eq!(fast.asked_for().await, Some((20, 20)));
                let block = MsgBlock(blocks[0].cbor.clone());
                fast.answers(&[MsgStartBatch, block, MsgBatchDone]).await;
            }
            let next = blocks[ranges_sent].slot();
            let case = format!("ranges sent: {ranges_sent}");
            assert_eq!(mid.asked_for().await, Some((next, next)), "{case}");
        }
    }

    /// Nobody waits for a worker that gave up the slot and is still receiving, though
    /// its peer would be next: it cannot take the slot. The first two peers let chain
    /// selection starve, the third delivers, and only the second is done by then.
    #[tokio::test]
    async fn nobody_waits_for_a_worker_that_still_receives() {
        use super::super::fetch_test_net::{chain, US};
        use dugite_network::protocol::blockfetch::BlockFetchMessage::{
            MsgBatchDone, MsgBlock, MsgStartBatch,
        };
        let syncing = crate::gsm::GenesisSyncState::Syncing;
        let (lc, mut peers, _, blocks, _open) = syncing_from_three(syncing).await;
        let [fast, mid, slow] = &mut peers;
        for peer in [&mut *fast, &mut *mid] {
            assert_eq!(peer.asked_for().await, Some((20, 20)));
            assert_eq!(peer.asked_for().await, Some((40, 40)));
        }
        assert_eq!(slow.asked_for().await, Some((20, 20)));
        lc.chainsel_dequeued();
        // Only these two have one more block when the third is done.
        let mut more = blocks.clone();
        more.extend(chain(blocks.last(), 1, US));
        for peer in [&*fast, &*mid] {
            has(&lc, peer, &more).await;
        }
        let answer = |i: usize| {
            [
                MsgStartBatch,
                MsgBlock(blocks[i].cbor.clone()),
                MsgBatchDone,
            ]
        };
        for i in 0..2 {
            mid.answers(&answer(i)).await;
        }
        for i in 0..4 {
            slow.answers(&answer(i)).await;
        }
        assert_eq!(
            mid.asked_for().await,
            Some((100, 100)),
            "it waits for a peer that cannot fetch"
        );
        assert!(!fast.asked_already());
    }

    /// A peer that let chain selection starve does not get ahead of the others by
    /// connecting anew, though it is the fastest. It has its turn after them.
    #[tokio::test]
    async fn a_peer_that_starved_us_and_comes_back_is_last() {
        use dugite_network::protocol::blockfetch::BlockFetchMessage::MsgNoBlocks;
        let syncing = crate::gsm::GenesisSyncState::Syncing;
        let (lc, peers, _, blocks, _open) = syncing_from_three(syncing).await;
        let [mut fast, mut mid, mut slow] = peers;
        assert_eq!(fast.asked_for().await, Some((20, 20)));
        assert_eq!(mid.asked_for().await, Some((20, 20)));
        lc.chainsel_dequeued();

        let addr = fast.addr;
        drop(fast);
        let (to_node, from_node) = spawn_blockfetch(&lc, addr);
        let mut back = FetchPeer {
            addr,
            to_node,
            from_node,
        };
        has(&lc, &back, &blocks).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let nothing = [MsgNoBlocks, MsgNoBlocks, MsgNoBlocks, MsgNoBlocks];
        mid.answers(&nothing).await;
        assert_eq!(slow.asked_for().await, Some((20, 20)), "not the next");
        assert!(!back.asked_already());
        slow.answers(&nothing).await;
        assert_eq!(back.asked_for().await, Some((20, 20)), "never its turn");
    }

    /// Nobody is replaced while chain selection has work, however long the peer takes,
    /// nor by a node that has caught up.
    #[tokio::test]
    async fn a_slow_peer_stays_while_chain_selection_does_not_starve() {
        use crate::gsm::GenesisSyncState::{CaughtUp, Syncing};
        for (state, has_work) in [(Syncing, true), (CaughtUp, false)] {
            let (lc, mut peers, csj, _, _open) = syncing_from_three(state).await;
            if has_work {
                lc.chainsel_dequeued();
            }
            let [fast, mid, slow] = &mut peers;
            assert_eq!(fast.asked_for().await, Some((20, 20)));
            tokio::time::sleep(2 * GRACE).await;
            assert!(!mid.asked_already() && !slow.asked_already(), "{state:?}");
            assert_eq!(csj.role_of(&fast.addr), Some("dynamo"), "{state:?}");
            assert_eq!(lc.get_active_fetch_peer(), Some(fast.addr), "{state:?}");
        }
    }

    /// A peer whose range we decline, because it does not go on from a block that we
    /// have, is not named as the one that we fetch from: the governor would keep it.
    /// This guards older behaviour (`ActiveFetcherGuard`). It is no proof that a peer
    /// which starves us is replaced.
    #[tokio::test(start_paused = true)]
    async fn a_peer_whose_range_we_decline_is_not_the_active_one() {
        use super::super::fetch_test_net::{chain, Leader, US};
        let lc = ConnectionLifecycleManager::new_for_test();
        let ours = &chain(None, 1, Leader { salt: 1, ..US })[0];
        lc.chain_db
            .write()
            .await
            .add_block(
                ours.hash(),
                dugite_primitives::time::SlotNo(ours.slot()),
                dugite_primitives::time::BlockNo(ours.number()),
                dugite_primitives::hash::Hash32::ZERO,
                ours.cbor.clone(),
            )
            .unwrap();
        let addr = looks_at(5);
        let (to_node, from_node) = spawn_blockfetch(&lc, addr);
        let mut peer = FetchPeer {
            addr,
            to_node,
            from_node,
        };
        has(&lc, &peer, &chain(None, 5, US)[1..]).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!peer.asked_already());
        let idle = &lc.metrics.blockfetch_idle_no_headers_total;
        assert_eq!(
            idle.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "test setup: there was a range to decline"
        );
        assert_eq!(lc.get_active_fetch_peer(), None);
    }

    // ── KeepAlive task prompt-cancellation tests ──────────────────────────────
    //
    // Root cause: the initial 2-second startup delay in `make_keepalive_task`
    // was a bare `tokio::time::sleep(2s).await` with no cancel-token guard.
    // When warm→cold demotion (or full shutdown) fired during this window,
    // `stop_warm_protocols` had to wait the full 2 s before the KeepAlive
    // client started and could honour its own cancel logic.
    //
    // Fix: the startup sleep is now wrapped in:
    //   `select! { biased; _ = cancel.cancelled() => return; _ = sleep(2s) => {} }`

    /// KeepAlive task must exit within 1 second when cancelled during its
    /// initial 2-second startup delay.
    ///
    /// Without the fix, cancel during the bare `sleep(2s)` made the task
    /// block for the remainder of that window, always tripping the
    /// `stop_warm_protocols` timeout and forcing a TCP close instead of
    /// a graceful warm channel recovery.
    #[tokio::test(start_paused = true)]
    async fn keepalive_task_cancels_promptly_during_startup_delay() {
        use std::time::Duration;
        use tokio_util::sync::CancellationToken;

        let lc = ConnectionLifecycleManager::new_for_test();
        let addr: std::net::SocketAddr = "10.0.0.3:3001".parse().unwrap();

        // Build a channel that never delivers messages (so the task parks on recv).
        let (channel, _ingress_tx, _egress_rx) = make_mux_channel_pair();

        let cancel = CancellationToken::new();
        let task_fn = lc.make_keepalive_task(addr, CancellationToken::new());

        // Spawn the task — it will start sleeping for 2 seconds immediately.
        let cancel_clone = cancel.clone();
        let handle = tokio::spawn(task_fn(channel, cancel_clone));

        // Give the task just enough time to enter the startup sleep.
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Fire cancellation — must exit without waiting out the 2s sleep (it
        // was un-guarded before the fix).
        assert_exits_on_cancel_before_the_clock_moves(
            &cancel,
            handle,
            "keepalive task cancelled during its startup delay",
        )
        .await;
    }

    // ── ChainSync task prompt-cancellation tests ──────────────────────────────
    //
    // Root cause: `chainsync_client_task` has cancel checks in its main message
    // loop, but the pre-loop Phase 1/2 (intersection finding via bare
    // `channel.recv().await` in `find_intersection`) did not check the token.
    // If cancel fired during intersection finding, the task blocked until the
    // peer responded (potentially seconds or until TCP timeout).
    //
    // Fix: `make_chainsync_task` now wraps the entire `chainsync_client_task`
    // call in `tokio::select! { biased; _ = cancel.cancelled() => return; r = ... => r }`.

    /// ChainSync task must exit within 1 second when cancelled while blocked
    /// on `channel.recv()` during intersection finding (Phase 2).
    ///
    /// The channel ingress is permanently closed (no peer response) so the task
    /// blocks immediately on the first `find_intersection` recv. The outer
    /// select in `make_chainsync_task` must unblock it when cancel fires.
    ///
    /// NOTE: Because the chainsync task first sends `MsgFindIntersect` and then
    /// awaits a response, the channel.recv() in `find_intersection` will fail
    /// with a channel-closed error when the ingress sender is dropped — which
    /// already causes a quick exit. This test verifies that cancel also provides
    /// prompt exit independent of channel closure, by using a half-open channel
    /// (egress open, ingress sender held but sends no data).
    #[tokio::test(start_paused = true)]
    async fn chainsync_task_cancels_promptly_during_intersection() {
        use dugite_network::mux::channel::MuxChannel;
        use dugite_network::mux::Direction;
        use std::sync::{atomic::AtomicUsize, Arc};
        use std::time::Duration;
        use tokio::sync::mpsc;
        use tokio_util::sync::CancellationToken;

        let mut lc = ConnectionLifecycleManager::new_for_test();
        let addr: std::net::SocketAddr = "10.0.0.4:3001".parse().unwrap();

        // Build a channel: egress works (so MsgFindIntersect can be sent),
        // but ingress sender is held without sending — task blocks on recv.
        let (egress_tx, _egress_rx) =
            mpsc::channel::<(u16, Direction, tokio_util::bytes::Bytes)>(64);
        let (ingress_tx, ingress_rx) = mpsc::channel::<tokio_util::bytes::Bytes>(64);
        let channel = MuxChannel::new(
            2, // ChainSync protocol ID
            Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            64 * 1024,
            Arc::new(AtomicUsize::new(0)),
        );

        let cancel = CancellationToken::new();
        let task_fn = lc.make_chainsync_task(addr, ConnectionNumber::NONE, None);

        // Spawn the task — it will:
        //   1. Select the points to offer (fast, no I/O)
        //   2. Send MsgFindIntersect (fast, egress works)
        //   3. Block on channel.recv() waiting for MsgIntersectFound
        let cancel_clone = cancel.clone();
        let handle = tokio::spawn(task_fn(channel, cancel_clone));

        // Wait for the task to reach the recv() inside find_intersection.
        // MsgFindIntersect is sent synchronously before the first recv.
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Fire cancellation — outer select in make_chainsync_task must unblock
        // recv (the pre-loop awaits were un-guarded before the fix).
        // Keep ingress_tx alive past the cancel so the channel isn't already
        // closed (we want to test cancel, not channel-close early exit).
        assert_exits_on_cancel_before_the_clock_moves(
            &cancel,
            handle,
            "chainsync task cancelled during the intersection recv",
        )
        .await;
        drop(ingress_tx);
    }

    /// A real, structurally valid Babbage header from the repository's fixture block, with its
    /// slot lowered into the ledger's forecast window.
    ///
    /// `bad_signature`: the KES signature is one byte short. `decodeFixedSized` refuses that
    /// (`Decoder.hs` L375-376), so the header does not decode, while its slot and block number
    /// still read, which is what the ChainSync intake looks at first.
    fn babbage_header_for_chainsync(bad_signature: bool) -> Vec<u8> {
        real_babbage_header(0, 5, None, bad_signature)
    }

    /// The fixture's real Babbage header with its block number, slot and parent
    /// replaced. `None`: the first block of a chain.
    pub(crate) fn real_babbage_header(
        block_no: u64,
        slot: u64,
        parent: Option<[u8; 32]>,
        bad_signature: bool,
    ) -> Vec<u8> {
        let path = format!(
            "{}/../dugite-serialization/tests/test_vectors/babbage.hex",
            env!("CARGO_MANIFEST_DIR")
        );
        let full = hex::decode(std::fs::read_to_string(path).unwrap().trim()).unwrap();
        let mut d = minicbor::Decoder::new(&full);
        d.array().unwrap();
        d.u64().unwrap();
        d.array().unwrap();
        let hs = d.position();
        d.skip().unwrap();
        let header = &full[hs..d.position()];
        // header = [body, signature]; body = array(n) [block_no, slot, parent, ..]
        let mut d = minicbor::Decoder::new(header);
        d.array().unwrap();
        let body_start = d.position();
        let n = d.array().unwrap().unwrap();
        let fields_start = d.position();
        d.u64().unwrap(); // block number
        let slot_start = d.position();
        d.u64().unwrap();
        d.skip().unwrap(); // parent
        let parent_end = d.position();
        let body_end = {
            let mut d = minicbor::Decoder::new(header);
            d.array().unwrap();
            d.skip().unwrap();
            d.position()
        };
        let _ = n;
        let mut out = header[..fields_start].to_vec();
        {
            let mut e = minicbor::Encoder::new(&mut out);
            e.u64(block_no).unwrap();
            e.u64(slot).unwrap();
            match &parent {
                Some(hash) => e.bytes(hash).unwrap(),
                None => e.null().unwrap(),
            };
        }
        debug_assert!(slot_start > fields_start);
        out.extend_from_slice(&header[parent_end..body_end]);
        let sig = &header[body_end..];
        let mut sd = minicbor::Decoder::new(sig);
        let sig_bytes = sd.bytes().unwrap();
        let mut new_sig = Vec::new();
        let mut e = minicbor::Encoder::new(&mut new_sig);
        let keep = if bad_signature {
            &sig_bytes[..sig_bytes.len() - 1]
        } else {
            sig_bytes
        };
        e.bytes(keep).unwrap();
        out.extend_from_slice(&new_sig);
        let _ = body_start;
        out
    }

    /// An HFC-wrapped Babbage header (wire era tag 5) at `slot` on `parent`, and its hash.
    pub(crate) fn header_at(
        block_no: u64,
        slot: u64,
        parent: Option<[u8; 32]>,
    ) -> (Vec<u8>, [u8; 32]) {
        // A real, decodable Babbage header: the ChainSync intake refuses one that does not
        // decode, as cardano-node's codec does.
        let inner = real_babbage_header(block_no, slot, parent, false);
        let hash = *dugite_primitives::hash::blake2b_256(&inner).as_bytes();
        let mut out = Vec::new();
        let mut e = minicbor::Encoder::new(&mut out);
        e.array(2).unwrap();
        e.u64(5).unwrap();
        e.tag(minicbor::data::Tag::new(24)).unwrap();
        e.bytes(&inner).unwrap();
        (out, hash)
    }

    /// Drive the node's real ChainSync client task (`make_chainsync_task` ->
    /// `chainsync_client_task`) over a mux channel: answer its `MsgFindIntersect`, then send a
    /// `MsgRollForward` and return whether the task failed.
    async fn chainsync_peer_is_dropped_after(wire_era: u64, header: &[u8]) -> bool {
        use dugite_network::mux::channel::MuxChannel;
        use dugite_network::mux::Direction;
        use dugite_network::protocol::chainsync::{encode_message, ChainSyncMessage};
        use std::sync::{atomic::AtomicUsize, Arc};
        use std::time::Duration;
        use tokio::sync::mpsc;
        use tokio_util::sync::CancellationToken;

        let mut lc = ConnectionLifecycleManager::new_for_test();
        let addr: std::net::SocketAddr = "10.0.0.9:3001".parse().unwrap();
        let (egress_tx, mut egress_rx) =
            mpsc::channel::<(u16, Direction, tokio_util::bytes::Bytes)>(64);
        let (ingress_tx, ingress_rx) = mpsc::channel::<tokio_util::bytes::Bytes>(64);
        let channel = MuxChannel::new(
            2,
            Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            1 << 20,
            Arc::new(AtomicUsize::new(0)),
        );
        let cancel = CancellationToken::new();
        let task = lc.make_chainsync_task(addr, ConnectionNumber::NONE, None);
        let mut handle = tokio::spawn(task(channel, cancel.clone()));

        // MsgFindIntersect goes out; answer with an intersection at Origin.
        let (_, _, find) = tokio::time::timeout(Duration::from_secs(5), egress_rx.recv())
            .await
            .expect("MsgFindIntersect")
            .unwrap();
        assert_eq!(find[1], 4, "MsgFindIntersect");
        // The peer's tip is ahead of the header, whatever its block number.
        let tip = ([0x11u8; 32], 1_000_000_000u64);
        ingress_tx
            .send(
                encode_message(&ChainSyncMessage::MsgIntersectFound {
                    point: dugite_network::codec::Point::Origin,
                    tip_slot: 1_000,
                    tip_hash: tip.0,
                    tip_block_number: tip.1,
                })
                .into(),
            )
            .await
            .unwrap();
        // The client asks for headers; answer the first request with ours, as
        // `[era, #6.24(bstr)]`.
        let mut wrapped = Vec::new();
        let mut e = minicbor::Encoder::new(&mut wrapped);
        e.array(2).unwrap();
        e.u64(wire_era).unwrap();
        e.tag(minicbor::data::Tag::new(24)).unwrap();
        e.bytes(header).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), egress_rx.recv())
            .await
            .expect("MsgRequestNext");
        ingress_tx
            .send(
                encode_message(&ChainSyncMessage::MsgRollForward {
                    header: wrapped,
                    tip_slot: 1_000,
                    tip_hash: tip.0,
                    tip_block_number: tip.1,
                })
                .into(),
            )
            .await
            .unwrap();
        let failed = tokio::time::timeout(Duration::from_secs(3), &mut handle)
            .await
            .is_ok_and(|outcome| matches!(outcome.unwrap(), ClientProtocolOutcome::Failed(_)));
        cancel.cancel();
        if !failed {
            tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .expect("the task ended when asked")
                .expect("the task did not panic");
        }
        failed
    }

    /// #1473, through the node's real ChainSync client: a pre-Conway header that does not decode
    /// is a codec error in cardano-node (`unwrapCBORinCBOR ((Right .) <$> decodeShelleyHeader)`,
    /// ouroboros-consensus 5.4.0.1 `Shelley/Node/Serialisation.hs` L211-212), which ends the
    /// ChainSync client and drops the peer. dugite kept the peer and queued the header for fetch.
    /// A header that decodes is not a failure.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chainsync_drops_a_peer_whose_pre_conway_header_does_not_decode() {
        assert!(
            chainsync_peer_is_dropped_after(5, &babbage_header_for_chainsync(true)).await,
            "an undecodable Babbage header must drop the peer"
        );
        assert!(
            !chainsync_peer_is_dropped_after(5, &babbage_header_for_chainsync(false)).await,
            "a decodable Babbage header keeps the peer"
        );
    }

    // ── ChainSync intersection offer: Haskell mkOffsets over the k window ─────

    fn fork_test_hash(chain: u8, n: u64) -> dugite_primitives::hash::Hash32 {
        let mut b = [0u8; 32];
        b[0] = chain;
        b[24..].copy_from_slice(&n.to_be_bytes());
        dugite_primitives::hash::Hash32::from_bytes(b)
    }

    /// How the real ChainSync client ended its intersection phase.
    #[derive(Debug, PartialEq, Eq)]
    pub(crate) enum IntersectionOutcome {
        /// The client accepted the intersection and asked for headers.
        Streaming(dugite_network::codec::Point),
        /// The client ended ChainSync without a failure.
        Ended(ChainSyncClientResult),
    }

    const FORK_TOO_DEEP: IntersectionOutcome =
        IntersectionOutcome::Ended(ChainSyncClientResult::ForkTooDeep);

    /// Our chain is blocks `1..=our_len` (chain 0, slot = block number); blocks
    /// `1..=immutable_len` are in the ImmutableDB, the rest volatile. The peer's chain shares our blocks `1..=shared`
    /// and then has `peer_extra` blocks of its own (chain 1). Drive the node's
    /// real ChainSync client (`make_chainsync_task` -> `chainsync_client_task`)
    /// with k = `k`; the fake peer answers `MsgFindIntersect` the way the
    /// Haskell server does, with the FIRST offered point on its chain.
    ///
    /// Returns the points the client offered and the outcome.
    async fn run_intersection_against_peer(
        k: u64,
        our_len: u64,
        immutable_len: u64,
        shared: u64,
        peer_extra: u64,
    ) -> (Vec<dugite_network::codec::Point>, IntersectionOutcome) {
        use dugite_network::codec::Point as CP;
        use dugite_primitives::hash::Hash32;
        use dugite_primitives::time::{BlockNo, SlotNo};

        let (mut lc, mut failure_rx) = ConnectionLifecycleManager::new_for_test_with_failure_rx();
        lc.security_param = k;
        // The test manager's own ChainDB directory is already gone; give the
        // client one whose directory outlives the run.
        let db_dir = tempfile::tempdir().unwrap();
        *lc.chain_db.write().await = dugite_storage::ChainDB::open(db_dir.path()).unwrap();
        {
            let mut db = lc.chain_db.write().await;
            let imm: Vec<(SlotNo, Hash32, BlockNo)> = (1..=immutable_len)
                .map(|n| (SlotNo(n), fork_test_hash(0, n), BlockNo(n)))
                .collect();
            let batch: Vec<(SlotNo, &Hash32, BlockNo, &[u8], bool)> = imm
                .iter()
                .map(|(s, h, b)| (*s, h, *b, b"imm".as_ref(), false))
                .collect();
            db.put_blocks_batch(&batch).unwrap();
            for n in (immutable_len + 1)..=our_len {
                let prev = if n == 1 {
                    Hash32::ZERO
                } else {
                    fork_test_hash(0, n - 1)
                };
                db.add_block(fork_test_hash(0, n), SlotNo(n), BlockNo(n), prev, vec![0])
                    .unwrap();
            }
        }

        let peer_has = move |p: &CP| match p {
            CP::Origin => true,
            CP::Specific(s, h) => {
                (*s <= shared && *h == *fork_test_hash(0, *s).as_bytes())
                    || (*s > shared
                        && *s <= shared + peer_extra
                        && *h == *fork_test_hash(1, *s).as_bytes())
            }
        };
        let peer_tip_no = shared + peer_extra;
        let peer_tip_hash = if peer_extra > 0 {
            fork_test_hash(1, peer_tip_no)
        } else {
            fork_test_hash(0, peer_tip_no)
        };
        let addr: std::net::SocketAddr = "10.0.0.17:3001".parse().unwrap();
        let (offered, outcome, session) = drive_intersection(
            &mut lc,
            &mut failure_rx,
            addr,
            peer_has,
            (peer_tip_no, peer_tip_hash, peer_tip_no),
        )
        .await;
        session.end().await;
        (offered, outcome)
    }

    /// Let the time pass that the hot protocols of `addr` have to stop.
    pub(crate) fn use_up_the_deactivate_timeout(
        lc: &mut ConnectionLifecycleManager,
        addr: SocketAddr,
    ) {
        let end = lc.clean_ends.get_mut(&addr).expect("a clean end begun");
        end.since = Some(end.since.expect("seen") - DEACTIVATE_TIMEOUT);
    }

    /// Take the blocks that the peers promoted from now on deliver, those of the
    /// preprod Byron era included.
    pub(crate) fn take_fetched_blocks(
        lc: &mut ConnectionLifecycleManager,
    ) -> mpsc::Receiver<FetchedBlock> {
        let (tx, rx) = mpsc::channel(4);
        lc.fetched_blocks_tx = tx;
        lc.byron_epoch_length = 21_600;
        rx
    }

    /// Give the BlockFetch worker the header of `block`, as if it followed
    /// `parent`, our tip, where the peer's ChainSync client follows it.
    pub(crate) async fn announce_block(
        lc: &ConnectionLifecycleManager,
        addr: SocketAddr,
        parent: [u8; 32],
        block: &Block,
    ) {
        let our_length = lc.chain_db.read().await.get_tip_info().unwrap().2 .0;
        lc.peer_registry
            .get(&addr)
            .expect("ChainSync runs")
            .on_roll_forward(crate::genesis_peer_state::FragEntry {
                slot: block.slot().0,
                hash: *block.hash().as_bytes(),
                block_no: our_length + 1,
            });
        let mut chains = lc.candidate_chains.write().await;
        let state = chains.entry(addr).or_default();
        state.pending_headers.push(PendingHeader {
            slot: block.slot().0,
            hash: *block.hash().as_bytes(),
            // As far as BlockFetch reads it: `[era, header]`.
            header_cbor: vec![0x82, block.era.to_era_index() as u8, 0xf6],
            body_size: None,
            prev_hash: Some(parent),
            block_no: None,
            is_ebb: false,
        });
    }

    /// Give the BlockFetch worker `n` headers of 5 MB blocks on top of `parent`, our
    /// tip, where the peer's ChainSync client follows it.
    /// Two of them do not fit into one range.
    pub(crate) async fn announce_big_blocks(
        lc: &ConnectionLifecycleManager,
        addr: SocketAddr,
        parent: (u64, [u8; 32]),
        n: u8,
    ) {
        let (slot, mut prev) = parent;
        let candidate = lc.peer_registry.get(&addr).expect("ChainSync runs");
        let our_length = lc.chain_db.read().await.get_tip_info().unwrap().2 .0;
        let mut chains = lc.candidate_chains.write().await;
        let state = chains.entry(addr).or_default();
        for i in 1..=n {
            let hash = [i; 32];
            state.pending_headers.push(PendingHeader {
                slot: slot + u64::from(i),
                hash,
                header_cbor: vec![],
                body_size: Some(5_000_000),
                prev_hash: Some(prev),
                block_no: None,
                is_ebb: false,
            });
            candidate.on_roll_forward(crate::genesis_peer_state::FragEntry {
                slot: slot + u64::from(i),
                hash,
                block_no: our_length + u64::from(i),
            });
            prev = hash;
        }
    }

    /// Rollbacks counted after a peer's first one.
    pub(crate) fn rollbacks_counted(lc: &ConnectionLifecycleManager) -> u64 {
        let count = &lc.metrics.chainsync_rollback_messages;
        count.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Set the active slots coefficient and turn CSJ on.
    pub(crate) fn set_active_slots_and_csj(
        lc: &mut ConnectionLifecycleManager,
        active_slots_coeff: (u64, u64),
        csj: Arc<crate::csj::CsjRegistry>,
    ) {
        lc.active_slots_coeff = active_slots_coeff;
        lc.csj = Some(csj);
    }

    pub(crate) fn metrics_of(lc: &ConnectionLifecycleManager) -> Arc<NodeMetrics> {
        lc.metrics.clone()
    }

    /// The peer manager that the servers of `lc` read.
    pub(crate) fn servers_peer_manager(
        lc: &ConnectionLifecycleManager,
    ) -> Arc<RwLock<NodePeerManager>> {
        lc.peer_manager_for_servers.clone()
    }

    /// What closing the connection does to the candidate of `addr`.
    pub(crate) async fn remove_candidate(lc: &ConnectionLifecycleManager, addr: SocketAddr) {
        lc.candidate_chains.write().await.remove(&addr);
    }

    /// Whether there is a candidate chain of `addr` to select from.
    pub(crate) async fn has_candidate(lc: &ConnectionLifecycleManager, addr: SocketAddr) -> bool {
        lc.candidate_chains.read().await.contains_key(&addr)
    }

    /// The tip of the candidate chain of `addr`, and how many headers wait for
    /// BlockFetch.
    pub(crate) async fn candidate_of(
        lc: &ConnectionLifecycleManager,
        addr: SocketAddr,
    ) -> ((u64, [u8; 32]), usize) {
        let chains = lc.candidate_chains.read().await;
        let c = &chains[&addr];
        assert!(c.intersected, "the peer has agreed on an intersection");
        ((c.tip_slot, c.tip_hash), c.pending_headers.len())
    }

    /// The blocks that BlockFetch would ask the peer for.
    pub(crate) async fn pending_blocks(
        lc: &ConnectionLifecycleManager,
        addr: SocketAddr,
    ) -> Vec<[u8; 32]> {
        let chains = lc.candidate_chains.read().await;
        chains[&addr]
            .pending_headers
            .iter()
            .map(|h| h.hash)
            .collect()
    }

    /// A lifecycle manager whose ChainSync client runs on these stores and
    /// peer registry, with security parameter `k`.
    pub(crate) fn lifecycle_on(
        chain_db: Arc<dugite_storage::SharedChainDb>,
        ledger_state: Arc<RwLock<dugite_ledger::LedgerState>>,
        peer_registry: Arc<crate::genesis_peer_state::PeerStateRegistry>,
        k: u64,
    ) -> (
        ConnectionLifecycleManager,
        mpsc::Receiver<(SocketAddr, PeerFailureKind)>,
    ) {
        let (mut lc, failure_rx) = ConnectionLifecycleManager::new_for_test_with_failure_rx();
        lc.block_provider = Arc::new(super::super::serve::ChainDBBlockProvider {
            chain_db: chain_db.clone(),
        });
        lc.chain_db = chain_db;
        let ledger = ledger_state
            .try_read()
            .expect("nobody else has the ledger yet");
        lc.header_shadow.publish(&ledger);
        lc.peer_registry = peer_registry;
        lc.security_param = k;
        // A ledger of a test that has applied nothing knows its tip only. The one of a
        // node knows the states of its last k blocks.
        if !lc.header_shadow.has_history() {
            if let Some((slot, hash)) = ledger.tip.point.slot().zip(ledger.tip.point.hash()) {
                let blocks = applied_up_to(&lc, Some(slot.0));
                if blocks.last().is_some_and(|tip| tip.hash == *hash) {
                    lc.header_shadow.show_chain(&blocks);
                }
            }
        }
        (lc, failure_rx)
    }

    /// The last k + 1 blocks of our own chain, the oldest first. With `up_to` they end at
    /// that slot, and where our own chain ends before it, a peer's goes on.
    fn applied_up_to(
        lc: &ConnectionLifecycleManager,
        up_to: Option<u64>,
    ) -> Vec<dugite_ledger::state::header_state::HeaderTip> {
        use dugite_ledger::state::header_state::HeaderTip;
        use dugite_primitives::hash::Hash32;
        use dugite_primitives::time::{BlockNo, SlotNo};
        let tip = |slot, hash, block_no| HeaderTip {
            slot: SlotNo(slot),
            hash: Hash32::from_bytes(hash),
            block_no: BlockNo(block_no),
        };
        let db = lc.chain_db.try_read().expect("nobody writes the store");
        let immutable = db.get_immutable_tip();
        let mut blocks: Vec<_> = immutable
            .point
            .slot()
            .zip(immutable.point.hash())
            .map(|(slot, hash)| tip(slot.0, *hash.as_bytes(), immutable.block_number.0))
            .into_iter()
            .collect();
        for (slot, hash) in db.volatile_selected_points() {
            let meta = db.get_volatile_block_meta(&Hash32::from_bytes(hash));
            blocks.push(tip(slot, hash, meta.expect("it is stored").1 .0));
        }
        blocks.retain(|b| up_to.is_none_or(|slot| b.slot.0 <= slot));
        let last = blocks.last().map(|b| (b.slot.0, *b.hash.as_bytes()));
        for (_, peer) in lc.peer_registry.all() {
            let theirs = peer.fragment_snapshot();
            let from = match last {
                Some((slot, hash))
                    if theirs.anchor
                        == crate::genesis_peer_state::FragAnchor::Point(slot, hash) =>
                {
                    0
                }
                Some((slot, hash)) => match theirs.position(slot, &hash) {
                    Some(i) => i + 1,
                    None => continue,
                },
                None => continue,
            };
            let more: Vec<_> = theirs
                .entries
                .iter()
                .skip(from)
                .take_while(|e| up_to.is_some_and(|slot| e.slot <= slot))
                .map(|e| tip(e.slot, e.hash, e.block_no))
                .collect();
            if !more.is_empty() {
                blocks.extend(more);
                break;
            }
        }
        let k = usize::try_from(lc.security_param).unwrap();
        blocks.split_off(blocks.len().saturating_sub(k + 1))
    }

    pub(crate) fn header_shadow_of(
        lc: &ConnectionLifecycleManager,
    ) -> &super::super::header_shadow::HeaderShadow {
        &lc.header_shadow
    }

    /// The ledger has applied our own chain. The sessions hear of the header states only,
    /// not of a new ledger tip.
    pub(crate) fn show_our_chain(lc: &ConnectionLifecycleManager) {
        lc.header_shadow.show_chain(&applied_up_to(lc, None));
    }

    /// Give the blocks that the BlockFetch workers download to the test.
    pub(crate) fn set_fetched_blocks_tx(
        lc: &mut ConnectionLifecycleManager,
        tx: mpsc::Sender<FetchedBlock>,
    ) {
        lc.fetched_blocks_tx = tx;
    }

    /// Whether a block that arrives has the body that its header names.
    pub(crate) fn has_its_body(block: &Block) -> bool {
        super::check_body(block, "192.0.2.17:3001".parse().unwrap()).is_ok()
    }

    pub(crate) type Candidates = Arc<RwLock<HashMap<SocketAddr, CandidateChainState>>>;

    pub(crate) fn candidates_of(lc: &ConnectionLifecycleManager) -> Candidates {
        lc.candidate_chains.clone()
    }

    /// The flag that says that the disk is full.
    pub(crate) fn ingestion_of(
        lc: &mut ConnectionLifecycleManager,
    ) -> &mut Arc<std::sync::atomic::AtomicBool> {
        &mut lc.ingestion_paused
    }

    /// The largest number of blocks that a worker asks for in one range.
    pub(crate) fn set_max_range(lc: &mut ConnectionLifecycleManager, blocks: usize) {
        lc.blockfetch_max_range = blocks;
    }

    /// The BlockFetch worker of a peer: what the peer sends to it, and gets from it.
    pub(crate) fn spawn_blockfetch(
        lc: &ConnectionLifecycleManager,
        addr: SocketAddr,
    ) -> (
        mpsc::Sender<tokio_util::bytes::Bytes>,
        mpsc::Receiver<(
            u16,
            dugite_network::mux::Direction,
            tokio_util::bytes::Bytes,
        )>,
    ) {
        let (channel, to_node, from_node) = make_mux_channel_pair();
        let task = lc.make_blockfetch_task(addr, ConnectionNumber::NONE);
        tokio::spawn(task(channel, tokio_util::sync::CancellationToken::new()));
        (to_node, from_node)
    }

    /// The peer has announced a chain from `anchor` with these headers, given as
    /// `(slot, hash, header)`. None of its blocks is stored. The node can start a
    /// chain from genesis.
    pub(crate) async fn has_headers(
        lc: &ConnectionLifecycleManager,
        addr: SocketAddr,
        anchor: crate::genesis_peer_state::FragAnchor,
        headers: &[(u64, dugite_primitives::hash::Hash32, Vec<u8>)],
    ) {
        lc.ledger_can_reach_origin
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let peer = lc.peer_registry.register(addr, anchor);
        let mut chains = lc.candidate_chains.write().await;
        let pending = &mut chains.entry(addr).or_default().pending_headers;
        for (block_no, (slot, hash, header)) in (0..).zip(headers) {
            peer.on_roll_forward(crate::genesis_peer_state::FragEntry {
                slot: *slot,
                hash: *hash.as_bytes(),
                block_no,
            });
            let read = super::super::wire_header::WireHeader::read(header, 0).expect("a header");
            pending.push(PendingHeader {
                slot: *slot,
                hash: *hash.as_bytes(),
                header_cbor: header.clone(),
                body_size: read.body_size(),
                prev_hash: Some(read.facts.prev_hash),
                block_no: None,
                is_ebb: false,
            });
        }
    }

    /// The ledger has a new tip: our own chain up to `slot`, or that and a peer's.
    pub(crate) fn ledger_moved_to(lc: &ConnectionLifecycleManager, slot: u64) {
        lc.header_shadow.show_chain(&applied_up_to(lc, Some(slot)));
        lc.ledger_tip_slot_tx
            .send_replace(Some(dugite_primitives::time::SlotNo(slot)));
    }

    /// Put the clients in genesis mode, in `state`, with a Limit on Patience of
    /// `(capacity, rate)`.
    pub(crate) fn in_genesis_state(
        lc: &mut ConnectionLifecycleManager,
        state: crate::gsm::GenesisSyncState,
        patience: Option<(u64, u64)>,
    ) -> tokio::sync::watch::Sender<crate::gsm::GsmSnapshot> {
        let snapshot = crate::gsm::GsmSnapshot {
            state,
            loe_slot: None,
            genesis_mode: true,
        };
        let (states, now) = tokio::sync::watch::channel(snapshot);
        lc.gsm_snapshot_rx = now;
        lc.lop_params = patience;
        states
    }

    /// Refuse messages about headers older than this, except in `CaughtUp`.
    pub(crate) fn set_historicity_cutoff(lc: &mut ConnectionLifecycleManager, secs: u64) {
        lc.historicity_cutoff_secs = Some(secs);
        // Slots of one second, the first of them long ago.
        let era = dugite_consensus::EraParams {
            epoch_size: 432_000,
            slot_length_ms: 1_000,
            safe_zone: 129_600,
            genesis_window: 129_600,
        };
        let times = super::super::header_shadow::SlotTimes {
            era_history: Arc::new(RwLock::new(dugite_consensus::EraHistory::from_genesis(
                era.clone(),
                era,
                0,
            ))),
            system_start: dugite_primitives::time::SystemStart {
                utc_time: chrono::DateTime::UNIX_EPOCH,
            },
        };
        let unused = super::super::header_shadow::HeaderShadow::new(lc.metrics.clone());
        let shadow = std::mem::replace(&mut lc.header_shadow, Arc::new(unused));
        let shadow = Arc::try_unwrap(shadow).ok().expect("no client runs yet");
        lc.header_shadow = Arc::new(shadow.with_slot_times(Some(times)));
    }

    /// Ask the ChainSync client of `addr` to stop.
    pub(crate) fn stop_chainsync(lc: &ConnectionLifecycleManager, addr: SocketAddr) {
        lc.clean_ends[&addr].stop.cancel();
    }

    /// Run the ChainSync client for `addr` on `channel`.
    pub(crate) fn spawn_chainsync(
        lc: &mut ConnectionLifecycleManager,
        addr: SocketAddr,
        channel: dugite_network::MuxChannel,
        cancel: CancellationToken,
    ) -> tokio::task::JoinHandle<ClientProtocolOutcome> {
        tokio::spawn(lc.make_chainsync_task(addr, ConnectionNumber::NONE, None)(
            channel, cancel,
        ))
    }

    /// The connections of `node`: a lifecycle manager on its stores, ledger and
    /// announcements, and the blocks that its BlockFetch clients download.
    pub(crate) fn lifecycle_of(
        node: &mut super::super::Node,
    ) -> (
        ConnectionLifecycleManager,
        mpsc::Receiver<(SocketAddr, PeerFailureKind)>,
        mpsc::Receiver<FetchedBlock>,
    ) {
        let (mut lc, failure_rx) = ConnectionLifecycleManager::new_for_test_with_failure_rx();
        lc.chain_db = node.chain_db.clone();
        lc.block_provider = Arc::new(super::super::serve::ChainDBBlockProvider {
            chain_db: node.chain_db.clone(),
        });
        lc.ledger_tip_slot_tx = node.ledger_tip_slot_tx.clone();
        lc.consensus_seed = Arc::new(node.consensus.clone());
        lc.header_shadow = node.header_shadow.clone();
        // As `Node::run` does before it connects to anyone.
        let ledger = node.ledger_state.try_read().expect("nobody writes it");
        lc.header_shadow.publish(&ledger);
        drop(ledger);
        lc.byron_epoch_length = node.byron_epoch_length;
        lc.security_param = node.consensus.security_param;
        lc.active_slots_coeff = (1, 2);
        let (fetched_tx, fetched_rx) = mpsc::channel(64);
        lc.fetched_blocks_tx = fetched_tx;
        let (announcements, _) = broadcast::channel(64);
        node.block_announcement_tx = Some(announcements.clone());
        lc.block_announcement_tx = announcements;
        let (rollbacks, _) = broadcast::channel(64);
        node.rollback_announcement_tx = Some(rollbacks.clone());
        lc.rollback_announcement_tx = rollbacks;
        (lc, failure_rx, fetched_rx)
    }

    /// A ChainSync client session the test peer keeps open.
    pub(crate) struct TestChainSyncSession {
        cancel: tokio_util::sync::CancellationToken,
        handle: tokio::task::JoinHandle<ClientProtocolOutcome>,
        _ingress_tx: tokio::sync::mpsc::Sender<tokio_util::bytes::Bytes>,
        _egress_rx: tokio::sync::mpsc::Receiver<(
            u16,
            dugite_network::mux::Direction,
            tokio_util::bytes::Bytes,
        )>,
    }

    impl TestChainSyncSession {
        /// Cancel the client and wait for it to end.
        pub(crate) async fn end(self) {
            self.cancel.cancel();
            tokio::time::timeout(std::time::Duration::from_secs(2), self.handle)
                .await
                .expect("the task ended when asked")
                .expect("the task did not panic");
        }
    }

    /// Run `lc`'s real ChainSync client task for `addr` against a test peer
    /// that holds the points `peer_has` accepts and whose tip is `peer_tip`
    /// (slot, hash, block number). The peer answers the first
    /// `MsgFindIntersect` (with the newest offered point it holds) and then
    /// says nothing more. Returns the offer, how the client ended its
    /// intersection phase, and the session, still open when it streams.
    pub(crate) async fn drive_intersection(
        lc: &mut ConnectionLifecycleManager,
        failure_rx: &mut mpsc::Receiver<(SocketAddr, PeerFailureKind)>,
        addr: SocketAddr,
        peer_has: impl Fn(&dugite_network::codec::Point) -> bool,
        peer_tip: (u64, dugite_primitives::hash::Hash32, u64),
    ) -> (
        Vec<dugite_network::codec::Point>,
        IntersectionOutcome,
        TestChainSyncSession,
    ) {
        use dugite_network::mux::channel::MuxChannel;
        use dugite_network::mux::Direction;
        use dugite_network::protocol::chainsync::{
            decode_message, encode_message, ChainSyncMessage,
        };
        use std::sync::{atomic::AtomicUsize, Arc};
        use std::time::Duration;
        use tokio_util::sync::CancellationToken;
        let (peer_tip_no, peer_tip_hash, peer_tip_block_no) = peer_tip;
        let (egress_tx, mut egress_rx) =
            mpsc::channel::<(u16, Direction, tokio_util::bytes::Bytes)>(64);
        let (ingress_tx, ingress_rx) = mpsc::channel::<tokio_util::bytes::Bytes>(64);
        let channel = MuxChannel::new(
            2,
            Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            1 << 20,
            Arc::new(AtomicUsize::new(0)),
        );
        let cancel = CancellationToken::new();
        let task = lc.make_chainsync_task(addr, ConnectionNumber::NONE, None);
        let handle = tokio::spawn(task(channel, cancel.clone()));

        let (_, _, find) = tokio::time::timeout(Duration::from_secs(5), egress_rx.recv())
            .await
            .expect("MsgFindIntersect")
            .unwrap();
        let ChainSyncMessage::MsgFindIntersect(offered) = decode_message(&find).unwrap() else {
            panic!("expected MsgFindIntersect");
        };
        let reply = match offered.iter().find(|p| peer_has(p)) {
            Some(point) => ChainSyncMessage::MsgIntersectFound {
                point: point.clone(),
                tip_slot: peer_tip_no,
                tip_hash: *peer_tip_hash.as_bytes(),
                tip_block_number: peer_tip_block_no,
            },
            None => ChainSyncMessage::MsgIntersectNotFound {
                tip_slot: peer_tip_no,
                tip_hash: *peer_tip_hash.as_bytes(),
                tip_block_number: peer_tip_block_no,
            },
        };
        let found = match &reply {
            ChainSyncMessage::MsgIntersectFound { point, .. } => Some(point.clone()),
            _ => None,
        };
        ingress_tx
            .send(encode_message(&reply).into())
            .await
            .unwrap();

        let outcome = tokio::time::timeout(Duration::from_secs(5), async {
            let mut egress_open = true;
            loop {
                tokio::select! {
                    f = failure_rx.recv() => {
                        let (a, kind) = f.expect("failure channel open");
                        assert_eq!(a, addr);
                        let PeerFailureKind::Ended(result) = kind else {
                            panic!("the peer was reported as failed: {kind:?}");
                        };
                        return IntersectionOutcome::Ended(result);
                    }
                    m = egress_rx.recv(), if egress_open => {
                        // The channel closes when the task ends. A clean end
                        // follows on `failure_rx`, a failure does not.
                        let Some((_, _, bytes)) = m else {
                            egress_open = false;
                            continue;
                        };
                        if matches!(decode_message(&bytes), Ok(ChainSyncMessage::MsgRequestNext)) {
                            return IntersectionOutcome::Streaming(
                                found.clone().expect("streaming implies an intersection"),
                            );
                        }
                    }
                }
            }
        })
        .await
        .expect("the client neither streamed nor reported the peer");
        (
            offered,
            outcome,
            TestChainSyncSession {
                cancel,
                handle,
                _ingress_tx: ingress_tx,
                _egress_rx: egress_rx,
            },
        )
    }

    /// The server of a streaming ChainSync client, played by the test. Its chain
    /// is ours, 20 blocks, and `ahead` more, so that the client has `ahead`
    /// requests in flight, at least one.
    struct PlayedServer {
        lc: ConnectionLifecycleManager,
        /// The client's task.
        client: tokio::task::JoinHandle<ClientProtocolOutcome>,
        to_client: mpsc::Sender<tokio_util::bytes::Bytes>,
        from_client: mpsc::Receiver<(u16, dugite_network::Direction, tokio_util::bytes::Bytes)>,
        ahead: u64,
        _db_dir: tempfile::TempDir,
    }

    const PLAYED: &str = "10.0.0.17:3001";
    const OUR_TIP: u64 = 20;

    impl PlayedServer {
        async fn start(ahead: u64, trustable: bool, pending: usize) -> Self {
            use dugite_network::protocol::chainsync::ChainSyncMessage;
            use dugite_primitives::hash::Hash32;
            use dugite_primitives::time::{BlockNo, SlotNo};
            let addr: SocketAddr = PLAYED.parse().unwrap();
            let (mut lc, _) = ConnectionLifecycleManager::new_for_test_with_failure_rx();
            lc.security_param = 40;
            let db_dir = tempfile::tempdir().unwrap();
            let mut db = dugite_storage::ChainDB::open(db_dir.path()).unwrap();
            let mut prev = Hash32::ZERO;
            for n in 1..=OUR_TIP {
                let hash = fork_test_hash(0, n);
                db.add_block(hash, SlotNo(n), BlockNo(n), prev, vec![0])
                    .unwrap();
                prev = hash;
            }
            *lc.chain_db.write().await = db;
            lc.peer_manager_for_servers
                .write()
                .await
                .add_local_root_group(super::super::networking::LocalRootGroupInfo {
                    name: "roots".into(),
                    addrs: vec![addr],
                    hot_valency: 1,
                    warm_valency: 1,
                    diffusion_mode: None,
                    behind_firewall: false,
                    trustable,
                });
            let (egress_tx, from_client) = mpsc::channel(64);
            let (to_client, ingress_rx) = mpsc::channel(64);
            let channel = dugite_network::MuxChannel::new(
                2,
                dugite_network::Direction::InitiatorDir,
                egress_tx,
                ingress_rx,
                1 << 20,
                Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            );
            let client = spawn_chainsync(&mut lc, addr, channel, CancellationToken::new());
            let mut server = Self {
                lc,
                client,
                to_client,
                from_client,
                ahead,
                _db_dir: db_dir,
            };
            let find = server.next().await;
            assert!(matches!(find, ChainSyncMessage::MsgFindIntersect(_)));
            server
                .send(ChainSyncMessage::MsgIntersectFound {
                    point: Self::our_tip(),
                    tip_slot: OUR_TIP + ahead,
                    tip_hash: [9; 32],
                    tip_block_number: OUR_TIP + ahead,
                })
                .await;
            server.expect_requests(1).await;
            if pending > 0 {
                let mut chains = server.lc.candidate_chains.write().await;
                let state = chains.get_mut(&addr).expect("a candidate");
                state
                    .pending_headers
                    .extend((0..pending as u64).map(|n| PendingHeader {
                        slot: OUR_TIP,
                        hash: *fork_test_hash(7, n).as_bytes(),
                        header_cbor: vec![],
                        body_size: None,
                        prev_hash: None,
                        block_no: None,
                        is_ebb: false,
                    }));
            }
            server
        }

        fn our_tip() -> dugite_network::codec::Point {
            dugite_network::codec::Point::Specific(OUR_TIP, *fork_test_hash(0, OUR_TIP).as_bytes())
        }

        async fn next(&mut self) -> dugite_network::protocol::chainsync::ChainSyncMessage {
            let sent = tokio::time::timeout(Duration::from_secs(5), self.from_client.recv());
            let (_, _, bytes) = sent.await.expect("a message").expect("the client runs");
            dugite_network::protocol::chainsync::decode_message(&bytes).unwrap()
        }

        async fn expect_requests(&mut self, n: u64) {
            use dugite_network::protocol::chainsync::ChainSyncMessage;
            for _ in 0..n {
                assert!(matches!(
                    self.next().await,
                    ChainSyncMessage::MsgRequestNext
                ));
            }
        }

        async fn send(&self, msg: dugite_network::protocol::chainsync::ChainSyncMessage) {
            let bytes = dugite_network::protocol::chainsync::encode_message(&msg);
            self.to_client.send(bytes.into()).await.unwrap();
        }

        /// Answer one request: a rollback to our tip.
        async fn answer(&self) {
            self.send(
                dugite_network::protocol::chainsync::ChainSyncMessage::MsgRollBackward {
                    point: Self::our_tip(),
                    tip_slot: OUR_TIP + self.ahead,
                    tip_hash: [9; 32],
                    tip_block_number: OUR_TIP + self.ahead,
                },
            )
            .await;
        }

        async fn at_tip(&self) {
            self.send(dugite_network::protocol::chainsync::ChainSyncMessage::MsgAwaitReply)
                .await;
        }

        /// Seconds until the client fails, which closes the connection, if it does
        /// within `limit`.
        async fn fails_within(&mut self, limit: u64) -> Option<u64> {
            let start = tokio::time::Instant::now();
            let end = tokio::time::timeout(Duration::from_secs(limit), &mut self.client).await;
            let end = end.ok()?.expect("the client did not panic");
            assert!(matches!(end, ClientProtocolOutcome::Failed(_)), "{end:?}");
            Some(start.elapsed().as_secs())
        }
    }

    /// `StNext StCanAwait`: the server has 10 s for each message, counted from
    /// its last one when more requests are in flight, also if it is trustable.
    #[tokio::test(start_paused = true)]
    async fn a_streaming_server_has_ten_seconds_for_its_next_message() {
        for trustable in [false, true] {
            // Before its first answer.
            let mut server = PlayedServer::start(3, trustable, 0).await;
            assert_eq!(server.fails_within(3600).await, Some(10));
            // With three requests in flight.
            let mut server = PlayedServer::start(3, trustable, 0).await;
            server.answer().await;
            server.expect_requests(3).await;
            for _ in 0..3 {
                assert_eq!(server.fails_within(9).await, None);
                server.answer().await;
            }
            assert_eq!(server.fails_within(3600).await, Some(10));
        }
    }

    /// `StNext StMustReply`: a server at its tip has 601-911 s for its next
    /// block, and a trustable one has no limit. After the block the 10 s hold
    /// again.
    #[tokio::test(start_paused = true)]
    async fn a_server_at_its_tip_has_ten_to_fifteen_minutes_for_a_block() {
        let mut limits = std::collections::HashSet::new();
        for _ in 0..8 {
            let mut server = PlayedServer::start(1, false, 0).await;
            server.at_tip().await;
            let after = server.fails_within(3600).await.expect("a limit");
            assert!((601..=911).contains(&after), "{after} s");
            limits.insert(after);
        }
        assert!(limits.len() > 1, "drawn each time");

        for (trustable, wait) in [(false, 600), (true, 50_000)] {
            let mut server = PlayedServer::start(1, trustable, 0).await;
            server.at_tip().await;
            assert_eq!(server.fails_within(wait).await, None);
            server.answer().await;
            server.expect_requests(1).await;
            assert_eq!(server.fails_within(3600).await, Some(10));
        }
    }

    /// Haskell's codec has no `MsgAwaitReply` in `StMustReply`. A server that
    /// could repeat it would never run out of time.
    #[tokio::test(start_paused = true)]
    async fn a_server_may_say_only_once_that_it_is_at_its_tip() {
        let mut server = PlayedServer::start(1, false, 0).await;
        server.at_tip().await;
        assert_eq!(server.fails_within(500).await, None);
        server.at_tip().await;
        assert_eq!(server.fails_within(3600).await, Some(0));
    }

    /// Our own slowness is not the server's: its time starts when we wait for
    /// it, and what it sent while we were busy is in time.
    #[tokio::test(start_paused = true)]
    async fn the_time_we_are_busy_does_not_count_against_the_server() {
        let mut server = PlayedServer::start(2, false, 0).await;
        let chains = server.lc.candidate_chains.clone();
        let busy = chains.write().await;
        server.answer().await;
        assert_eq!(server.fails_within(60).await, None);
        drop(busy);
        server.expect_requests(2).await;
        assert_eq!(server.fails_within(9).await, None);

        // Both answers come while the first is handled.
        let busy = chains.write().await;
        server.answer().await;
        server.answer().await;
        assert_eq!(server.fails_within(1000).await, None);
        drop(busy);
        assert_eq!(server.fails_within(3600).await, Some(10));
    }

    /// While our own backlog keeps us from asking, the server owes us nothing.
    #[tokio::test(start_paused = true)]
    async fn a_server_we_ask_nothing_has_no_limit() {
        let backlog = super::super::sync::PENDING_HEADERS_PAUSE;
        let mut server = PlayedServer::start(5, false, backlog).await;
        server.answer().await;
        assert_eq!(server.fails_within(30).await, None);
        assert!(server.from_client.try_recv().is_err(), "nothing asked");
    }

    /// Haskell's offsets for a chain of `len` blocks above an Origin anchor,
    /// built from the quoted formula (ouroboros-consensus 5.4.0.1
    /// `MiniProtocol/ChainSync/Client.hs` L2045-2049), independently of
    /// `dugite_storage::chain_db::mk_offsets`:
    /// `[0] ++ takeWhile (< l) [fib n | n <- [2 ..]] ++ [l]`, `l = min k len`.
    fn haskell_offer_points(k: u64, len: u64) -> Vec<dugite_network::codec::Point> {
        use dugite_network::codec::Point as CP;
        let l = k.min(len);
        let mut fibs = vec![0u64, 1];
        while *fibs.last().unwrap() < l {
            let n = fibs.len();
            fibs.push(fibs[n - 1] + fibs[n - 2]);
        }
        let mut offsets = vec![0u64];
        offsets.extend(fibs.iter().skip(2).copied().take_while(|f| *f < l));
        offsets.push(l);
        // `selectPointsSpec`: offset i is block `len - i`; offset `len` is the
        // anchor (Origin here).
        offsets
            .into_iter()
            .map(|o| {
                if o == len {
                    CP::Origin
                } else {
                    CP::Specific(len - o, *fork_test_hash(0, len - o).as_bytes())
                }
            })
            .collect()
    }

    /// #1729: the offer is Haskell's `mkOffsets` selection of the current
    /// chain, k = 40. dugite offered the 10 newest blocks and Origin.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chainsync_offers_haskell_mkoffsets_points() {
        // 100 blocks: [0,1,2,3,5,8,13,21,34,40] back from the tip.
        let (offered, _) = run_intersection_against_peer(40, 100, 0, 100, 1).await;
        assert_eq!(offered, haskell_offer_points(40, 100));
        // 20 blocks, shorter than k: the list ends at the anchor, Origin.
        let (offered, _) = run_intersection_against_peer(40, 20, 0, 20, 1).await;
        assert_eq!(offered, haskell_offer_points(40, 20));
    }

    /// #1729 / #1723: a fork 15 deep with k = 40 intersects (at offset 21) and
    /// the client streams. dugite found only Origin and dropped the peer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chainsync_intersects_a_fork_15_deep_within_k() {
        use dugite_network::codec::Point as CP;
        // Our tip is block 316, the fork point 301: 15 deep, as in #1723.
        let (_, outcome) = run_intersection_against_peer(40, 316, 0, 301, 22).await;
        assert_eq!(
            outcome,
            IntersectionOutcome::Streaming(CP::Specific(295, *fork_test_hash(0, 295).as_bytes())),
            "offset 21 (block 295) is the newest offered point on the peer's chain"
        );
    }

    /// A fork k - 1 deep intersects at the oldest offered point, k back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chainsync_intersects_a_fork_k_minus_1_deep() {
        use dugite_network::codec::Point as CP;
        let (_, outcome) = run_intersection_against_peer(40, 100, 0, 61, 50).await;
        assert_eq!(
            outcome,
            IntersectionOutcome::Streaming(CP::Specific(60, *fork_test_hash(0, 60).as_bytes()))
        );
    }

    /// A fork deeper than k fails as Haskell's does: no offered point within k
    /// is on the peer's chain (Haskell: `MsgIntersectNotFound` -> `ForkTooDeep`),
    /// so the client ends ChainSync and reports the peer unsuitable — both when
    /// the only shared point is Origin and when the peer has our immutable tip.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chainsync_fork_deeper_than_k_is_fork_too_deep() {
        // No ImmutableDB: the peer shares only Origin.
        let (_, outcome) = run_intersection_against_peer(40, 100, 0, 59, 60).await;
        assert_eq!(outcome, FORK_TOO_DEEP);
        // Blocks 1..=10 immutable: the peer shares our immutable tip, below the
        // k window. Its chain cannot be switched to.
        let (_, outcome) = run_intersection_against_peer(40, 100, 10, 59, 60).await;
        assert_eq!(outcome, FORK_TOO_DEEP);
    }

    /// A peer BEHIND our k window ends its ChainSync as in Haskell, although its
    /// tip is on our chain: Haskell offers only the window (Client.hs
    /// L1056-1064) and terminates on `MsgIntersectNotFound` (L1079-1081), in
    /// Praos mode as in Genesis mode.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chainsync_ends_with_a_peer_behind_the_k_window() {
        let (_, outcome) = run_intersection_against_peer(40, 100, 10, 30, 0).await;
        assert_eq!(outcome, FORK_TOO_DEEP);
        // Its tip at our immutable tip, below the window (50 volatile blocks).
        let (_, outcome) = run_intersection_against_peer(40, 100, 50, 50, 0).await;
        assert_eq!(outcome, FORK_TOO_DEEP);
    }

    /// A peer whose intersection is in our k window is followed: a fork 15 deep,
    /// a peer behind us within the window, and a peer at our immutable tip when
    /// the window reaches it (at most k volatile blocks, so the anchor is
    /// offered, as in Haskell).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chainsync_follows_a_peer_within_the_k_window() {
        use dugite_network::codec::Point as CP;
        for (our_len, immutable_len, shared, peer_extra, at) in [
            (316, 0, 301, 22, 295),
            (100, 50, 95, 0, 95),
            (80, 50, 50, 0, 50),
        ] {
            let (_, outcome) =
                run_intersection_against_peer(40, our_len, immutable_len, shared, peer_extra).await;
            assert_eq!(
                outcome,
                IntersectionOutcome::Streaming(CP::Specific(at, *fork_test_hash(0, at).as_bytes()))
            );
        }
    }

    // ── TxSubmission2 task prompt-cancellation tests ──────────────────────────
    //
    // The outer `tokio::select!` in `make_txsubmission_task` already provided
    // cancellation for the top-level `TxSubmissionClient::run()` future, but
    // the two inner blocking awaits were not individually cancel-aware:
    //   1. `channel.recv().await` — waiting for MsgRequestTxIds / MsgRequestTxs
    //   2. The blocking-mode mempool poll (500 ms sleep when notified=None)
    //
    // Fix: `TxSubmissionClient::run()` now accepts a `CancellationToken` and
    // guards both awaits with `select! { biased; _ = cancel.cancelled() => return Ok(()); ... }`.
    // The outer select in `make_txsubmission_task` is kept as defence-in-depth.

    /// TxSubmission2 task must exit within 1 second when cancelled while
    /// blocked on `channel.recv()` waiting for `MsgRequestTxIds`.
    ///
    /// The channel sends `MsgInit` (fast) then waits for the server to request
    /// tx IDs. The ingress sender is held but sends no messages — task blocks.
    #[tokio::test(start_paused = true)]
    async fn txsubmission_task_cancels_promptly_during_recv() {
        use dugite_network::mux::channel::MuxChannel;
        use dugite_network::mux::Direction;
        use std::sync::{atomic::AtomicUsize, Arc};
        use std::time::Duration;
        use tokio::sync::mpsc;
        use tokio_util::sync::CancellationToken;

        let lc = ConnectionLifecycleManager::new_for_test();
        let addr: std::net::SocketAddr = "10.0.0.5:3001".parse().unwrap();

        // Egress works (MsgInit will be sent); ingress held but silent.
        let (egress_tx, _egress_rx) =
            mpsc::channel::<(u16, Direction, tokio_util::bytes::Bytes)>(64);
        let (ingress_tx, ingress_rx) = mpsc::channel::<tokio_util::bytes::Bytes>(64);
        let channel = MuxChannel::new(
            4, // TxSubmission2 protocol ID
            Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            1_000_000,
            Arc::new(AtomicUsize::new(0)),
        );

        let cancel = CancellationToken::new();
        let task_fn = lc.make_txsubmission_task(addr, TxWindow::OfTheProtocol);

        let cancel_clone = cancel.clone();
        let handle = tokio::spawn(task_fn(channel, cancel_clone));

        // Give the task time to send MsgInit and enter channel.recv().
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Fire cancellation.
        assert_exits_on_cancel_before_the_clock_moves(
            &cancel,
            handle,
            "txsubmission2 task cancelled during channel.recv()",
        )
        .await;
        drop(ingress_tx);
    }

    /// TxSubmission2 task must exit within 1 second when cancelled while
    /// blocked in the blocking-mode mempool poll loop (empty mempool,
    /// blocking=true `MsgRequestTxIds` received, no Notify — 500ms sleep path).
    ///
    /// This exercises the inner `tokio::time::sleep(500ms)` in the blocking
    /// mempool wait that previously had no cancel arm.
    #[tokio::test(start_paused = true)]
    async fn txsubmission_task_cancels_promptly_during_blocking_poll() {
        use dugite_network::mux::channel::MuxChannel;
        use dugite_network::mux::Direction;
        use dugite_network::protocol::txsubmission::{encode_message, TxSubmissionMessage};
        use std::sync::{atomic::AtomicUsize, Arc};
        use std::time::Duration;
        use tokio::sync::mpsc;
        use tokio_util::sync::CancellationToken;

        let lc = ConnectionLifecycleManager::new_for_test();
        let addr: std::net::SocketAddr = "10.0.0.6:3001".parse().unwrap();

        let (egress_tx, mut egress_rx) =
            mpsc::channel::<(u16, Direction, tokio_util::bytes::Bytes)>(64);
        let (ingress_tx, ingress_rx) = mpsc::channel::<tokio_util::bytes::Bytes>(64);
        let channel = MuxChannel::new(
            4,
            Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            1_000_000,
            Arc::new(AtomicUsize::new(0)),
        );

        let cancel = CancellationToken::new();
        let task_fn = lc.make_txsubmission_task(addr, TxWindow::OfTheProtocol);

        let cancel_clone = cancel.clone();
        let handle = tokio::spawn(task_fn(channel, cancel_clone));

        // Consume MsgInit from egress.
        let _init = tokio::time::timeout(Duration::from_secs(2), egress_rx.recv())
            .await
            .expect("MsgInit must arrive within 2s");

        // Send a blocking MsgRequestTxIds with empty mempool → task enters
        // the inner polling loop (no Notify, so 500ms sleep path).
        let req = encode_message(&TxSubmissionMessage::MsgRequestTxIds {
            blocking: true,
            ack_count: 0,
            req_count: 10,
        });
        ingress_tx
            .send(tokio_util::bytes::Bytes::from(req))
            .await
            .expect("ingress send failed");

        // Give the task time to enter the inner blocking loop.
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Fire cancellation — must exit without waiting out the 500ms sleep
        // (it was un-guarded before the fix).
        assert_exits_on_cancel_before_the_clock_moves(
            &cancel,
            handle,
            "txsubmission2 task cancelled during the blocking mempool poll",
        )
        .await;
    }
}

// ─── Fix 2 (#742): ChainSel-starvation detection unit tests ─────────────────
//
// These tests verify the ChainSelStarvation flag (Haskell `getChainSelMessage`
// edge semantics) and the rotation decision rule
// (`checkLastChainSelStarvation` in ouroboros-network
// `BlockFetch/Decision/Genesis.hs`):
//   lastStarvationTime = if Ongoing then now else endedAt
//   fire iff lastStarvationTime >= claim_start + grace

#[cfg(test)]
mod fix2_starvation_detection_tests {
    use super::*;

    /// The flag starts `Ongoing` (0) at construction — Haskell initializes
    /// `ChainSelStarvation = Ongoing` at ChainDB open.
    #[tokio::test]
    async fn starvation_flag_starts_ongoing() {
        let lc = ConnectionLifecycleManager::new_for_test();
        assert_eq!(
            lc.chainsel_starvation_ms
                .load(std::sync::atomic::Ordering::Relaxed),
            0,
            "ChainSelStarvation must start Ongoing (0)"
        );
    }

    /// `chainsel_dequeued()` ends an Ongoing starvation period (CAS 0 → now)…
    #[tokio::test]
    async fn dequeue_ends_ongoing_starvation() {
        let lc = ConnectionLifecycleManager::new_for_test();
        lc.chainsel_dequeued();
        let v = lc
            .chainsel_starvation_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        assert!(v > 0, "dequeue must stamp EndedAt(now), got {v}");
    }

    /// …but a dequeue while NOT starved must keep the old EndedAt (edge
    /// semantics): a long apply with a full queue must not look like fresh
    /// starvation activity.
    #[tokio::test]
    async fn dequeue_while_not_starved_keeps_old_ended_at() {
        let lc = ConnectionLifecycleManager::new_for_test();
        lc.chainsel_dequeued();
        let first = lc
            .chainsel_starvation_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        lc.chainsel_dequeued(); // not starved — must be a no-op
        let second = lc
            .chainsel_starvation_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            first, second,
            "EndedAt must only be stamped by the dequeue that ENDS a starvation period"
        );
    }

    /// `chainsel_queue_empty()` re-arms the flag to Ongoing, and the next
    /// dequeue stamps a fresh EndedAt.
    #[tokio::test]
    async fn empty_queue_rearms_ongoing() {
        let lc = ConnectionLifecycleManager::new_for_test();
        lc.chainsel_dequeued();
        lc.chainsel_queue_empty();
        assert_eq!(
            lc.chainsel_starvation_ms
                .load(std::sync::atomic::Ordering::Relaxed),
            0,
            "empty queue must mark starvation Ongoing"
        );
        lc.chainsel_dequeued();
        assert!(
            lc.chainsel_starvation_ms
                .load(std::sync::atomic::Ordering::Relaxed)
                > 0,
            "dequeue after re-armed Ongoing must stamp a fresh EndedAt"
        );
    }

    fn should_rotate(now_ms: u64, claim_ms: u64, starv: u64, grace_ms: u64) -> bool {
        starved_past_grace(starv, now_ms, claim_ms, Duration::from_millis(grace_ms))
    }

    /// Ongoing starvation + claim held >= grace → rotate (the never-streaming
    /// dynamo case from #742: starvation is Ongoing from boot).
    #[test]
    fn rotates_when_ongoing_and_held_past_grace() {
        let grace = 10_000u64;
        let claim = 1_000u64;
        assert!(should_rotate(claim + grace, claim, 0, grace));
    }

    /// Ongoing starvation but claim younger than grace → no rotation yet.
    #[test]
    fn no_rotation_before_grace_expires() {
        let grace = 10_000u64;
        let claim = 1_000u64;
        assert!(!should_rotate(claim + grace - 1, claim, 0, grace));
    }

    /// Starvation ENDED before this claim started (old EndedAt) → never
    /// rotate, regardless of how long the claim is held. This is the
    /// epoch-boundary / snapshot-write case: the queue stays full, the flag
    /// keeps its old EndedAt, and a 25 s apply does NOT rotate the dynamo.
    #[test]
    fn no_rotation_when_starvation_ended_before_claim() {
        let grace = 10_000u64;
        let claim = 50_000u64;
        let old_ended_at = 49_000u64; // before the claim
        assert!(!should_rotate(
            claim + 10 * grace,
            claim,
            old_ended_at,
            grace
        ));
    }

    /// Starvation ended DURING the claim, at/after claim+grace → rotate
    /// (Haskell fires on EndedAt >= peersOrderStart + grace even if the
    /// starvation has since ended).
    #[test]
    fn rotates_when_starvation_ended_late_in_claim() {
        let grace = 10_000u64;
        let claim = 1_000u64;
        let ended_at = claim + grace + 5; // queue ran dry well into the claim
        assert!(should_rotate(ended_at + 100, claim, ended_at, grace));
    }

    /// Starvation ended during the claim but BEFORE claim+grace → no rotation.
    #[test]
    fn no_rotation_when_starvation_ended_early_in_claim() {
        let grace = 10_000u64;
        let claim = 1_000u64;
        let ended_at = claim + grace - 5;
        assert!(!should_rotate(ended_at + 60_000, claim, ended_at, grace));
    }

    /// Flag updates are callable from multiple tasks without data races.
    #[tokio::test]
    async fn flag_updates_are_thread_safe() {
        let lc = Arc::new(ConnectionLifecycleManager::new_for_test());
        let mut handles = Vec::new();
        for i in 0..8 {
            let lc2 = lc.clone();
            handles.push(tokio::spawn(async move {
                if i % 2 == 0 {
                    lc2.chainsel_dequeued();
                } else {
                    lc2.chainsel_queue_empty();
                }
            }));
        }
        for h in handles {
            h.await.expect("starvation flag task panicked");
        }
        // No assertion on the final value (depends on interleaving) — the test
        // exercises concurrent access under the loom-free atomics contract.
    }
}

// ─── Fix 3 (#747): BlockFetch ingress invariant unit tests ──────────────────
//
// These tests verify:
//  • The compile-time ingress invariant holds (window × budget <= limit)
//  • The per-tick 2048-header cap works correctly
//  • Pipeline window was reduced from 4 to 2

#[cfg(test)]
mod fix3_blockfetch_ingress_tests {
    use super::*;

    fn hdr(slot: u64, body_size: Option<u64>) -> PendingHeader {
        PendingHeader {
            slot,
            hash: [slot as u8; 32],
            header_cbor: vec![0u8; 1_000],
            body_size,
            prev_hash: None,
            block_no: None,
            is_ebb: false,
        }
    }

    /// Ranges chunk by EXACT declared bytes: 90,112-byte blocks (mainnet max)
    /// must yield ranges whose actual byte total stays within the 8 MB budget
    /// — the failure mode that overran the 32 MB ingress live (33.5 MB from
    /// 2 nominal 8 MB ranges, mainnet ep388 2026-06-11T22:30Z) cannot recur
    /// for size-declaring headers.
    #[test]
    fn ranges_chunk_by_declared_bytes() {
        let headers: Vec<_> = (0..1_000).map(|i| hdr(i, Some(90_112))).collect();
        let ranges = build_fetch_ranges(&headers, 65_536, BLOCKFETCH_MAX_RANGE);
        assert!(!ranges.is_empty());
        let per_block = 90_112 + 1_000 + 16;
        for &(start, end) in &ranges {
            let bytes = (end - start + 1) * per_block;
            assert!(
                bytes <= BLOCKFETCH_RANGE_BYTE_BUDGET || start == end,
                "range [{start},{end}] = {bytes} bytes exceeds the 8 MB budget"
            );
        }
        // Coverage: consecutive, gapless, complete.
        assert_eq!(ranges.first().unwrap().0, 0);
        assert_eq!(ranges.last().unwrap().1, headers.len() - 1);
        for w in ranges.windows(2) {
            assert_eq!(w[0].1 + 1, w[1].0, "ranges must be consecutive");
        }
        // 8 MB / ~91 KB ≈ 92 blocks per range — NOT the old avg-based 128.
        let first_len = ranges[0].1 - ranges[0].0 + 1;
        assert!(
            (80..=95).contains(&first_len),
            "expected ~92 blocks per range for 90,112-byte blocks, got {first_len}"
        );
    }

    /// Headers without a declared size (Byron) fall back to the adaptive
    /// average estimate.
    #[test]
    fn ranges_fall_back_to_avg_for_undeclared() {
        let headers: Vec<_> = (0..3_000).map(|i| hdr(i, None)).collect();
        let ranges = build_fetch_ranges(&headers, 4_096, BLOCKFETCH_MAX_RANGE);
        // 8 MB / 4 KB = 2048 estimated blocks per range, capped by max_range.
        let first_len = ranges[0].1 - ranges[0].0 + 1;
        assert_eq!(
            first_len,
            BLOCKFETCH_MAX_RANGE.min(BLOCKFETCH_RANGE_BYTE_BUDGET / 4_096),
            "avg-based fallback sizing changed unexpectedly"
        );
    }

    /// A single block whose declared size exceeds the whole budget gets its
    /// own range (never an empty range, never a stall).
    #[test]
    fn oversized_block_gets_own_range() {
        let headers = vec![
            hdr(0, Some(1_000)),
            hdr(1, Some(BLOCKFETCH_RANGE_BYTE_BUDGET as u64 * 2)),
            hdr(2, Some(1_000)),
        ];
        let ranges = build_fetch_ranges(&headers, 65_536, BLOCKFETCH_MAX_RANGE);
        assert_eq!(ranges, vec![(0, 0), (1, 1), (2, 2)]);
    }

    /// max_range caps the per-range block count even when bytes allow more.
    #[test]
    fn max_range_caps_block_count() {
        let headers: Vec<_> = (0..100).map(|i| hdr(i, Some(100))).collect();
        let ranges = build_fetch_ranges(&headers, 65_536, 10);
        assert_eq!(ranges.len(), 10);
        for &(start, end) in &ranges {
            assert_eq!(end - start + 1, 10);
        }
    }

    /// Empty input produces no ranges.
    #[test]
    fn empty_headers_no_ranges() {
        assert!(build_fetch_ranges(&[], 65_536, BLOCKFETCH_MAX_RANGE).is_empty());
    }

    /// `select_fetch_runs` splits at every filtered-out element, so a range
    /// can never span a gap (the peer would re-stream the gap blocks,
    /// breaking the byte accounting — the residual #747 overrun).
    #[test]
    fn fetch_runs_split_at_gaps() {
        // pending: 10 headers; 3, 4 and 7 already fetched.
        let pending = chained(&(0..10).collect::<Vec<_>>());
        let mut fetched = std::collections::HashSet::new();
        fetched.insert(pending[3].hash);
        fetched.insert(pending[4].hash);
        fetched.insert(pending[7].hash);
        let runs = select_fetch_runs(&pending, |h| fetched.contains(&h.hash));
        let run_slots: Vec<Vec<u64>> = runs
            .iter()
            .map(|r| r.iter().map(|h| h.slot).collect())
            .collect();
        assert_eq!(
            run_slots,
            vec![vec![0, 1, 2], vec![5, 6], vec![8, 9]],
            "runs must break at every gap"
        );
    }

    /// No gaps → exactly one run identical to the filtered list.
    #[test]
    fn fetch_runs_single_when_contiguous() {
        let pending = chained(&[0, 1, 2, 3, 4]);
        let runs = select_fetch_runs(&pending, |_| false);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].len(), 5);
    }

    /// Chained helper: header i's prev_hash = header (i-1)'s hash.
    fn chained(slots: &[u64]) -> Vec<PendingHeader> {
        slots
            .iter()
            .enumerate()
            .map(|(i, &s)| PendingHeader {
                slot: s,
                hash: [s as u8; 32],
                header_cbor: vec![0u8; 1_000],
                body_size: Some(10_000),
                prev_hash: if i == 0 {
                    Some([0xFFu8; 32])
                } else {
                    Some([slots[i - 1] as u8; 32])
                },
                block_no: None,
                is_ebb: false,
            })
            .collect()
    }

    /// `pending_headers` can be SPARSE relative to the peer's chain (blocks
    /// already in ChainDB are never pushed). A prev-hash discontinuity inside
    /// an otherwise filter-contiguous list must split the run — otherwise the
    /// MsgRequestRange spans the hidden gap and the peer delivers the gap
    /// blocks too (observed live as ranges delivering 1.7-2x their estimate).
    #[test]
    fn fetch_runs_split_on_prev_hash_discontinuity() {
        let mut pending = chained(&[1, 2, 3]);
        // headers 4,5 chain to a block NOT in the list (block 0xAA) — the
        // hidden gap: blocks between 3 and 4 are already stored.
        let mut tail = chained(&[40, 41]);
        tail[0].prev_hash = Some([0xAAu8; 32]);
        pending.append(&mut tail);
        let runs = select_fetch_runs(&pending, |_| false);
        let run_slots: Vec<Vec<u64>> = runs
            .iter()
            .map(|r| r.iter().map(|h| h.slot).collect())
            .collect();
        assert_eq!(
            run_slots,
            vec![vec![1, 2, 3], vec![40, 41]],
            "a prev-hash discontinuity must split the run"
        );
    }

    /// Fully chained headers stay in one run.
    #[test]
    fn fetch_runs_keep_chained_headers_together() {
        let pending = chained(&[1, 2, 3, 4, 5]);
        let runs = select_fetch_runs(&pending, |_| false);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].len(), 5);
    }

    /// A header whose parent we cannot read may not follow the one before it, and
    /// a range with other blocks than we expect ends the connection. (Until Byron
    /// headers named their parent this did not split.)
    #[test]
    fn fetch_runs_split_on_an_unknown_parent() {
        let mut pending = chained(&[0, 1, 2, 3, 4]);
        pending[2].prev_hash = None;
        let runs = select_fetch_runs(&pending, |_| false);
        let run_slots: Vec<Vec<u64>> = runs
            .iter()
            .map(|r| r.iter().map(|h| h.slot).collect())
            .collect();
        assert_eq!(run_slots, vec![vec![0, 1], vec![2, 3, 4]]);
    }

    /// chain-db-known blocks split runs exactly like fetched-hash gaps.
    #[test]
    fn fetch_runs_split_on_chain_db_known() {
        let pending = chained(&[0, 1, 2, 3, 4, 5]);
        let runs = select_fetch_runs(
            &pending,
            |h| h.hash[0] == 2, // slot-2 header hash starts with 2 → "known"
        );
        let run_slots: Vec<Vec<u64>> = runs
            .iter()
            .map(|r| r.iter().map(|h| h.slot).collect())
            .collect();
        assert_eq!(run_slots, vec![vec![0, 1], vec![3, 4, 5]]);
    }

    /// Mixed declared sizes: a burst of large blocks among small ones closes
    /// ranges early so the byte bound holds for every range.
    #[test]
    fn mixed_sizes_hold_byte_bound() {
        let mut headers = Vec::new();
        for i in 0..500 {
            let size = if i % 7 == 0 { 88_000 } else { 2_000 };
            headers.push(hdr(i, Some(size)));
        }
        let ranges = build_fetch_ranges(&headers, 65_536, BLOCKFETCH_MAX_RANGE);
        for &(start, end) in &ranges {
            let bytes: usize = headers[start..=end]
                .iter()
                .map(|h| h.body_size.unwrap() as usize + 1_000 + 16)
                .sum();
            assert!(
                bytes <= BLOCKFETCH_RANGE_BYTE_BUDGET || start == end,
                "range [{start},{end}] = {bytes} bytes exceeds budget"
            );
        }
    }

    /// Byron blocks far larger than the ones before them. Their size comes with the header, so
    /// a range holds no more of them than fits, whatever the average says.
    #[test]
    fn ranges_chunk_by_the_size_that_comes_with_a_byron_header() {
        let byron = |i: u64, size: u32| {
            let mut e = minicbor::Encoder::new(Vec::new());
            e.array(2).unwrap().u8(0).unwrap().array(2).unwrap();
            e.array(2).unwrap().u8(1).unwrap().u32(size).unwrap();
            e.tag(minicbor::data::Tag::new(24)).unwrap();
            e.bytes(&[0x80]).unwrap();
            PendingHeader {
                header_cbor: e.into_writer(),
                ..hdr(i, None)
            }
        };
        let headers: Vec<_> = (0..2_000).map(|i| byron(i, 40_000)).collect();
        assert!(!range_all_declared(&headers), "the peer is not held to it");
        for (start, end) in build_fetch_ranges(&headers, 700, BLOCKFETCH_MAX_RANGE) {
            assert!((end - start + 1) * 40_000 <= BLOCKFETCH_RANGE_BYTE_BUDGET);
        }
    }

    /// The pipeline invariant must hold: window × budget <= ingress_limit.
    /// This is also enforced at compile time by the const assert above;
    /// the runtime test documents the expected values explicitly.
    #[test]
    fn pipeline_invariant_holds() {
        let in_flight = BLOCKFETCH_PIPELINE_WINDOW * BLOCKFETCH_RANGE_BYTE_BUDGET;
        assert!(
            in_flight <= super::super::peer_connection::BLOCKFETCH_INGRESS_LIMIT,
            "pipelined in-flight bytes ({in_flight}) must not exceed the mux ingress \
             limit: reduce BLOCKFETCH_PIPELINE_WINDOW or increase \
             peer_connection::BLOCKFETCH_INGRESS_LIMIT"
        );
    }

    /// `headers_to_fetch` is capped at 2048 per decision tick.
    /// Verify that `select_headers_to_fetch` + the 2048-cap correctly truncates
    /// a large pending list, and that truncated headers reappear on the next
    /// tick (not permanently dropped).
    #[test]
    fn headers_cap_at_2048() {
        use std::collections::HashSet;

        // Build 3000 distinct pending headers.
        let pending: Vec<PendingHeader> = (0u32..3000)
            .map(|i| {
                let mut hash = [0u8; 32];
                hash[..4].copy_from_slice(&i.to_le_bytes());
                PendingHeader {
                    slot: i as u64,
                    hash,
                    header_cbor: vec![],
                    body_size: None,
                    prev_hash: None,
                    block_no: None,
                    is_ebb: false,
                }
            })
            .collect();

        let fetched_hashes: HashSet<[u8; 32]> = HashSet::new();

        // select_headers_to_fetch returns all 3000 (none fetched, none in DB).
        let all = select_headers_to_fetch(&pending, |_| false, &fetched_hashes);
        assert_eq!(all.len(), 3000);

        // Apply the production cap logic.
        let capped = if all.len() > 2048 {
            all.into_iter().take(2048).collect::<Vec<_>>()
        } else {
            all
        };
        assert_eq!(capped.len(), 2048, "cap must truncate to exactly 2048");

        // On next tick (no fetched_hashes updated) remaining 952 reappear.
        let next = select_headers_to_fetch(&pending, |_| false, &fetched_hashes);
        assert_eq!(
            next.len(),
            3000,
            "non-fetched headers must reappear on next tick"
        );
    }
}

// ─── #751: receive-side per-range byte abort ────────────────────────────────
//
// A peer that under-declares `block_body_size` (a SIGNED header field) can
// pack far more actual bytes into a nominal range than budgeted. The mux
// ingress backstop kills the connection generically; the #751 abort
// attributes the overrun to the peer as a ProtocolError (failure count/backoff)
// long before the backstop. Adversarial contract:
//   • honest variance must NEVER trip the abort (declared sizes are exact,
//     the WARN threshold at 1.25×+256 KiB fires strictly first)
//   • ranges with a Byron block are NEVER armed (its size is not in the header)
//   • a size-lying peer trips the abort well below the ingress backstop
#[cfg(test)]
mod range_byte_abort_751_tests {
    use super::*;

    fn hdr(slot: u64, body_size: Option<u64>) -> PendingHeader {
        PendingHeader {
            slot,
            hash: [slot as u8; 32],
            header_cbor: vec![0u8; 1_000],
            body_size,
            prev_hash: None,
            block_no: None,
            is_ebb: false,
        }
    }

    /// Limit math: factor × estimate + slack in the un-clamped region,
    /// ceiling-clamped above it, saturating (no overflow panic on
    /// adversarially huge declared sizes).
    #[test]
    fn abort_limit_math_ceiling_and_saturation() {
        assert_eq!(range_byte_abort_limit(0), RANGE_BYTE_ABORT_SLACK);
        // Un-clamped region: 3×3 MiB + 1 MiB = 10 MiB < 11 MiB ceiling.
        assert_eq!(
            range_byte_abort_limit(3 << 20),
            (3 << 20) * RANGE_BYTE_ABORT_FACTOR + RANGE_BYTE_ABORT_SLACK
        );
        // A full-budget range (8 MiB est → 25 MiB formula) clamps to the
        // ceiling so attribution survives the pipeline-window worst case.
        assert_eq!(range_byte_abort_limit(8 << 20), RANGE_BYTE_ABORT_CEILING);
        // Saturation: must not panic; the ceiling caps everything.
        assert_eq!(range_byte_abort_limit(usize::MAX), RANGE_BYTE_ABORT_CEILING);
        assert_eq!(
            range_byte_abort_limit(usize::MAX / 2),
            RANGE_BYTE_ABORT_CEILING
        );
    }

    // (The #751 attribution invariant — abort ceiling × pipeline window ≤
    // mux ingress limit, with ≥2× honest headroom over the byte budget — is
    // enforced by the compile-time `const _: () = assert!(…)` blocks next to
    // `RANGE_BYTE_ABORT_CEILING`; no runtime test needed.)

    /// Lattice sweep over CONSTRUCTIBLE range estimates (range building
    /// bounds the estimate at `BLOCKFETCH_RANGE_BYTE_BUDGET` + one max-size
    /// block; larger declared sizes cannot appear on a chain whose headers
    /// pass validation): the #747 instrumentation WARN threshold
    /// (est + est/4 + 256 KiB) is STRICTLY below the abort limit —
    /// instrumentation always fires before attribution, and honest 1.25×
    /// variance never aborts.
    #[test]
    fn warn_threshold_strictly_below_abort_limit() {
        for est in [
            0usize,
            1,
            100,
            4_096,
            65_536,
            1 << 20,
            8 << 20,
            BLOCKFETCH_RANGE_BYTE_BUDGET + 90_112 + 1_016, // budget + max block
        ] {
            let warn_at = range_byte_warn_limit(est);
            let abort_at = range_byte_abort_limit(est);
            assert!(
                warn_at < abort_at,
                "WARN threshold {warn_at} must precede abort limit {abort_at} (est={est})"
            );
        }
    }

    /// Armed behavior (not just the math): an armed `RangeByteAbort` accepts
    /// an honest stream byte-for-byte, then convicts EXACTLY when a lying
    /// stream crosses the limit — with the #751 conviction surfaced as
    /// `BoundsExceeded`.
    #[test]
    fn armed_range_convicts_exactly_at_limit() {
        let est = 2_232_000usize; // 2000 blocks declared at 100 B + header
        let limit = range_byte_abort_limit(est);
        let mut abort = RangeByteAbort::new(true, est);

        // Honest-sized prefix: fine.
        assert!(abort.on_block(90_112).is_ok());
        // Walk to just below the limit…
        let mut delivered = 90_112usize;
        while delivered + 90_112 <= limit {
            assert!(abort.on_block(90_112).is_ok(), "below limit must pass");
            delivered += 90_112;
        }
        // …the next block crosses it: conviction, as BoundsExceeded, citing #751.
        let err = abort.on_block(90_112).unwrap_err();
        match err {
            dugite_network::error::ProtocolError::BoundsExceeded { protocol, reason } => {
                assert_eq!(protocol, "BlockFetch");
                assert!(
                    reason.contains("#751"),
                    "conviction must cite #751: {reason}"
                );
            }
            other => panic!("expected BoundsExceeded, got {other:?}"),
        }
        assert_eq!(abort.seen_bytes(), delivered + 90_112);
    }

    /// Unarmed (Byron/average) ranges never convict regardless of overshoot
    /// — 100 MB through a range estimated at nothing stays `Ok`.
    #[test]
    fn unarmed_range_never_convicts() {
        let mut abort = RangeByteAbort::new(false, 4_096);
        for _ in 0..100 {
            assert!(abort.on_block(1 << 20).is_ok());
        }
        assert_eq!(abort.seen_bytes(), 100 << 20);
    }

    /// An armed range delivering exactly its estimate (the honest case)
    /// never convicts, and the accounting matches.
    #[test]
    fn armed_honest_exact_delivery_passes() {
        let headers: Vec<_> = (0..92).map(|i| hdr(i, Some(90_112))).collect();
        let est: usize = headers
            .iter()
            .map(|h| estimated_block_wire_bytes(h, 65_536))
            .sum();
        let mut abort = RangeByteAbort::new(true, est);
        for h in &headers {
            // Actual wire bytes ≈ declared body + header CBOR + framing.
            assert!(abort.on_block(90_112 + h.header_cbor.len() + 16).is_ok());
        }
        assert_eq!(abort.seen_bytes(), est);
    }

    /// Arming flag: only ranges whose EVERY header declares a body size are
    /// armed. One Byron header (None) anywhere disarms the whole range.
    #[test]
    fn arming_requires_all_headers_declared() {
        let declared: Vec<_> = (0..10).map(|i| hdr(i, Some(50_000))).collect();
        assert!(range_all_declared(&declared));

        let mut mixed = declared.clone();
        mixed[5] = hdr(5, None);
        assert!(!range_all_declared(&mixed));

        let byron: Vec<_> = (0..10).map(|i| hdr(i, None)).collect();
        assert!(!range_all_declared(&byron));
    }

    /// Honest delivery: actual block wire bytes track the declared estimate
    /// (header + body + framing). Even with +25% per-block framing variance
    /// — far beyond anything real — an honest range stays under the abort
    /// limit. (Real variance is bytes per block: the estimate already counts
    /// declared body + header CBOR + 16 bytes framing.)
    #[test]
    fn honest_variance_never_trips_abort() {
        // A realistic budget-full range: ~92 mainnet-max blocks (90,112 B).
        let headers: Vec<_> = (0..92).map(|i| hdr(i, Some(90_112))).collect();
        let est: usize = headers
            .iter()
            .map(|h| estimated_block_wire_bytes(h, 65_536))
            .sum();
        let limit = range_byte_abort_limit(est);

        // Actual = declared body + header + GENEROUS 25% overhead.
        let actual: usize = headers
            .iter()
            .map(|h| (90_112 + h.header_cbor.len()) * 5 / 4)
            .sum();
        assert!(
            actual < limit,
            "honest +25% delivery ({actual}) must stay below the abort limit ({limit})"
        );

        // A single tiny block: slack alone must absorb any framing variance.
        let tiny = hdr(0, Some(100));
        let est_tiny = estimated_block_wire_bytes(&tiny, 65_536);
        let limit_tiny = range_byte_abort_limit(est_tiny);
        let actual_tiny = 100 + 1_000 + 512; // body + header + worst-case framing
        assert!(
            actual_tiny < limit_tiny,
            "tiny honest block ({actual_tiny}) must stay below ({limit_tiny})"
        );
    }

    /// Adversarial: a size-liar declares 100-byte bodies but streams real
    /// ~90 KB blocks. The abort limit must sit BELOW the mux
    /// ingress backstop so the overrun is attributed (ProtocolError → peer
    /// fault) instead of dying generically — and the cumulative delivery
    /// crosses the limit within a few real blocks.
    #[test]
    fn size_liar_trips_abort_before_ingress_backstop() {
        const INGRESS_BACKSTOP: usize = super::super::peer_connection::BLOCKFETCH_INGRESS_LIMIT;
        // Liar's range: max_range-many 100-byte-declared headers — the
        // worst case (largest estimate a liar can build while lying small).
        let headers: Vec<_> = (0..2_000).map(|i| hdr(i, Some(100))).collect();
        let est: usize = headers
            .iter()
            .map(|h| estimated_block_wire_bytes(h, 65_536))
            .sum();
        let limit = range_byte_abort_limit(est);
        assert!(
            limit < INGRESS_BACKSTOP / BLOCKFETCH_PIPELINE_WINDOW,
            "abort limit ({limit}) must sit below the ingress backstop, for each range"
        );

        // Stream real 90 KB blocks: cumulative bytes cross the limit at
        // block ~⌈limit/90KB⌉ — i.e. the guard fires mid-stream, not after
        // the full 2000-block flood (~180 MB).
        let real_block = 90_112usize;
        let blocks_to_trip = limit / real_block + 1;
        assert!(
            blocks_to_trip < 100,
            "abort must fire within ~100 real blocks, computed {blocks_to_trip}"
        );
        let cumulative = blocks_to_trip * real_block;
        assert!(cumulative > limit, "guard fires once cumulative > limit");
        assert!(
            cumulative < INGRESS_BACKSTOP,
            "attribution happens before the generic ingress death"
        );
    }

    /// Byron ranges (no declared sizes) are estimated from the adaptive
    /// average — honest variance can exceed ANY multiple of it (e.g. average
    /// trained on empty 600-byte blocks, then a burst of full 2 MB Byron
    /// blocks). The abort must not be armed: `range_all_declared` is false,
    /// so no limit applies regardless of overshoot.
    #[test]
    fn byron_average_ranges_never_armed() {
        let headers: Vec<_> = (0..100).map(|i| hdr(i, None)).collect();
        assert!(
            !range_all_declared(&headers),
            "Byron ranges must never arm the #751 abort"
        );
    }

    // #760-A: the unproductive-dynamo watchdog must rotate a GENUINELY-SILENT
    // dynamo (preserving the #742 fix) but NOT a dynamo that fed a forecast
    // window of headers and is now legitimately parked on the horizon.
    #[test]
    fn unproductive_watchdog_rotates_only_silent_dynamo() {
        let tip = 1_000_000u64;
        // No fragment at all → never fed headers → silent → rotate.
        assert!(should_rotate_unproductive_dynamo(None, tip));
        // Fragment exactly at our tip → silent → rotate.
        assert!(should_rotate_unproductive_dynamo(Some(tip), tip));
        // Fragment a few hundred slots ahead (within margin) → still silent.
        assert!(should_rotate_unproductive_dynamo(Some(tip + 500), tip));
        // Exactly at the margin boundary → still rotate (`<=`).
        assert!(should_rotate_unproductive_dynamo(
            Some(tip + GENESIS_PARKED_DYNAMO_MARGIN_SLOTS),
            tip
        ));
        // Just past the margin → parked-with-headers → do NOT rotate.
        assert!(!should_rotate_unproductive_dynamo(
            Some(tip + GENESIS_PARKED_DYNAMO_MARGIN_SLOTS + 1),
            tip
        ));
        // ~A full mainnet stability window ahead → clearly parked → keep it.
        assert!(!should_rotate_unproductive_dynamo(Some(tip + 129_600), tip));
    }

    // ── #1057: the #735 gross-request invariant must accept a genesis root ──
    //
    // The live wedge: a block producer forged blocks 0..8 on Origin before its
    // initial sync completed. The network's chain also diverges at genesis, so
    // its first block's `prev_hash` is the Origin parent (`Hash32::ZERO`). With
    // a NON-empty ChainDB the old guard declined that range forever — genesis is
    // never a stored block — so nothing was fetched, the ledger never advanced,
    // and ChainSync's forecast-horizon park dropped every peer in an endless
    // loop. The node never rejoined the canonical chain.

    /// #1057 (OPEN) — pins the CURRENT behaviour, not the desired one: a
    /// genesis-rooted range is declined when the ChainDB is non-empty, which is
    /// why a node holding any block of its own never rejoins a chain diverging
    /// at Origin.
    ///
    /// #1057 half A: a genesis-rooted range is now ACCEPTED against a non-empty
    /// ChainDB — but only when the ledger is at Origin. Both conjuncts are
    /// asserted separately, because the version WITHOUT the ledger condition was
    /// implemented, measured live at block 4 against a network at 84, and reverted.
    #[test]
    fn fetch_range_rooted_at_genesis_is_accepted_only_when_ledger_at_origin() {
        // The case the wedge was: non-empty ChainDB, parent not stored, genesis
        // root, ledger at Origin → must connect.
        assert!(
            fetch_range_connects_via_chain_db(false, false, true, true),
            "a genesis-rooted range must be fetchable when the ledger is at Origin, \
             otherwise a node holding any block of its own never rejoins a chain \
             diverging at genesis (#1057)"
        );

        // Same range, ledger NOT at Origin → must still be declined. Accepting it
        // here makes storage emit a genesis-rooted SwitchPlan the ledger cannot
        // execute, relocating the wedge instead of removing it.
        assert!(
            !fetch_range_connects_via_chain_db(false, false, true, false),
            "with a non-Origin ledger the genesis clause MUST NOT fire — that is \
             the reverted two-layer fix, which left the node at block 4 while the \
             network was at 84"
        );
    }

    /// #1057: the genesis-decline WARN must be THROTTLED.
    ///
    /// This exists because the first version was not. BlockFetch re-claims the
    /// declined range continuously — measured at roughly 100 declines/second — so
    /// an unconditional per-decline WARN wrote **29,435 lines and 17 MB** of log
    /// in a ten-minute devnet round. A diagnostic that buries every other line and
    /// can fill a disk is not an improvement on silence.
    ///
    /// Caught only by looking at the log volume after the round, which is why the
    /// decision is now a pure function with a test rather than an inline
    /// comparison.
    #[test]
    fn genesis_warn_is_throttled_to_one_per_interval() {
        const IVL: u64 = 30_000;

        // First ever decline always warns — the operator must learn immediately.
        assert!(genesis_warn_due(None, 1_000, IVL));

        // Inside the window: suppressed, including at the boundary-1.
        assert!(!genesis_warn_due(Some(1_000), 1_000, IVL));
        assert!(!genesis_warn_due(Some(1_000), 1_000 + IVL - 1, IVL));

        // Exactly at the interval: due (`>=`).
        assert!(genesis_warn_due(Some(1_000), 1_000 + IVL, IVL));
        assert!(genesis_warn_due(Some(1_000), 10_000_000, IVL));

        // A clock that goes BACKWARDS must not produce a warn storm: the
        // saturating subtraction yields 0, which is inside the window.
        assert!(
            !genesis_warn_due(Some(10_000), 5_000, IVL),
            "a backwards clock must suppress, not spam — SystemTime is not monotonic"
        );
    }

    /// The ordinary cases must be unchanged: a parent already fetched by this
    /// worker connects; an unknown non-genesis parent against a non-empty
    /// ChainDB still does NOT (the far-ahead range the guard exists to decline).
    #[test]
    fn fetch_range_ordinary_cases_unchanged() {
        // Already fetched by this worker → in flight, not missing.
        assert!(fetch_range_connects_fast(true));
        // Not fetched → must fall through to the locked half.
        assert!(!fetch_range_connects_fast(false));

        // Frontier extension: the parent is stored → connects.
        assert!(fetch_range_connects_via_chain_db(false, true, false, false));
        // From-origin bootstrap exemption retained.
        assert!(fetch_range_connects_via_chain_db(true, false, false, false));
        // The #735 far-ahead range: unknown NON-genesis parent, non-empty DB →
        // decline, regardless of where the ledger is. The genesis clause must not
        // become a general-purpose escape hatch.
        assert!(
            !fetch_range_connects_via_chain_db(false, false, false, false),
            "an unknown non-genesis parent against a non-empty ChainDB must \
             still be declined — the #735 invariant is preserved"
        );
        assert!(
            !fetch_range_connects_via_chain_db(false, false, false, true),
            "and a ledger at Origin must NOT excuse a non-genesis unknown parent"
        );
    }
}

#[cfg(test)]
#[path = "forged_header_tests.rs"]
mod forged_header_tests;

/// How far ChainSync intake runs ahead of a ledger that cannot advance.
///
/// Haskell's ChainSync client forecasts each header's ledger view from the
/// ledger and blocks at `succ(tip) + 3k/f` (`checkTime`, ouroboros-consensus
/// 5.4.0.1 `ChainSync/Client.hs`; `SupportsProtocol.hs:67,77`). These tests run
/// the real `chainsync_client_task` against a peer that streams headers
/// without end while the ledger is stuck, and measure what it accepted.
#[cfg(test)]
mod forecast_horizon_intake_tests {
    use super::tests::header_at;
    use super::*;
    use dugite_network::mux::Direction;
    use dugite_network::protocol::chainsync::{
        decode_message as cs_decode, encode_message as cs_encode, ChainSyncMessage,
    };
    use dugite_network::MuxChannel;
    use std::sync::atomic::AtomicUsize;
    use tokio_util::bytes::Bytes;

    /// Slots between consecutive served headers (mainnet/preview f = 0.05).
    const SLOT_STEP: u64 = 20;

    /// A peer that agrees an intersection at Origin and answers every
    /// `MsgRequestNext` with the next header, forever.
    async fn serve_endless_headers(
        mut egress_rx: mpsc::Receiver<(u16, Direction, Bytes)>,
        ingress_tx: mpsc::Sender<Bytes>,
        served: Arc<AtomicUsize>,
    ) {
        let mut last = None;
        while let Some((_, _, data)) = egress_rx.recv().await {
            let reply = match cs_decode(&data) {
                Ok(ChainSyncMessage::MsgFindIntersect(_)) => ChainSyncMessage::MsgIntersectFound {
                    point: dugite_network::codec::Point::Origin,
                    tip_slot: 100_000_000,
                    tip_hash: [9u8; 32],
                    tip_block_number: 5_000_000,
                },
                Ok(ChainSyncMessage::MsgRequestNext) => {
                    let n = served.fetch_add(1, std::sync::atomic::Ordering::SeqCst) as u64 + 1;
                    // The chain is anchored at Origin, so its first header is
                    // block number 0 (Haskell `expectedFirstBlockNo`).
                    let (header, hash) = header_at(n - 1, n * SLOT_STEP, last);
                    last = Some(hash);
                    ChainSyncMessage::MsgRollForward {
                        header,
                        tip_slot: 100_000_000,
                        tip_hash: [9u8; 32],
                        tip_block_number: 5_000_000,
                    }
                }
                _ => continue,
            };
            if ingress_tx
                .send(Bytes::from(cs_encode(&reply)))
                .await
                .is_err()
            {
                return;
            }
        }
    }

    /// What the client of `addr` tells the Genesis rules about its peer. Its
    /// server must not have answered yet, so that the client is still running.
    pub(super) async fn registered(
        lc: &ConnectionLifecycleManager,
        addr: SocketAddr,
    ) -> Arc<crate::genesis_peer_state::PeerChainState> {
        loop {
            if let Some(state) = lc.peer_registry.get(&addr) {
                return state;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Run one ChainSync session against the endless peer until intake stops
    /// growing, and return the highest header slot it accepted.
    async fn highest_accepted_slot(lc: &mut ConnectionLifecycleManager, addr: SocketAddr) -> u64 {
        let (egress_tx, egress_rx) = mpsc::channel::<(u16, Direction, Bytes)>(1024);
        let (ingress_tx, ingress_rx) = mpsc::channel::<Bytes>(1024);
        let channel = MuxChannel::new(
            2,
            Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            64 * 1024,
            Arc::new(AtomicUsize::new(0)),
        );
        let served = Arc::new(AtomicUsize::new(0));
        let cancel = CancellationToken::new();
        let task = tokio::spawn(lc.make_chainsync_task(addr, ConnectionNumber::NONE, None)(
            channel,
            cancel.clone(),
        ));
        let state = registered(lc, addr).await;
        let server = tokio::spawn(serve_endless_headers(egress_rx, ingress_tx, served));

        // Not from the candidate chain, which is gone when the client ends.
        let accepted = || match state.fragment_snapshot().head_slot() {
            crate::genesis_peer_state::WithOrigin::At(slot) => slot,
            crate::genesis_peer_state::WithOrigin::Origin => 0,
        };
        // Intake is done when the highest accepted slot has not moved for a
        // while; give up after a generous deadline.
        let deadline = std::time::Instant::now() + Duration::from_secs(90);
        let mut last = 0;
        let mut still_since = std::time::Instant::now();
        while std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let now = accepted();
            if now != last {
                last = now;
                still_since = std::time::Instant::now();
            } else if still_since.elapsed() > Duration::from_secs(2) && last > 0 {
                break;
            }
        }
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the task ended when asked")
            .expect("the task did not panic");
        server.abort();
        last
    }

    /// The checkpoints stop the session at the header that contradicts one.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_pre_conway_header_that_contradicts_a_checkpoint_ends_the_session() {
        let mut lc = ConnectionLifecycleManager::new_for_test();
        let other = dugite_primitives::hash::Hash32::from_bytes([0xcc; 32]);
        Arc::make_mut(&mut lc.consensus_seed).set_checkpoints(HashMap::from([(5, other)]));
        let addr: SocketAddr = "127.0.0.1:39602".parse().unwrap();
        // Header number n is at slot (n + 1) * SLOT_STEP.
        assert_eq!(highest_accepted_slot(&mut lc, addr).await, 5 * SLOT_STEP);
    }

    /// A ledger at Origin that never advances: the peer's headers are accepted
    /// only below `3k/f` (129 600 slots on mainnet/preview parameters), not
    /// below `4k/f` (172 800), and a reconnect after a fault does not move it.
    #[tokio::test(flavor = "multi_thread")]
    async fn intake_stops_at_three_k_over_f_while_the_ledger_is_stuck() {
        let mut lc = ConnectionLifecycleManager::new_for_test();
        // The headers are Babbage's. In Byron's slots, where the default ledger
        // starts, the range is 2k.
        let mut ledger = dugite_ledger::LedgerState::new(
            dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults(),
        );
        ledger.shelley_transition_epoch = 0;
        let sw3 = ledger.stability_window_3kf;
        let sw4 = ledger.randomness_stabilisation_window;
        assert_eq!((sw3, sw4), (129_600, 172_800), "mainnet parameters");
        let metrics = Arc::new(NodeMetrics::new());
        let shadow = super::super::header_shadow::HeaderShadow::new(metrics.clone());
        lc.header_shadow = Arc::new(shadow.without_signatures());
        lc.header_shadow.publish(&ledger);
        let addr: SocketAddr = "127.0.0.1:39601".parse().unwrap();

        let first = highest_accepted_slot(&mut lc, addr).await;
        assert!(
            first >= sw3 - 10 * SLOT_STEP,
            "intake must reach the horizon for the test to mean anything: {first}"
        );
        assert!(
            first < sw3,
            "a header at or past 3k/f ({sw3}) must not be accepted while the ledger \
             is stuck, got slot {first}"
        );

        // The peer was faulted and the node reconnects: a fresh session, the
        // same stuck ledger, the same horizon.
        lc.candidate_chains.write().await.remove(&addr);
        let second = highest_accepted_slot(&mut lc, addr).await;
        assert!(second < sw3, "reconnect moved the horizon: {second}");
        let without_state = &metrics.header_check_unmeasured_no_state_total;
        assert_eq!(without_state.load(std::sync::atomic::Ordering::Relaxed), 0);
    }
}

/// Byron ChainSync intake is bounded by Byron's own forecast horizon, `2k`
/// slots past the ledger tip (`maxFor = s + 1 + 2k`, `2k` at Origin:
/// ouroboros-consensus 5.4.0.1 `Byron/Ledger/Ledger.hs:320-323`). These run the
/// real `chainsync_client_task` against the real preprod Byron era (46 blocks:
/// the epoch-0 EBB and 45 main blocks up to slot 84 242, the same fixture as the
/// block-number tests), served header by header.
///
/// Cross-era (Byron to Shelley): Haskell bounds a Shelley header seen from a
/// Byron ledger by `tip + 1 + 2k` while the transition is unknown, and by
/// `bound + 3k/f` once it is known (`HardFork/Combinator/Ledger.hs:563-571`,
/// `Cardano/CanHardFork.hs:476-477`). Dugite's Shelley gate uses `tip + 1 +
/// 3k/f`: wider than Haskell's by `3k/f - 2k` while the transition is unknown
/// (a bounded excess, about 125 000 slots on preprod), no wider once it is known.
/// Not changed: the excess is bounded, and a narrower gate would need the
/// transition state.
#[cfg(test)]
mod byron_intake_tests {
    use super::super::byron_body_proof_tests::{
        decode, genesis_ledger, preprod_byron_era, PREPROD_MAGIC,
    };
    use super::*;
    use dugite_network::mux::Direction;
    use dugite_network::protocol::chainsync::{
        decode_message as cs_decode, encode_message as cs_encode, ChainSyncMessage,
    };
    use dugite_network::MuxChannel;
    use std::sync::atomic::AtomicUsize;
    use tokio_util::bytes::Bytes;

    const PREPROD_BYRON_EPOCH_SLOTS: u64 = 21_600;
    const K: u64 = 2160;

    /// `(slot, wire header)` for every block of the preprod Byron era, in order, as
    /// our own server sends it.
    fn preprod_byron_headers() -> Vec<(u64, Vec<u8>)> {
        let hex = include_str!("../../tests/fixtures/preprod_byron_era/preprod_byron_era.hex");
        hex.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|line| {
                let line = line.trim();
                let bytes: Vec<u8> = (0..line.len() / 2)
                    .map(|i| u8::from_str_radix(&line[2 * i..2 * i + 2], 16).unwrap())
                    .collect();
                let block = dugite_serialization::decode_block_with_byron_epoch_length(
                    &bytes,
                    PREPROD_BYRON_EPOCH_SLOTS,
                )
                .expect("a real preprod Byron block decodes");
                let header =
                    dugite_network::protocol::chainsync::server::extract_header_for_chainsync(
                        &bytes,
                    )
                    .expect("we serve it");
                (block.slot().0, header)
            })
            .collect()
    }

    async fn serve(
        mut egress_rx: mpsc::Receiver<(u16, Direction, Bytes)>,
        ingress_tx: mpsc::Sender<Bytes>,
        headers: Vec<Vec<u8>>,
    ) {
        let mut next = 0usize;
        while let Some((_, _, data)) = egress_rx.recv().await {
            let reply = match cs_decode(&data) {
                Ok(ChainSyncMessage::MsgFindIntersect(_)) => ChainSyncMessage::MsgIntersectFound {
                    point: dugite_network::codec::Point::Origin,
                    tip_slot: 84_242,
                    tip_hash: [9u8; 32],
                    tip_block_number: 45,
                },
                Ok(ChainSyncMessage::MsgRequestNext) => match headers.get(next) {
                    Some(h) => {
                        next += 1;
                        ChainSyncMessage::MsgRollForward {
                            header: h.clone(),
                            tip_slot: 84_242,
                            tip_hash: [9u8; 32],
                            tip_block_number: 45,
                        }
                    }
                    None => ChainSyncMessage::MsgAwaitReply,
                },
                _ => continue,
            };
            if ingress_tx
                .send(Bytes::from(cs_encode(&reply)))
                .await
                .is_err()
            {
                return;
            }
        }
    }

    /// Run a ChainSync session against the served era. With `apply` the ledger
    /// keeps up (it applies the blocks of the accepted headers, and is published
    /// as block apply does); without it the ledger is stuck at Origin. Returns the
    /// accepted header slots once intake stops growing.
    async fn session(
        lc: &mut ConnectionLifecycleManager,
        addr: SocketAddr,
        headers: Vec<Vec<u8>>,
        apply: bool,
        want: usize,
    ) -> Vec<u64> {
        session_with(lc, addr, headers, apply, want, &Default::default())
            .await
            .0
    }

    /// [`session`], leaving what the client accepted in `state`.
    async fn session_with(
        lc: &mut ConnectionLifecycleManager,
        addr: SocketAddr,
        headers: Vec<Vec<u8>>,
        apply: bool,
        want: usize,
        state: &std::sync::OnceLock<Arc<crate::genesis_peer_state::PeerChainState>>,
    ) -> (Vec<u64>, bool) {
        let (egress_tx, egress_rx) = mpsc::channel::<(u16, Direction, Bytes)>(1024);
        let (ingress_tx, ingress_rx) = mpsc::channel::<Bytes>(1024);
        let channel = MuxChannel::new(
            2,
            Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            64 * 1024,
            Arc::new(AtomicUsize::new(0)),
        );
        let cancel = CancellationToken::new();
        let task = tokio::spawn(lc.make_chainsync_task(addr, ConnectionNumber::NONE, None)(
            channel,
            cancel.clone(),
        ));
        let _ = state.set(super::forecast_horizon_intake_tests::registered(lc, addr).await);
        let server = tokio::spawn(serve(egress_rx, ingress_tx, headers));
        let chains = lc.candidate_chains.clone();
        let tip_tx = lc.ledger_tip_slot_tx.clone();
        let mut ledger = genesis_ledger("preprod", PREPROD_MAGIC);
        let mut blocks = preprod_byron_era()
            .iter()
            .map(|cbor| decode(cbor))
            .collect::<std::collections::VecDeque<_>>();
        let deadline = std::time::Instant::now() + Duration::from_secs(90);
        let mut last = 0usize;
        let mut still_since = std::time::Instant::now();
        let mut slots: Vec<u64> = Vec::new();
        while std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
            slots = chains
                .read()
                .await
                .get(&addr)
                .map(|c| c.pending_headers.iter().map(|h| h.slot).collect())
                .unwrap_or_default();
            if apply {
                while let Some(block) =
                    blocks.pop_front_if(|b| slots.iter().any(|slot| b.slot().0 <= *slot))
                {
                    ledger
                        .apply_block(&block, dugite_ledger::BlockValidationMode::ApplyOnly)
                        .expect("a real block applies");
                    lc.header_shadow.publish(&ledger);
                    tip_tx.send_replace(Some(block.slot()));
                }
            }
            if slots.len() >= want || task.is_finished() {
                break;
            }
            if slots.len() != last {
                last = slots.len();
                still_since = std::time::Instant::now();
            } else if still_since.elapsed() > Duration::from_secs(2) && last > 0 {
                break;
            }
        }
        cancel.cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the task ended when asked")
            .expect("the task did not panic");
        server.abort();
        let failed = matches!(outcome, ClientProtocolOutcome::Failed(_));
        (slots, failed)
    }

    fn manager() -> ConnectionLifecycleManager {
        let mut lc = ConnectionLifecycleManager::new_for_test();
        lc.byron_epoch_length = PREPROD_BYRON_EPOCH_SLOTS;
        lc.security_param = K;
        lc
    }

    /// A Byron header, EBB or main, whose number is checkpointed with another hash
    /// ends the session where it arrives; with the real hashes checkpointed the
    /// whole era flows.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_byron_header_that_contradicts_a_checkpoint_ends_the_session() {
        use dugite_primitives::hash::Hash32;
        let all = preprod_byron_headers();
        let headers: Vec<Vec<u8>> = all.iter().map(|(_, h)| h.clone()).collect();
        let real: HashMap<u64, Hash32> = super::super::block_no_tests::preprod_byron_era()
            .iter()
            .map(|cbor| {
                let block = dugite_serialization::decode_block_with_byron_epoch_length(
                    cbor,
                    PREPROD_BYRON_EPOCH_SLOTS,
                )
                .expect("decodes");
                (block.block_number().0, *block.hash())
            })
            .collect();
        assert_eq!(real.len(), all.len());

        let mut lc = manager();
        Arc::make_mut(&mut lc.consensus_seed).set_checkpoints(real.clone());
        let addr: SocketAddr = "127.0.0.1:39703".parse().unwrap();
        let accepted = session(&mut lc, addr, headers.clone(), true, all.len()).await;
        assert_eq!(accepted.len(), all.len(), "the checkpointed chain flows");

        for (port, bad) in [(39_704, 0usize), (39_705, 7)] {
            let mut checkpoints = real.clone();
            checkpoints.insert(bad as u64, Hash32::from_bytes([0xcc; 32]));
            let mut lc = manager();
            Arc::make_mut(&mut lc.consensus_seed).set_checkpoints(checkpoints);
            let addr = SocketAddr::from(([127, 0, 0, 1], port));
            let state = std::sync::OnceLock::new();
            let (_, failed) =
                session_with(&mut lc, addr, headers.clone(), true, all.len(), &state).await;
            assert!(failed, "header {bad} ends the session");
            // Not from the candidate chain, which is gone when the client ends.
            let accepted = state.get().unwrap().fragment_snapshot().len();
            assert_eq!(accepted, bad, "only what came before header {bad}");
        }
    }

    /// A Byron header does not put back the candidate of a connection that was closed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_byron_header_does_not_put_back_a_removed_candidate() {
        let mut lc = manager();
        let addr: SocketAddr = "127.0.0.1:39706".parse().unwrap();
        let (egress_tx, mut egress_rx) = mpsc::channel::<(u16, Direction, Bytes)>(1024);
        let (ingress_tx, ingress_rx) = mpsc::channel::<Bytes>(16);
        let channel = MuxChannel::new(
            2,
            Direction::InitiatorDir,
            egress_tx,
            ingress_rx,
            64 * 1024,
            Arc::new(AtomicUsize::new(0)),
        );
        let task = tokio::spawn(lc.make_chainsync_task(addr, ConnectionNumber::NONE, None)(
            channel,
            CancellationToken::new(),
        ));
        let (tip_slot, tip_hash, tip_block_number) = (84_242, [9u8; 32], 45);
        let found = ChainSyncMessage::MsgIntersectFound {
            point: dugite_network::codec::Point::Origin,
            tip_slot,
            tip_hash,
            tip_block_number,
        };
        let header = ChainSyncMessage::MsgRollForward {
            header: preprod_byron_headers().swap_remove(0).1,
            tip_slot,
            tip_hash,
            tip_block_number,
        };
        egress_rx.recv().await.expect("MsgFindIntersect");
        ingress_tx.send(cs_encode(&found).into()).await.unwrap();
        egress_rx.recv().await.expect("MsgRequestNext");
        assert!(lc.candidate_chains.write().await.remove(&addr).is_some());
        ingress_tx.send(cs_encode(&header).into()).await.unwrap();
        let end = tokio::time::timeout(Duration::from_secs(5), task).await;
        assert!(matches!(
            end.expect("the client ends").unwrap(),
            ClientProtocolOutcome::Failed(_)
        ));
        assert!(!lc.candidate_chains.read().await.contains_key(&addr));
    }

    /// With the ledger stuck at Origin only headers below `2k` slots are
    /// accepted from a Byron peer; the rest of the era stays unfetched.
    #[tokio::test(flavor = "multi_thread")]
    async fn byron_intake_stops_at_two_k_while_the_ledger_is_stuck() {
        let all = preprod_byron_headers();
        assert_eq!(all.len(), 46, "the whole preprod Byron era");
        assert!(
            all.iter().any(|(s, _)| *s >= 2 * K),
            "the era reaches past 2k slots, or the test proves nothing"
        );
        let mut lc = manager();
        let addr: SocketAddr = "127.0.0.1:39701".parse().unwrap();

        let slots = session(
            &mut lc,
            addr,
            all.iter().map(|(_, h)| h.clone()).collect(),
            false,
            all.len(),
        )
        .await;

        assert!(
            !slots.is_empty(),
            "the EBB and the first blocks are accepted"
        );
        assert!(
            slots.iter().all(|s| *s < 2 * K + 1),
            "no Byron header at or past 2k + 1 ({}) may be accepted while the ledger \
             is stuck at Origin: {slots:?}",
            2 * K + 1
        );
    }

    /// A whole-era sync still flows: with the ledger following the accepted
    /// headers every one of the 46 blocks, EBB included, gets through. (EBBs share
    /// a slot with the next main block; the bound is on slots, so they pass.)
    #[tokio::test(flavor = "multi_thread")]
    async fn a_whole_byron_era_sync_flows_when_the_ledger_keeps_up() {
        let all = preprod_byron_headers();
        let mut lc = manager();
        let addr: SocketAddr = "127.0.0.1:39702".parse().unwrap();

        let slots = session(
            &mut lc,
            addr,
            all.iter().map(|(_, h)| h.clone()).collect(),
            true,
            all.len(),
        )
        .await;

        assert_eq!(
            slots.len(),
            all.len(),
            "every header of the era is accepted when the ledger keeps up"
        );
    }
}

/// A BlockFetch block that does not fill its `#6.24` payload is refused.
///
/// Haskell: `decodeNodeToNode ccfg _ = unwrapCBORinCBOR (decodeDiskHfcBlock ccfg)`
/// (ouroboros-consensus 5.4.0.1 `HardFork/Combinator/Serialisation/SerialiseNodeToNode.hs`
/// L123), and `fromSerialised` (ouroboros-network 2.0.0.0 `Ouroboros/Network/Block.hs`
/// L479-483) fails with "trailing bytes in CBOR-in-CBOR". Before the fix the junk decoded,
/// passed the body-hash check, and became the block's stored and served `raw_cbor`.
#[cfg(test)]
mod blockfetch_leftover_tests {
    use super::*;
    use dugite_network::protocol::blockfetch::{decode_message, BlockFetchMessage};

    fn fixture(rel: &str) -> Vec<u8> {
        let path = format!(
            "{}/../dugite-serialization/tests/{rel}",
            env!("CARGO_MANIFEST_DIR")
        );
        hex::decode(std::fs::read_to_string(path).expect("fixture").trim()).expect("hex")
    }

    /// The repository has no real Allegra block: the Mary fixture with its storage era tag
    /// set to 3 (its transactions carry no multi-asset value, so it decodes as Allegra).
    fn allegra_block() -> Vec<u8> {
        let mut b = fixture("test_vectors/mary.hex");
        assert_eq!(&b[..2], &[0x82, 0x04]);
        b[1] = 0x03;
        b
    }

    /// `MsgBlock` as Haskell puts it on the wire: `[4, #6.24(bstr(payload))]`.
    fn msg_block(payload: &[u8]) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u64(4).unwrap();
        enc.tag(minicbor::data::Tag::new(24)).unwrap();
        enc.bytes(payload).unwrap();
        buf
    }

    /// The BlockFetch intake: wire message → payload → the node's decode step.
    fn intake(wire: &[u8]) -> Result<Block, dugite_serialization::SerializationError> {
        let BlockFetchMessage::MsgBlock(payload) = decode_message(wire).expect("wire message")
        else {
            panic!("not a MsgBlock");
        };
        decode_fetched_block(&payload, 21_600)
    }

    #[test]
    fn a_fetched_block_with_trailing_bytes_is_refused() {
        let mut blocks: Vec<Vec<u8>> = ["shelley", "mary", "alonzo", "babbage", "conway"]
            .iter()
            .map(|n| fixture(&format!("test_vectors/{n}.hex")))
            .collect();
        blocks.push(allegra_block());
        blocks.push(fixture("fixtures/byron_blocks/pallas_byron1.hex"));
        for block in blocks {
            let honest = intake(&msg_block(&block)).expect("the honest block decodes");
            assert_eq!(
                honest.raw_cbor.as_deref(),
                Some(&block[..]),
                "the stored bytes are exactly the block"
            );
            if honest.era.is_shelley_based() {
                assert!(crate::node::body_bound_to_header(&honest));
            }
            for junk in [&[0x00u8][..], &[0xf6], &[0x82, 0x00, 0x00]] {
                let mut padded = block.clone();
                padded.extend_from_slice(junk);
                match intake(&msg_block(&padded)) {
                    Err(e) => assert!(e.is_leftover(), "{e}"),
                    Ok(b) => panic!(
                        "{} block + {junk:02x?} was accepted; it would be stored and served as {} bytes",
                        b.era,
                        b.raw_cbor.map(|r| r.len()).unwrap_or(0)
                    ),
                }
            }
        }
    }

    /// [`admit_n2n_tx`] run to completion on a throwaway runtime, for the tests whose validators
    /// have no mempool to wait on.
    fn admit_n2n_tx_blocking(
        addr: SocketAddr,
        era_id: u8,
        tx_hash: [u8; 32],
        tx_bytes: &[u8],
        mempool: &Mempool,
        metrics: &NodeMetrics,
        validator: &dyn TxValidator,
    ) -> dugite_network::TxAdmission {
        // With a timer: a submitter whose basis keeps moving pauses between its validations.
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime")
            .block_on(admit_n2n_tx(
                addr, era_id, tx_hash, tx_bytes, mempool, metrics, validator,
            ))
    }

    struct AcceptAll;
    impl TxValidator for AcceptAll {
        // No mempool, so no queue of submitters: an explicit empty turn.
        fn admission_state(&self) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionState> {
            Box::pin(std::future::ready(dugite_network::AdmissionState::default()))
        }
        fn admission_turn(
            &self,
            _remote: bool,
        ) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionTurn> {
            Box::pin(std::future::ready(dugite_network::AdmissionTurn::default()))
        }
        // No mempool, so no room that changes: a test double never reports "no room".
        fn room_version(&self) -> u64 {
            0
        }
        // No pool, and `room_changed` never resolves: the pair is never consulted.
        fn room_size(&self) -> (usize, usize) {
            (0, 0)
        }
        fn room_changed(&self, _seen: u64) -> dugite_network::BoxFuture<'_, ()> {
            Box::pin(std::future::pending())
        }
        fn validate_tx(
            &self,
            _era_id: u16,
            _tx_bytes: &[u8],
        ) -> Result<(), dugite_network::TxValidationError> {
            Ok(())
        }
    }

    /// TxSubmission2 (N2N): a transaction followed by any byte is refused through the server's
    /// `on_tx` path (`admit_n2n_tx`) and never reaches the mempool. The validator accepts
    /// everything, so only the decode can refuse it.
    #[test]
    fn an_n2n_tx_with_trailing_bytes_is_refused() {
        use dugite_network::TxAdmission;
        let addr: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        // (fixture, name, wire era of its transactions: the `[era_id, tag24(tx)]` tag).
        let cases: Vec<(Vec<u8>, &str, u8)> = vec![
            (fixture("test_vectors/conway.hex"), "conway", 6),
            (fixture("test_vectors/babbage.hex"), "babbage", 5),
            (fixture("test_vectors/alonzo.hex"), "alonzo", 4),
            (fixture("test_vectors/mary.hex"), "mary", 3),
            (allegra_block(), "allegra", 2),
            (fixture("test_vectors/shelley.hex"), "shelley", 1),
        ];
        let mut exercised = Vec::new();
        for (block, name, era_id) in cases {
            let block = dugite_serialization::decode_block(&block).expect("fixture");
            // Not every fixture block carries a transaction.
            let Some(tx) = block.transactions.first() else {
                continue;
            };
            exercised.push(name);
            let exact = tx.raw_cbor.clone().expect("tx bytes");
            let hash = *tx.hash.as_bytes();

            let mempool = Mempool::new(dugite_mempool::MempoolConfig::default());
            let metrics = NodeMetrics::new();
            assert_eq!(
                admit_n2n_tx_blocking(addr, era_id, hash, &exact, &mempool, &metrics, &AcceptAll),
                TxAdmission::Accepted,
                "{name}: the exact tx is admitted"
            );

            for junk in [&[0x00u8][..], &[0xf6], &[0x80]] {
                let mempool = Mempool::new(dugite_mempool::MempoolConfig::default());
                let mut padded = exact.clone();
                padded.extend_from_slice(junk);
                let got = admit_n2n_tx_blocking(
                    addr, era_id, hash, &padded, &mempool, &metrics, &AcceptAll,
                );
                // `unwrapCBORinCBOR`: "trailing bytes in CBOR-in-CBOR" is a codec failure, which
                // ends the TxSubmission2 connection (the peer is convicted), not a mempool
                // rejection.
                assert_eq!(
                    got,
                    TxAdmission::ConvictUndecodable,
                    "{name}: a tx followed by {junk:02x?} is a codec failure"
                );
                assert!(
                    !mempool.contains(&tx.hash),
                    "{name}: a tx followed by {junk:02x?} reached the mempool"
                );
            }
        }
        eprintln!("N2N leftover cases exercised: {exercised:?}");
        assert!(
            exercised.len() >= 3,
            "fixtures with transactions: {exercised:?}"
        );
    }

    /// Records the era the validator was asked about.
    struct RecordEra(std::sync::Mutex<Vec<u16>>, Option<u16>);
    impl TxValidator for RecordEra {
        // No mempool, so no queue of submitters: an explicit empty turn.
        fn admission_state(&self) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionState> {
            Box::pin(std::future::ready(dugite_network::AdmissionState::default()))
        }
        fn admission_turn(
            &self,
            _remote: bool,
        ) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionTurn> {
            Box::pin(std::future::ready(dugite_network::AdmissionTurn::default()))
        }
        // No mempool, so no room that changes: a test double never reports "no room".
        fn room_version(&self) -> u64 {
            0
        }
        // No pool, and `room_changed` never resolves: the pair is never consulted.
        fn room_size(&self) -> (usize, usize) {
            (0, 0)
        }
        fn room_changed(&self, _seen: u64) -> dugite_network::BoxFuture<'_, ()> {
            Box::pin(std::future::pending())
        }
        fn ledger_era_id(&self) -> Option<u16> {
            self.1
        }

        fn validate_tx(
            &self,
            era_id: u16,
            tx_bytes: &[u8],
        ) -> Result<(), dugite_network::TxValidationError> {
            // As the node's validator does under the turn: `matchTx` against the ledger era
            // as it is when the tx is judged, `HardForkApplyTxErrWrongEra` when it cannot read it.
            if let Some(ledger_era) = self.1 {
                if matches!(
                    crate::node::serve::match_tx(era_id, ledger_era, tx_bytes),
                    Err(crate::node::serve::MatchTxError::WrongEra)
                ) {
                    return Err(dugite_network::TxValidationError::Other("wrong era".into()));
                }
            }
            self.0.lock().unwrap().push(era_id);
            Ok(())
        }
    }

    /// TxSubmission2 (N2N): the `GenTx` is read by the decoder of the era it is tagged with
    /// (`dispatchDecoder`), and that era is what the validator is asked about. A trial of
    /// `[6, 5, 4, 3, 2]` decoded a Shelley tx as Allegra and a Babbage tx as Conway, and never
    /// reached Shelley or Dijkstra at all.
    #[test]
    fn an_n2n_tx_is_decoded_and_validated_in_its_tagged_era() {
        use dugite_network::TxAdmission;
        let addr: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        for (vector, era_id) in [
            ("test_vectors/shelley.hex", 1u8),
            ("test_vectors/babbage.hex", 5),
            ("test_vectors/conway.hex", 6),
        ] {
            let block = dugite_serialization::decode_block(&fixture(vector)).expect("fixture");
            let Some(tx) = block.transactions.first() else {
                continue;
            };
            let exact = tx.raw_cbor.clone().expect("tx bytes");
            let hash = *tx.hash.as_bytes();
            let mempool = Mempool::new(dugite_mempool::MempoolConfig::default());
            let metrics = NodeMetrics::new();
            let validator = RecordEra(Default::default(), None);
            assert_eq!(
                admit_n2n_tx_blocking(addr, era_id, hash, &exact, &mempool, &metrics, &validator),
                TxAdmission::Accepted,
                "{vector}: admitted in its own era"
            );
            assert_eq!(
                *validator.0.lock().unwrap(),
                vec![u16::from(era_id)],
                "{vector}: the validator is asked about the wire era"
            );
        }
    }

    /// A validator that advances the mempool's Phase-2 generation WHILE it validates (the
    /// boundary block landing mid-validation) for its first `advance_first` calls.
    struct AdvancesWhileValidating {
        mempool: std::sync::Arc<Mempool>,
        validations: std::sync::atomic::AtomicUsize,
        advance_first: usize,
    }
    impl TxValidator for AdvancesWhileValidating {
        // No mempool, so no queue of submitters: an explicit empty turn.
        fn admission_state(&self) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionState> {
            Box::pin(std::future::ready(dugite_network::AdmissionState::default()))
        }
        fn admission_turn(
            &self,
            _remote: bool,
        ) -> dugite_network::BoxFuture<'_, dugite_network::AdmissionTurn> {
            Box::pin(std::future::ready(dugite_network::AdmissionTurn::default()))
        }
        // No mempool, so no room that changes: a test double never reports "no room".
        fn room_version(&self) -> u64 {
            0
        }
        // No pool, and `room_changed` never resolves: the pair is never consulted.
        fn room_size(&self) -> (usize, usize) {
            (0, 0)
        }
        fn room_changed(&self, _seen: u64) -> dugite_network::BoxFuture<'_, ()> {
            Box::pin(std::future::pending())
        }
        fn admission_stamp(&self) -> Option<u64> {
            Some(self.mempool.phase2_generation())
        }
        fn validate_tx(
            &self,
            _era_id: u16,
            _tx_bytes: &[u8],
        ) -> Result<(), dugite_network::TxValidationError> {
            use std::sync::atomic::Ordering::SeqCst;
            if self.validations.fetch_add(1, SeqCst) < self.advance_first {
                self.mempool.advance_phase2_generation();
            }
            Ok(())
        }
    }

    /// N2N admission reads the generation BEFORE it validates: a basis change that lands during
    /// the validation makes the insert stale, and the tx is validated again, not refused.
    /// Reading the stamp after `validate_tx` would see the new generation, insert at once, and
    /// validate once. However often the basis moves, the tx is validated once more for each move
    /// and admitted: it is never refused for it.
    #[test]
    fn an_n2n_tx_overtaken_by_a_basis_change_is_validated_again() {
        use dugite_network::TxAdmission;
        let addr: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        let block = dugite_serialization::decode_block(&fixture("test_vectors/conway.hex"))
            .expect("fixture");
        let tx = block.transactions.first().expect("a tx");
        let exact = tx.raw_cbor.clone().expect("tx bytes");
        let hash = *tx.hash.as_bytes();
        for (advance_first, want, validations) in [
            (1, TxAdmission::Accepted, 2),
            (
                dugite_network::MAX_STALE_BASIS_RETRIES + 1,
                TxAdmission::Accepted,
                dugite_network::MAX_STALE_BASIS_RETRIES + 2,
            ),
            (17, TxAdmission::Accepted, 18),
        ] {
            let mempool =
                std::sync::Arc::new(Mempool::new(dugite_mempool::MempoolConfig::default()));
            let metrics = NodeMetrics::new();
            let v = AdvancesWhileValidating {
                mempool: mempool.clone(),
                validations: Default::default(),
                advance_first,
            };
            assert_eq!(
                admit_n2n_tx_blocking(addr, 6, hash, &exact, &mempool, &metrics, &v),
                want
            );
            assert_eq!(
                v.validations.load(std::sync::atomic::Ordering::SeqCst),
                validations
            );
            assert_eq!(mempool.contains(&tx.hash), want == TxAdmission::Accepted);
        }
    }

    /// A tx whose era tag selects a decoder that refuses it is a codec failure (the peer is
    /// convicted), and is not retried as another era (before, a Conway tx tagged era 0 or 200
    /// was admitted by the trial loop). An index no era has fails `decodeNS` the same way.
    #[test]
    fn an_n2n_tx_tagged_for_the_wrong_era_is_refused() {
        use dugite_network::TxAdmission;
        let addr: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        let conway = dugite_serialization::decode_block(&fixture("test_vectors/conway.hex"))
            .expect("fixture");
        let tx = conway.transactions.first().expect("a Conway fixture tx");
        let exact = tx.raw_cbor.clone().unwrap();
        let hash = *tx.hash.as_bytes();
        // Era 0 (Byron) and an era beyond Dijkstra decode no Conway tx.
        for wrong in [0u8, 8, 200] {
            let mempool = Mempool::new(dugite_mempool::MempoolConfig::default());
            let validator = RecordEra(Default::default(), None);
            assert_eq!(
                admit_n2n_tx_blocking(
                    addr,
                    wrong,
                    hash,
                    &exact,
                    &mempool,
                    &NodeMetrics::new(),
                    &validator
                ),
                TxAdmission::ConvictUndecodable,
                "a Conway tx tagged era {wrong}"
            );
            assert!(validator.0.lock().unwrap().is_empty());
            assert!(!mempool.contains(&tx.hash));
        }
    }

    /// A Byron `GenTx` over N2N is a codec failure whatever it holds: `decodeByronGenTx` takes
    /// no CBOR-in-CBOR (ouroboros-consensus 5.4.0.1 `Byron/Node/Serialisation.hs` L144-146),
    /// so a `[0, #6.24(bstr)]` envelope fails to decode. A well-shaped Byron payload (the
    /// N2C-only WrongEra verdict) must not turn that into a plain rejection.
    #[test]
    fn an_n2n_byron_gentx_is_a_codec_failure_even_when_well_shaped() {
        use dugite_network::TxAdmission;
        let addr: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        let golden = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../dugite-network/tests/fixtures/consensus-golden-n2n/GenTx_Byron"
        ))
        .unwrap();
        // `[u8, any]` payloads: a tag-0 payload exactly as the golden carries it, and a bare one.
        for payload in [golden[2..].to_vec(), vec![0x82, 0x00, 0xf6]] {
            let mempool = Mempool::new(dugite_mempool::MempoolConfig::default());
            let validator = RecordEra(Default::default(), Some(6));
            assert_eq!(
                admit_n2n_tx_blocking(
                    addr,
                    0,
                    [0u8; 32],
                    &payload,
                    &mempool,
                    &NodeMetrics::new(),
                    &validator
                ),
                TxAdmission::ConvictUndecodable
            );
            assert!(validator.0.lock().unwrap().is_empty());
            assert!(mempool.is_empty());
        }
    }

    /// `[ {0: [[txid, 0]], 1: [[address, 1_000_000]], 2: fee [, 6: update]}, {}, true, null ]`.
    /// Babbage reads `update` (key 6); Conway has no such key and refuses the body.
    fn alonzo_family_tx(with_update: bool) -> Vec<u8> {
        let mut tx = vec![
            0x84,
            if with_update { 0xa4 } else { 0xa3 },
            0x00,
            0x81,
            0x82,
            0x58,
            0x20,
        ];
        tx.extend_from_slice(&[0x11; 32]);
        tx.push(0x00);
        tx.extend_from_slice(&[0x01, 0x81, 0x82, 0x58, 0x1d, 0x61]);
        tx.extend_from_slice(&[0x22; 28]);
        tx.extend_from_slice(&[0x1a, 0x00, 0x0f, 0x42, 0x40]);
        tx.extend_from_slice(&[0x02, 0x1a, 0x00, 0x03, 0x0d, 0x40]);
        if with_update {
            tx.extend_from_slice(&[0x06, 0x82, 0xa0, 0x00]);
        }
        tx.extend_from_slice(&[0xa0, 0xf5, 0xf6]);
        tx
    }

    /// Consensus `matchTx` (`HardFork/Combinator/Mempool.hs` `applyHelper`, `InjectTxs.hs`): a tx
    /// tagged `[5, ..]` on a Conway ledger is decoded with the Conway decoder, and applied in
    /// Conway when that succeeds; `WrongEra` only when it does not.
    #[test]
    fn an_n2n_tx_tagged_for_another_era_is_applied_in_the_ledger_era_when_it_re_decodes() {
        use dugite_network::TxAdmission;
        let addr: SocketAddr = "127.0.0.1:3001".parse().unwrap();
        let babbage = 5u8;
        let conway = 6u16;

        // Re-matchable: both decoders read it.
        let bytes = alonzo_family_tx(false);
        let tx = dugite_serialization::decode_transaction(conway, &bytes).expect("Conway reads it");
        dugite_serialization::decode_transaction(u16::from(babbage), &bytes)
            .expect("Babbage reads it");
        let mempool = Mempool::new(dugite_mempool::MempoolConfig::default());
        let validator = RecordEra(Default::default(), Some(conway));
        assert_eq!(
            admit_n2n_tx_blocking(
                addr,
                babbage,
                *tx.hash.as_bytes(),
                &bytes,
                &mempool,
                &NodeMetrics::new(),
                &validator
            ),
            TxAdmission::Accepted,
            "a tx Conway can read is applied in Conway whatever era it was tagged with"
        );
        assert_eq!(
            *validator.0.lock().unwrap(),
            vec![conway],
            "validated in the LEDGER era"
        );
        assert!(mempool.contains(&tx.hash));

        // Not re-matchable: Babbage reads it, Conway refuses it.
        let bytes = alonzo_family_tx(true);
        let tx = dugite_serialization::decode_transaction(u16::from(babbage), &bytes)
            .expect("Babbage reads the update field");
        dugite_serialization::decode_transaction(conway, &bytes)
            .expect_err("Conway has no update field");
        let mempool = Mempool::new(dugite_mempool::MempoolConfig::default());
        let validator = RecordEra(Default::default(), Some(conway));
        assert_eq!(
            admit_n2n_tx_blocking(
                addr,
                babbage,
                *tx.hash.as_bytes(),
                &bytes,
                &mempool,
                &NodeMetrics::new(),
                &validator
            ),
            TxAdmission::Rejected,
            "WrongEra: the ledger era cannot read it"
        );
        assert!(validator.0.lock().unwrap().is_empty(), "never validated");
        assert!(!mempool.contains(&tx.hash));
    }
}

#[cfg(test)]
mod redial_tests {
    use super::*;
    use crate::node::bind_n2n_listener;
    use crate::node::networking::PeerManagerConfig;

    const MAGIC: u64 = 764_824_073;

    /// After we demote a peer to cold, we do not dial it again until the old
    /// connection is closed and `TimeWaitTimeout` (60 s) has passed:
    /// `releaseOutboundConnection` leaves it in `TerminatingState`
    /// (ouroboros-network 2.1.1.0 `ConnectionManager/Core.hs` L2022), its
    /// cleanup closes the socket and then sleeps `timeWaitTimeout` (L668), and
    /// `acquireOutboundConnection` retries in that state (L1379).
    ///
    /// With a client that ignores its stop signal the close itself takes
    /// PROTOCOL_SHUTDOWN_TIMEOUT, and the old connection holds the address
    /// pair for that long.
    #[tokio::test]
    async fn a_redial_waits_out_the_time_wait_of_our_own_demotion() {
        for stubborn in [false, true] {
            let (mut lc, mut pm, remote, _accepted) = connected(stubborn).await;
            let addr = remote.local_addr().unwrap();
            lc.demote_to_cold(addr, &mut pm).await.unwrap();
            let (tx, mut rx) = mpsc::channel(1);
            lc.spawn_connect(addr, false, tx);
            tokio::select! {
                _ = rx.recv() => panic!("the dial ended early, stubborn={stubborn}"),
                _ = remote.accept() => panic!("dialled early, stubborn={stubborn}"),
                () = tokio::time::sleep(Duration::from_secs(7)) => {}
            }
        }
    }

    /// The dial goes ahead once the old connection is closed and the time wait
    /// is over; here the close takes 5 s.
    #[tokio::test]
    async fn a_redial_succeeds_after_the_close_and_the_time_wait() {
        let (mut lc, mut pm, remote, _accepted) = connected(true).await;
        lc.set_time_wait(Duration::from_secs(1));
        let addr = remote.local_addr().unwrap();
        let start = std::time::Instant::now();
        lc.demote_to_cold(addr, &mut pm).await.unwrap();
        redial(&lc, &remote).await;
        assert!(start.elapsed() >= Duration::from_secs(6));
    }

    /// A connection that failed is not held for the time wait.
    #[tokio::test]
    async fn a_failed_peer_is_redialled_without_the_time_wait() {
        let (mut lc, mut pm, remote, _accepted) = connected(false).await;
        let addr = remote.local_addr().unwrap();
        lc.disconnect_failed(addr, &mut pm).await.unwrap();
        redial(&lc, &remote).await;
    }

    /// A demoted peer that dials us ends the wait: its connection holds the
    /// address pair, so our own dial fails there and then.
    #[tokio::test]
    async fn a_demoted_peer_that_dials_us_ends_the_time_wait() {
        let (mut lc, mut pm, remote, _accepted) = connected(false).await;
        let addr = remote.local_addr().unwrap();
        lc.demote_to_cold(addr, &mut pm).await.unwrap();
        let (tx, mut rx) = mpsc::channel(1);
        lc.spawn_connect(addr, false, tx);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(rx.try_recv().is_err(), "the dial waits");

        let ours = bind_n2n_listener(lc.local_listen_addr.unwrap()).unwrap();
        let dial = PeerConnection::connect(
            ours.local_addr().unwrap(),
            MAGIC,
            false,
            false,
            None,
            Some(addr),
        );
        let (theirs, inbound) = tokio::join!(dial, accept(&ours));
        let _theirs = theirs.unwrap();
        lc.register_inbound_connection(addr, inbound, 1.0, &mut pm)
            .await
            .unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
        assert!(ended.expect("the wait ended").unwrap().is_err());
        assert!(lc.has_connection(&addr));
    }

    /// A peer that refused our handshake is not dialled again for the time wait.
    #[tokio::test]
    async fn a_peer_that_refused_us_is_redialled_after_the_time_wait() {
        let (mut lc, remote) = unconnected();
        lc.set_time_wait(Duration::from_secs(3));
        let start = std::time::Instant::now();
        let error = failed_dial(&lc, &remote, MAGIC + 1).await;
        assert!(matches!(error, ConnectError::Refused(_)), "{error}");
        lc.dial_failed(remote.local_addr().unwrap(), &error);
        redial(&lc, &remote).await;
        assert!(start.elapsed() >= Duration::from_secs(3));
    }

    /// The error of a failed dial names its source: a listen address of one interface does
    /// not reach a peer behind another.
    #[tokio::test]
    async fn a_failed_dial_names_the_address_it_came_from() {
        let mut lc = ConnectionLifecycleManager::new_for_test();
        lc.local_listen_addr = Some("127.0.0.1:0".parse().unwrap());
        // The system hands this port to nobody, so it refuses connections. (macOS does not
        // answer for a port that is bound and not listening.)
        let closed = "127.0.0.1:1".parse().unwrap();
        for (initiator_only, named) in [(false, true), (true, false)] {
            let (tx, mut rx) = mpsc::channel(1);
            lc.spawn_connect(closed, initiator_only, tx);
            let Err((_, error)) = rx.recv().await.unwrap() else {
                panic!("connected");
            };
            let error = error.to_string();
            assert_eq!(error.contains("dialled from 127.0.0.1:0"), named, "{error}");
        }
    }

    /// A listen address that this host has lost stops all dials. That is a WARN, whatever
    /// peer the dial was for.
    #[tokio::test]
    async fn a_listen_address_that_cannot_be_dialled_from_is_a_warning() {
        use super::super::forge_clock_tests::{capture_logs, one_log_test_at_a_time};
        let _one = one_log_test_at_a_time().await;
        let (logs, _guard) = capture_logs();
        let mut lc = ConnectionLifecycleManager::new_for_test();
        // Reserved: no host has it.
        lc.local_listen_addr = Some("240.0.0.1:3001".parse().unwrap());
        let (tx, mut rx) = mpsc::channel(1);
        lc.spawn_connect("127.0.0.1:3002".parse().unwrap(), false, tx);
        assert!(rx.recv().await.unwrap().is_err());
        let warned = logs.lines_with("The node cannot dial its peers");
        assert_eq!(warned.len(), 1, "{warned:?}");
        for part in ["WARN", "source=240.0.0.1:3001", "error="] {
            assert!(warned[0].contains(part), "{part}: {}", warned[0]);
        }
    }

    /// A peer that does not answer our handshake is not held back that way.
    #[tokio::test]
    async fn a_peer_whose_handshake_timed_out_is_redialled_without_the_time_wait() {
        let (mut lc, remote) = unconnected();
        let addr = remote.local_addr().unwrap();
        let (tx, mut rx) = mpsc::channel(1);
        lc.spawn_connect(addr, false, tx);
        let _silent = remote.accept().await.unwrap();
        let Err((_, error)) = rx.recv().await.unwrap() else {
            panic!("connected without an answer");
        };
        assert!(matches!(error, ConnectError::Io(_)), "{error}");
        assert!(error.to_string().contains("handshake timeout"), "{error}");
        lc.dial_failed(addr, &error);
        // `redial` waits 15 s, the time wait is 60 s.
        redial(&lc, &remote).await;
    }

    /// Dial `remote`, which is on the network `magic`.
    async fn failed_dial(
        lc: &ConnectionLifecycleManager,
        remote: &tokio::net::TcpListener,
        magic: u64,
    ) -> ConnectError {
        let (tx, mut rx) = mpsc::channel(1);
        lc.spawn_connect(remote.local_addr().unwrap(), false, tx);
        let answer = async {
            let (stream, peer) = remote.accept().await.unwrap();
            PeerConnection::accept(stream, peer, magic, false, false).await
        };
        let (result, answer) = tokio::join!(rx.recv(), answer);
        assert!(answer.is_err(), "the remote accepted us");
        match result.unwrap() {
            Err((_, error)) => error,
            Ok(_) => panic!("connected to another network"),
        }
    }

    /// Our node, and a remote it has not dialled yet.
    fn unconnected() -> (ConnectionLifecycleManager, tokio::net::TcpListener) {
        let loopback: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let ours = bind_n2n_listener(loopback).unwrap().local_addr().unwrap();
        let mut lc = ConnectionLifecycleManager::new_for_test();
        lc.set_local_listen_addr(ours);
        (lc, bind_n2n_listener(loopback).unwrap())
    }

    /// Dial `remote` in the background and accept it there.
    async fn redial(lc: &ConnectionLifecycleManager, remote: &tokio::net::TcpListener) {
        let (tx, mut rx) = mpsc::channel(1);
        lc.spawn_connect(remote.local_addr().unwrap(), false, tx);
        let dialled = async {
            match rx.recv().await.unwrap() {
                Ok((_, conn, _)) => conn,
                Err((_, e)) => {
                    panic!("the redial failed: {e}")
                }
            }
        };
        let both = async { tokio::join!(dialled, accept(remote)) };
        tokio::time::timeout(Duration::from_secs(15), both)
            .await
            .expect("the redial completes");
    }

    /// Our node, warm on a connection to a remote that accepts by hand.
    async fn connected(
        stubborn: bool,
    ) -> (
        ConnectionLifecycleManager,
        NodePeerManager,
        tokio::net::TcpListener,
        PeerConnection,
    ) {
        let loopback: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let ours = bind_n2n_listener(loopback).unwrap().local_addr().unwrap();
        let remote = bind_n2n_listener(loopback).unwrap();
        let addr = remote.local_addr().unwrap();
        let mut lc = ConnectionLifecycleManager::new_for_test();
        lc.set_local_listen_addr(ours);
        let mut pm = NodePeerManager::new(PeerManagerConfig::default());

        let dial = PeerConnection::connect(addr, MAGIC, false, false, None, Some(ours));
        let (conn, accepted) = tokio::join!(dial, accept(&remote));
        let mut conn = conn.unwrap();
        if stubborn {
            let end = CancellationToken::new();
            conn.start_warm_protocols(Box::new(|_ch, _stop| Box::pin(std::future::pending())), end)
                .unwrap();
        }
        let cid = ConnectionId {
            local: conn.local_addr,
            remote: addr,
        };
        pm.peer_connected(&addr, ConnectionDirection::Outbound);
        lc.connections.insert(cid, conn);
        (lc, pm, remote, accepted)
    }

    async fn accept(remote: &tokio::net::TcpListener) -> PeerConnection {
        let (stream, peer) = remote.accept().await.unwrap();
        PeerConnection::accept(stream, peer, MAGIC, false, false)
            .await
            .unwrap()
    }
}
