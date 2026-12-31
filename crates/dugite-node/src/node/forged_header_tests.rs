//! A peer without keys next to an honest peer, in Genesis mode (#1924).
//!
//! Both peers run the real ChainSync client task against one node, and the real
//! Genesis governor (`run_gsm_actor`) judges the candidate fragments the two
//! tasks build. The honest peer serves headers signed by the pool for the slots
//! it won. The forger serves a header for every slot, naming the same pool's
//! PUBLIC keys, with invented proofs and signatures.
//!
//! cardano-node validates a header in full before it enters the candidate
//! fragment (`checkValid`, ouroboros-consensus 5.5.0.0
//! `MiniProtocol/ChainSync/Client.hs` L1900-1970) and disconnects on failure
//! (`HeaderError`), so there the forger is gone at its first header and never
//! takes part in the density comparison.
//!
//! So it is here ([`super::super::header_shadow`]).

use super::super::era_tag_tests::{wire_block_no, Harness};
use super::super::header_shadow::Finding;
use super::super::vrf_output_tests::{conway_wire_header, signed_block};
use super::*;
use crate::gsm::{GddAction, GenesisSyncState, GsmConfig, GsmEvent, GsmSnapshot};
use dugite_consensus::loe::LoeState;
use dugite_network::mux::Direction;
use dugite_network::protocol::chainsync::{
    decode_message as cs_decode, encode_message as cs_encode, ChainSyncMessage,
};
use dugite_network::MuxChannel;
use dugite_primitives::block::{BlockHeader, OperationalCert, Point, ProtocolVersion, VrfOutput};
use dugite_primitives::era::Era;
use dugite_primitives::hash::Hash32;
use dugite_primitives::time::SlotNo;
use std::sync::atomic::AtomicUsize;
use tokio_util::bytes::Bytes;

/// Security parameter: the forecast range and the Genesis window are
/// `3k/f = 90` slots (f = 1/2).
const K: u64 = 15;
const WINDOW: u64 = 3 * K * 2;
const CONWAY: (Era, u64, u8) = (Era::Conway, 10, 7);

type Served = Vec<(u64, [u8; 32], Vec<u8>)>;

/// The tip of an empty chain.
const ORIGIN: (u64, Hash32) = (0, Hash32::ZERO);

/// `(slot, hash, wire header)` of a storage block.
fn served(h: &Harness, cbor: &[u8]) -> (u64, [u8; 32], Vec<u8>) {
    let block = h.decode(cbor).expect("decodes");
    (
        block.slot().0,
        *block.hash().as_bytes(),
        conway_wire_header(cbor),
    )
}

/// Whether the harness pool, with all of the stake, wins with this output.
fn wins(output: &[u8]) -> bool {
    let value = dugite_consensus::slot_leader::vrf_leader_value(output);
    dugite_crypto::vrf::check_leader_value_full_rational(&value, 1, 1, 1, 2)
}

/// One applied block near the end of epoch 0: the headers served on top of it are
/// almost all in epoch 1, which our ledger has a snapshot for.
async fn late_tip(h: &mut Harness) -> (u64, Hash32) {
    let mut first = None;
    for slot in 90..100 {
        let cbor = signed_block(h, CONWAY, slot, 1, Hash32::ZERO, |_| {}).await;
        let block = h.decode(&cbor).unwrap();
        if h.validate_strict(&block).await.is_ok() {
            first = Some(cbor);
            break;
        }
    }
    let first = h.deliver(&first.expect("a won slot in 90..100")).await;
    let tip = (first.slot().0, *first.hash());
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(tip.0), tip.1),
        "bootstrap"
    );
    tip
}

/// The honest chain on `tip`: a signed header for every slot the pool won, and
/// the blocks the headers belong to.
async fn honest_chain(h: &Harness, tip: (u64, Hash32)) -> (Served, Vec<Vec<u8>>) {
    let (mut prev, mut number) = (tip.1, 2);
    let (mut out, mut blocks) = (Vec::new(), Vec::new());
    for slot in tip.0 + 1..=tip.0 + WINDOW {
        let mut won = false;
        let cbor = signed_block(h, CONWAY, slot, number, prev, |hd| {
            won = wins(&hd.vrf_result.output);
        })
        .await;
        if won {
            let header = served(h, &cbor);
            prev = Hash32::from_bytes(header.1);
            number += 1;
            out.push(header);
            blocks.push(cbor);
        }
    }
    (out, blocks)
}

/// The forged chain on `tip`: a header for EVERY slot of the window. It uses
/// two public facts about the pool, its cold and VRF verification keys, and no
/// secret: the output is picked for its leader value, all else is filler.
/// Returned with its first block.
fn forged_chain(h: &Harness, tip: (u64, Hash32)) -> (Served, Vec<u8>) {
    // The tip is the first block of our chain, or there is none.
    let ours = u64::from(tip != ORIGIN);
    let (mut prev, mut out, mut first) = (tip.1, Vec::new(), None);
    for slot in tip.0 + 1..=tip.0 + WINDOW {
        let output = (0u8..=255)
            .map(|b| vec![b; 64])
            .find(|o| wins(o))
            .expect("half of all outputs win");
        let header = BlockHeader {
            header_hash: Hash32::ZERO,
            prev_hash: prev,
            issuer_vkey: h.creds.cold_vkey.clone(),
            vrf_vkey: h.creds.vrf_vkey.to_vec(),
            vrf_result: VrfOutput {
                output,
                proof: vec![0; 80],
            },
            block_number: wire_block_no(slot - tip.0 + ours),
            slot: SlotNo(slot),
            epoch_nonce: Hash32::ZERO,
            body_size: 4,
            body_hash: Hash32::ZERO,
            operational_cert: OperationalCert {
                hot_vkey: vec![0; 32],
                sequence_number: 0,
                kes_period: 0,
                sigma: vec![0; 64],
            },
            protocol_version: ProtocolVersion {
                major: CONWAY.1,
                minor: 0,
            },
            kes_signature: vec![],
            nonce_vrf_output: vec![],
            nonce_vrf_proof: vec![],
            header_protocol: dugite_primitives::block::HeaderProtocol::Praos,
            leios: None,
        };
        // [7, [[header body, signature], [], [], {}, []]]
        let mut cbor = vec![0x82, CONWAY.2, 0x85, 0x82];
        cbor.extend(dugite_serialization::encode_header_body_for_kes(&header));
        let mut signature = minicbor::Encoder::new(Vec::new());
        signature.bytes(&[0; 448]).unwrap();
        cbor.extend(signature.into_writer());
        cbor.extend([0x80, 0x80, 0xa0, 0x80]);
        let header = served(h, &cbor);
        prev = Hash32::from_bytes(header.1);
        out.push(header);
        first.get_or_insert(cbor);
    }
    (out, first.expect("a window of slots"))
}

/// A ChainSync server on `headers`, which extend `tip`; it answers
/// `MsgAwaitReply` once they are all served. Each header takes a permit of `pace`.
async fn serve(
    mut egress_rx: mpsc::Receiver<(u16, Direction, Bytes)>,
    ingress_tx: mpsc::Sender<Bytes>,
    tip: (u64, Hash32),
    headers: Served,
    pace: Arc<tokio::sync::Semaphore>,
) {
    let point = if tip == ORIGIN {
        dugite_network::codec::Point::Origin
    } else {
        dugite_network::codec::Point::Specific(tip.0, *tip.1.as_bytes())
    };
    let (tip_slot, tip_hash, _) = headers.last().cloned().expect("a chain");
    let tip_block_number = headers.len() as u64;
    let mut rolled_back = false;
    let mut next = headers.into_iter();
    let mut waiting = false;
    while let Some((_, _, data)) = egress_rx.recv().await {
        let reply = match cs_decode(&data) {
            Ok(ChainSyncMessage::MsgFindIntersect(_)) => ChainSyncMessage::MsgIntersectFound {
                point: point.clone(),
                tip_slot,
                tip_hash,
                tip_block_number,
            },
            Ok(ChainSyncMessage::MsgRequestNext) if !rolled_back => {
                rolled_back = true;
                ChainSyncMessage::MsgRollBackward {
                    point: point.clone(),
                    tip_slot,
                    tip_hash,
                    tip_block_number,
                }
            }
            Ok(ChainSyncMessage::MsgRequestNext) => match next.next() {
                Some((_, _, header)) => {
                    pace.acquire().await.expect("never closed").forget();
                    ChainSyncMessage::MsgRollForward {
                        header,
                        tip_slot,
                        tip_hash,
                        tip_block_number,
                    }
                }
                // One await answers the oldest request; the others stay open.
                None if waiting => continue,
                None => {
                    waiting = true;
                    ChainSyncMessage::MsgAwaitReply
                }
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

/// A server that finds the intersection at `tip` and then answers one request after
/// another with `replies`, and the rest with nothing.
async fn answer(
    mut egress_rx: mpsc::Receiver<(u16, Direction, Bytes)>,
    ingress_tx: mpsc::Sender<Bytes>,
    tip: (u64, Hash32),
    replies: Vec<ChainSyncMessage>,
) {
    let mut replies = replies.into_iter();
    while let Some((_, _, data)) = egress_rx.recv().await {
        let reply = match cs_decode(&data) {
            Ok(ChainSyncMessage::MsgFindIntersect(_)) => {
                Some(ChainSyncMessage::MsgIntersectFound {
                    point: dugite_network::codec::Point::Specific(tip.0, *tip.1.as_bytes()),
                    tip_slot: tip.0,
                    tip_hash: *tip.1.as_bytes(),
                    tip_block_number: 1,
                })
            }
            Ok(ChainSyncMessage::MsgRequestNext) => replies.next(),
            _ => None,
        };
        if let Some(reply) = reply {
            let _ = ingress_tx.send(Bytes::from(cs_encode(&reply))).await;
        }
    }
}

type Session = (
    tokio::task::JoinHandle<()>,
    tokio::task::JoinHandle<ClientProtocolOutcome>,
    CancellationToken,
);

/// Connect to a server on `headers`.
fn start(
    lc: &mut ConnectionLifecycleManager,
    addr: SocketAddr,
    tip: (u64, Hash32),
    headers: Served,
) -> Session {
    let pace = Arc::new(tokio::sync::Semaphore::new(headers.len()));
    start_paced(lc, addr, tip, headers, pace)
}

fn start_paced(
    lc: &mut ConnectionLifecycleManager,
    addr: SocketAddr,
    tip: (u64, Hash32),
    headers: Served,
    pace: Arc<tokio::sync::Semaphore>,
) -> Session {
    connect(lc, addr, |egress, ingress| {
        serve(egress, ingress, tip, headers, pace)
    })
}

/// Connect to `server`, which gets what we send and a sender for what it answers.
fn connect<F: std::future::Future<Output = ()> + Send + 'static>(
    lc: &mut ConnectionLifecycleManager,
    addr: SocketAddr,
    server: impl FnOnce(mpsc::Receiver<(u16, Direction, Bytes)>, mpsc::Sender<Bytes>) -> F,
) -> Session {
    let (egress_tx, egress_rx) = mpsc::channel(1024);
    let (ingress_tx, ingress_rx) = mpsc::channel(1024);
    let channel = MuxChannel::new(
        2,
        Direction::InitiatorDir,
        egress_tx,
        ingress_rx,
        64 * 1024,
        Arc::new(AtomicUsize::new(0)),
    );
    let server = tokio::spawn(server(egress_rx, ingress_tx));
    let cancel = CancellationToken::new();
    let task = tokio::spawn(lc.make_chainsync_task(
        addr,
        crate::connection_number::ConnectionNumber::NONE,
        None,
    )(channel, cancel.clone()));
    (server, task, cancel)
}

/// The per-peer tasks on the node's own state.
async fn manager(h: &Harness, tip_slot: u64) -> ConnectionLifecycleManager {
    let mut lc = ConnectionLifecycleManager::new_for_test();
    lc.chain_db = h.node.chain_db.clone();
    lc.security_param = h.node.ledger_state.read().await.stability_window_3kf / 6;
    let tip_slot = h.ledger_tip_point().await.slot().map(|_| SlotNo(tip_slot));
    lc.ledger_tip_slot_tx.send_replace(tip_slot);
    lc.consensus_seed = Arc::new(h.node.consensus.clone());
    lc.header_shadow = h.node.header_shadow.clone();
    lc.byron_epoch_length = h.node.byron_epoch_length;
    lc.active_slots_coeff = (1, 2);
    lc
}

/// Poll `done` until it holds, for at most 60 s.
async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A running Genesis governor.
struct Genesis {
    events: mpsc::Sender<GsmEvent>,
    actions: mpsc::Receiver<GddAction>,
    loe: Arc<arc_swap::ArcSwap<LoeState>>,
    task: tokio::task::JoinHandle<()>,
}

/// The real governor on the registry and ChainDB of `lc`, in Syncing.
async fn start_governor(h: &Harness, lc: &mut ConnectionLifecycleManager) -> Genesis {
    let marker = h.dir.path().join("caught_up.marker");
    let (event_tx, event_rx) = mpsc::channel(1024);
    let (snapshot_tx, snapshot_rx) = tokio::sync::watch::channel(GsmSnapshot {
        state: GenesisSyncState::PreSyncing,
        loe_slot: Some(0),
        genesis_mode: true,
    });
    let (action_tx, actions) = mpsc::channel(8);
    let loe = Arc::new(arc_swap::ArcSwap::from_pointee(LoeState::Disabled));
    let governor = tokio::spawn(crate::gsm::run_gsm_actor(
        GsmConfig {
            min_active_blp: 1,
            gdd_rate_limit_ms: 20,
            security_param_k: K,
            marker_path: marker,
            ..Default::default()
        },
        true,
        lc.peer_registry.clone(),
        lc.chain_db.clone(),
        crate::node::plausible_candidate::OurChain {
            chain_db: lc.chain_db.clone(),
            candidates: lc.candidate_chains.clone(),
            k: K,
        },
        h.node.era_history.clone(),
        loe.clone(),
        h.node.reselect.clone(),
        Some(1_000_000),
        event_rx,
        snapshot_tx,
        action_tx,
    ));
    lc.gsm_event_tx = event_tx.clone();
    lc.gsm_snapshot_rx = snapshot_rx.clone();
    event_tx
        .send(GsmEvent::SyncStatus {
            active_blp_count: 5,
            selection_block_no: 0,
            selection_hash: None,
            tip_age_secs: 1_000_000,
        })
        .await
        .unwrap();
    eventually("Syncing", || {
        snapshot_rx.borrow().state == GenesisSyncState::Syncing
    })
    .await;
    Genesis {
        events: event_tx,
        actions,
        loe,
        task: governor,
    }
}

/// A forger without a key next to an honest peer: its first header ends its session, and
/// is not followed, fetched or compared with the honest chain. Every honest header is
/// accepted, before our ledger has any of their blocks.
#[tokio::test(flavor = "multi_thread")]
async fn a_keyless_forger_is_cut_off_and_the_honest_peer_kept_in_genesis_mode() {
    let mut h = Harness::new_with(CONWAY.1, K, dugite_storage::StorageConfig::default()).await;
    h.node.consensus.set_strict_verification(true);

    let tip = late_tip(&mut h).await;

    let (honest, honest_blocks) = honest_chain(&h, tip).await;
    let (forged, forged_block) = forged_chain(&h, tip);
    assert!(
        honest.len() as u64 > K,
        "the honest chain offers more than k"
    );
    assert!(forged.len() > honest.len(), "the forged chain is denser");
    // Control: block apply refuses the forger's first header, and for its
    // signature, not for its shape, number, size, pool or leader value.
    let forged_block = h.decode(&forged_block).unwrap();
    let refused = h.validate_strict(&forged_block).await;
    assert!(
        matches!(
            refused,
            Err(dugite_consensus::ConsensusError::InvalidOperationalCert)
        ),
        "{refused:?}"
    );

    let mut lc = manager(&h, tip.0).await;
    // The client counts what it follows here, the check what it finds in the node's.
    lc.metrics = h.node.metrics.clone();
    assert_eq!(lc.security_param, K);

    let Genesis {
        events: event_tx,
        mut actions,
        loe,
        task: governor,
    } = start_governor(&h, &mut lc).await;

    let honest_addr: SocketAddr = "127.0.0.1:39801".parse().unwrap();
    let forger_addr: SocketAddr = "127.0.0.1:39802".parse().unwrap();
    // Fragments are read through handles taken here: a killed peer leaves the
    // registry. So neither peer serves a header before both are taken.
    let pace = Arc::new(tokio::sync::Semaphore::new(0));
    let mut sessions = Vec::new();
    let mut fragments = HashMap::new();
    for (addr, headers) in [(honest_addr, &honest), (forger_addr, &forged)] {
        sessions.push(start_paced(
            &mut lc,
            addr,
            tip,
            headers.clone(),
            pace.clone(),
        ));
        let registry = lc.peer_registry.clone();
        eventually("the peer registers", || match registry.get(&addr) {
            Some(state) => {
                fragments.insert(addr, state);
                true
            }
            None => false,
        })
        .await;
    }

    pace.add_permits(honest.len() + forged.len());

    // Both sessions run out: the honest peer has served its chain, and the
    // forger has either served its own or been ended.
    let (honest_state, forger_state) = (&fragments[&honest_addr], &fragments[&forger_addr]);
    eventually("the honest chain is taken in", || {
        honest_state.fragment_snapshot().len() == honest.len()
    })
    .await;
    let forger_session = sessions.last().unwrap();
    eventually("the forger's session settles", || {
        forger_session.1.is_finished() || forger_state.fragment_snapshot().len() == forged.len()
    })
    .await;
    let forged_accepted = forger_state.fragment_snapshot().len();

    // Several governor rounds on the settled fragments.
    for _ in 0..10 {
        event_tx
            .send(GsmEvent::PeerIdling { addr: honest_addr })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    let mut evicted = Vec::new();
    while let Ok(GddAction::DisconnectPeer(addr, _)) = actions.try_recv() {
        evicted.push(addr);
    }
    // The forger was first with a header of every slot, and earns nothing by it: only the
    // honest peer delivered any.
    let scores = {
        let peers = lc.peer_manager_for_servers.read().await;
        peers.inner.metrics().deadline_scores()
    };
    assert_eq!(scores[&honest_addr].0, honest.len() as u64);
    assert!(!scores.contains_key(&forger_addr), "{scores:?}");
    let loe_head = loe.load().fragment_tip().map(|p| p.slot);
    let queued = lc
        .candidate_chains
        .read()
        .await
        .get(&forger_addr)
        .map_or(0, |c| c.pending_headers.len());

    let checks = |n: &std::sync::atomic::AtomicU64| n.load(std::sync::atomic::Ordering::Relaxed);
    let m = h.node.metrics.clone();
    eventually("every header is judged", || {
        checks(&m.header_check_accepted_total) + checks(&m.header_check_refused_total)
            > honest.len() as u64
    })
    .await;

    let mut failed = Vec::new();
    for ((server, task, cancel), addr) in sessions.into_iter().zip([honest_addr, forger_addr]) {
        // A client that failed has ended by itself.
        let ended = task.is_finished();
        cancel.cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the task ended when asked")
            .expect("the task did not panic");
        if ended && matches!(outcome, ClientProtocolOutcome::Failed(_)) {
            failed.push(addr);
        }
        server.abort();
    }
    governor.abort();

    // Control: the honest headers are real ones. Block apply takes the whole
    // chain, over the epoch boundary.
    for cbor in &honest_blocks {
        h.deliver(cbor).await;
    }
    let honest_head = honest.last().unwrap();
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(honest_head.0), Hash32::from_bytes(honest_head.1)),
        "block apply refuses a header of the honest chain"
    );

    let mut effects = Vec::new();
    if forged_accepted > 0 {
        effects.push(format!(
            "{forged_accepted} of {} forged headers entered the forger's fragment",
            forged.len()
        ));
    }
    if !failed.contains(&forger_addr) {
        effects.push("the forger was not disconnected".into());
    }
    if evicted.contains(&honest_addr) {
        effects.push(format!(
            "the density rule evicted the HONEST peer ({} headers against {})",
            honest.len(),
            forged.len()
        ));
    }
    if queued > 0 {
        effects.push(format!(
            "{queued} forged headers are queued for block fetch"
        ));
    }
    let honest_head = honest_head.0;
    if loe_head != Some(honest_head) {
        effects.push(format!(
            "the LoE ends at {loe_head:?}, not at the honest head {honest_head} (fork point {})",
            tip.0
        ));
    }
    assert!(effects.is_empty(), "{}", effects.join("\n"));
    assert!(!failed.contains(&honest_addr), "the honest session failed");

    let followed: Vec<_> = Finding::ALL
        .into_iter()
        .map(|(finding, check)| (check, m.chainsync_headers_followed(finding)))
        .filter(|(_, n)| *n > 0)
        .collect();
    assert_eq!(
        followed,
        [("passed", honest.len() as u64)],
        "no forged header went on"
    );

    assert_eq!(
        (
            checks(&m.header_check_accepted_total),
            checks(&m.header_check_refused_total),
        ),
        (honest.len() as u64, 1),
        "(accepted, refused)"
    );
    // The honest chain has since been applied: no header of it was refused.
    assert_eq!(checks(&m.header_check_false_refusals_total), 0);
    assert_eq!(checks(&m.header_check_missed_total), 0);
    assert_eq!(checks(&m.header_check_state_mismatches_total), 0);
    // Every header was judged, and the honest ones agreed with the ledger.
    assert_eq!(
        checks(&m.header_check_received_total),
        honest.len() as u64 + 1
    );
    assert_eq!(
        checks(&m.header_check_confirmed_total) + checks(&m.header_check_unconfirmed_total),
        honest.len() as u64 + 1,
        "both sessions have ended"
    );
}

/// How the session of a peer with this one header goes: `Ok` when the header enters
/// the peer's candidate, `Err` when the session fails without it.
async fn offer(
    h: &Harness,
    tip: (u64, Hash32),
    port: u16,
    (slot, hash, wrapped): (u64, [u8; 32], Vec<u8>),
) -> Result<(), ()> {
    let mut lc = manager(h, tip.0).await;
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let (server, task, cancel) = start(&mut lc, addr, tip, vec![(slot, hash, wrapped)]);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let taken = loop {
        let taken = lc
            .candidate_chains
            .read()
            .await
            .get(&addr)
            .is_some_and(|c| c.pending_headers.iter().any(|p| p.hash == hash));
        if taken {
            break Ok(());
        }
        if task.is_finished() {
            break Err(());
        }
        assert!(std::time::Instant::now() < deadline, "neither");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(5), task).await;
    let outcome = outcome.expect("it ends when asked").expect("no panic");
    if taken.is_err() {
        assert!(matches!(outcome, ClientProtocolOutcome::Failed(_)));
    }
    server.abort();
    taken
}

/// The first header the pool wins at or after `from`, with that number and parent: the
/// block, and the header as an honest peer sends it, with the wire's era tag `tag`.
async fn won(
    h: &Harness,
    era: (Era, u64, u8),
    from: u64,
    (number, parent): (u64, Hash32),
    tag: u8,
) -> (Vec<u8>, (u64, [u8; 32], Vec<u8>)) {
    for slot in from.. {
        let mut won = false;
        let cbor = signed_block(h, era, slot, number, parent, |hd| {
            won = wins(&hd.vrf_result.output);
        })
        .await;
        if won {
            let header = with_tag(&served(h, &cbor), tag);
            return (cbor, header);
        }
    }
    unreachable!()
}

/// The same header, and so the same hash, in the wrapper of another era.
fn with_tag(header: &(u64, [u8; 32], Vec<u8>), tag: u8) -> (u64, [u8; 32], Vec<u8>) {
    let mut other = header.clone();
    other.2[1] = tag;
    other
}

/// On an empty database the first header is checked in full too, by the genesis state: a
/// forged one ends its session, the pool's own is taken.
#[tokio::test(flavor = "multi_thread")]
async fn the_first_header_on_an_empty_chain_is_checked_in_full() {
    let mut h = Harness::new_with(CONWAY.1, K, dugite_storage::StorageConfig::default()).await;
    h.node.consensus.set_strict_verification(true);
    h.node.publish_view_now().await;
    assert_eq!(h.ledger_tip_point().await, Point::Origin, "control");
    let (forged, forged_block) = forged_chain(&h, ORIGIN);
    let forged_block = h.decode(&forged_block).unwrap();
    let refused = h.validate_strict(&forged_block).await;
    assert!(
        matches!(
            refused,
            Err(dugite_consensus::ConsensusError::InvalidOperationalCert)
        ),
        "control: refused for its signature alone, not {refused:?}"
    );
    let (_, honest) = won(&h, CONWAY, 1, (1, ORIGIN.1), WIRE_CONWAY).await;

    let m = h.node.metrics.clone();
    let judged = || {
        [
            &m.header_check_accepted_total,
            &m.header_check_refused_total,
        ]
        .map(|n| n.load(std::sync::atomic::Ordering::Relaxed))
    };
    let first = forged.into_iter().next().unwrap();
    assert_eq!(offer(&h, ORIGIN, 40_201, first).await, Err(()), "forged");
    assert_eq!(judged(), [0, 1], "[accepted, refused]");
    assert_eq!(offer(&h, ORIGIN, 40_202, honest).await, Ok(()), "honest");
    assert_eq!(judged(), [1, 1], "[accepted, refused]");
}

const WIRE_BABBAGE: u8 = 5;
const WIRE_CONWAY: u8 = 6;

/// A header under the tag of another era ends the session, inside an era and on
/// both sides of its boundary. Nothing is held against its hash, which is the
/// honest header's too: that one is taken from the next peer, and its block is
/// adopted.
#[tokio::test(flavor = "multi_thread")]
async fn a_header_with_the_tag_of_another_era_ends_the_session() {
    let babbage = (Era::Babbage, 8, 6);
    let conway_at_8 = (Era::Conway, 8, 7);
    let epoch = super::super::era_tag_tests::EPOCH_LENGTH;
    // (era of our tip, whether Conway begins with epoch 1, the honest block, from
    // slot, its tag, wrong tags)
    for (ours, fork, block, from, tag, wrong) in [
        (CONWAY, false, CONWAY, 0, WIRE_CONWAY, [WIRE_BABBAGE, 7]),
        (babbage, false, babbage, 0, WIRE_BABBAGE, [WIRE_CONWAY, 7]),
        // The last epoch of Babbage, and the first of Conway.
        (babbage, true, babbage, 80, WIRE_BABBAGE, [WIRE_CONWAY, 7]),
        (
            babbage,
            true,
            conway_at_8,
            epoch,
            WIRE_CONWAY,
            [WIRE_BABBAGE, 7],
        ),
    ] {
        let case = format!("{:?} from {from}, fork {fork}", block.0);
        let mut h = Harness::new_with(ours.1, K, dugite_storage::StorageConfig::default()).await;
        h.node.consensus.set_strict_verification(true);
        if fork {
            let triggers = [(Era::Conway, 1)].into_iter().collect();
            let mut ls = h.node.ledger_state.write().await;
            ls.set_hard_fork_triggers(triggers);
        }
        let mut tip = h.bootstrap(ours.0, ours.1).await;
        let mut number = 2;
        if from >= WINDOW {
            // Our tip is near enough for the range to reach the next epoch.
            let (cbor, _) = won(&h, ours, from / 2, (number, tip.1), tag).await;
            let near = h.deliver(&cbor).await;
            tip = (near.slot().0, *near.hash());
            assert_eq!(
                h.ledger_tip_point().await,
                Point::Specific(near.slot(), tip.1)
            );
            number += 1;
        }
        let from = from.max(tip.0 + 1);
        let (cbor, honest) = won(&h, block, from, (number, tip.1), tag).await;
        for (i, other) in wrong.into_iter().enumerate() {
            let relabelled = with_tag(&honest, other);
            let end = offer(&h, tip, 40_001 + i as u16, relabelled).await;
            assert_eq!(end, Err(()), "{case}: tag {other}");
        }
        assert_eq!(offer(&h, tip, 40_010, honest).await, Ok(()), "{case}");
        let block = h.deliver(&cbor).await;
        assert!(!h.is_marked_invalid(block.hash()).await, "{case}");
        assert_eq!(
            h.ledger_tip_point().await,
            Point::Specific(block.slot(), *block.hash()),
            "{case}: the honest block is adopted"
        );
    }
}

/// A header more than 2 s before its slot ends the session, and is no candidate.
#[tokio::test(flavor = "multi_thread")]
async fn a_header_from_the_future_ends_the_session() {
    // The network has run for 40 s.
    let start = chrono::Utc::now() - chrono::Duration::seconds(40);
    let mut h = Harness::new_with_genesis(
        CONWAY.1,
        K,
        dugite_storage::StorageConfig::default(),
        |genesis| genesis.replace("2020-01-01T00:00:00Z", &start.to_rfc3339()),
    )
    .await;
    let tip = h.bootstrap(CONWAY.0, CONWAY.1).await;
    assert!(tip.0 < 30, "control: in the past");
    let (_, past) = won(&h, CONWAY, tip.0 + 1, (2, tip.1), WIRE_CONWAY).await;
    assert_eq!(offer(&h, tip, 40_001, past).await, Ok(()), "control");
    let (_, future) = won(&h, CONWAY, 75, (2, tip.1), WIRE_CONWAY).await;
    assert_eq!(offer(&h, tip, 40_002, future).await, Err(()));
}

/// A test that has to do something within a second or two of real time. `attempt` is `None` when
/// the machine was too slow for that, which says nothing about the node: it is made again, on
/// a new node. That many slow ones are a failure, since nothing was tested.
async fn by_the_clock<F: std::future::Future<Output = Option<()>>>(attempt: fn() -> F) {
    for _ in 0..6 {
        if attempt().await.is_some() {
            return;
        }
    }
    panic!("the machine was too slow six times: nothing was tested");
}

/// Our clock is 4.5 s slow, or the peer's 4.5 s fast: its fresh header comes more than 2 s
/// before its slot begins by our clock, and the session fails, as cardano-node's does
/// (`InFutureHeaderExceedsClockSkew`, ouroboros-consensus 5.5.0.0
/// `MiniProtocol/ChainSync/Client.hs` L1781). What that costs the peer is the delay
/// after an error, `REPROMOTE_ERROR_DELAY` = `repromoteErrorDelay` = 10 s
/// (ouroboros-network 2.1.1.0 `Diffusion/Policies.hs` L82), and nothing else: once the
/// clock is right within the 2 s, the same peer with the same header is followed.
/// Neither the header nor the address is remembered as refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_cut_off_for_an_early_header_is_followed_once_the_clock_is_right() {
    by_the_clock(cut_off_for_an_early_header_then_followed).await;
}

async fn cut_off_for_an_early_header_then_followed() -> Option<()> {
    let begun = chrono::Utc::now() - chrono::Duration::seconds(40);
    let mut h = Harness::new_with_genesis(
        CONWAY.1,
        K,
        dugite_storage::StorageConfig::default(),
        |genesis| genesis.replace("2020-01-01T00:00:00Z", &begun.to_rfc3339()),
    )
    .await;
    let tip = h.bootstrap(CONWAY.0, CONWAY.1).await;
    assert!(tip.0 < 30, "control: in the past");
    // By the genesis as the node reads it: the text above may have lost a fraction.
    let start = &h.node.shelley_genesis.as_ref().unwrap().system_start;
    let start = chrono::DateTime::parse_from_rfc3339(start).unwrap();
    let start = start.with_timezone(&chrono::Utc);
    let early = |slot: u64| {
        let onset = start + chrono::Duration::seconds(slot as i64);
        (onset - chrono::Utc::now()).num_milliseconds()
    };
    // A slot that begins at least 9 s from now.
    let from = (chrono::Utc::now() - start).num_seconds() as u64 + 10;
    let (_, header) = won(&h, CONWAY, from, (2, tip.1), WIRE_CONWAY).await;
    let slot = header.0;
    assert!(slot < tip.0 + WINDOW, "control: in the forecast range");

    // Until it is 4.5 s early: 2.5 s are left for the session to refuse it in.
    if early(slot) <= 4_500 {
        return None;
    }
    let wait = (early(slot) - 4_500).max(0) as u64;
    tokio::time::sleep(Duration::from_millis(wait)).await;
    let end = offer(&h, tip, 40_010, header.clone()).await;
    if early(slot) <= 2_000 {
        return None; // perhaps judged when it was no longer too early
    }
    assert_eq!(end, Err(()));
    assert!(
        !h.is_marked_invalid(&Hash32::from_bytes(header.1)).await,
        "the block is not held to be invalid"
    );

    // The clock is right within the tolerated skew: the same peer, the same header.
    let wait = (early(slot) - 1_500).max(0) as u64;
    tokio::time::sleep(Duration::from_millis(wait)).await;
    assert_eq!(offer(&h, tip, 40_010, header).await, Ok(()));
    Some(())
}

/// A header is early or not by the time at which the client gets to it, not by the
/// time its bytes came: `recordHeaderArrival` runs when the client takes the message
/// up, after the header before it has been dealt with (ouroboros-consensus 5.5.0.0
/// `MiniProtocol/ChainSync/Client.hs` L1495; judged at L1771-1781), and so does ours
/// (`sync.rs`, `let arrived`). So an honest peer whose next header
/// we read late, behind a wait of our own for the one before, is not cut off for it:
/// the second header here is 2.5 s before its slot when both are sent, and is taken,
/// because the client gets to it when the first one's slot begins, 1 s before its own.
/// Sent alone 4.5 s before its slot, it ends the session.
#[tokio::test(flavor = "multi_thread")]
async fn a_header_is_early_by_the_time_the_client_gets_to_it() {
    by_the_clock(an_early_header_behind_another).await;
}

async fn an_early_header_behind_another() -> Option<()> {
    let begun = chrono::Utc::now() - chrono::Duration::seconds(40);
    let mut h = Harness::new_with_genesis(
        CONWAY.1,
        K,
        dugite_storage::StorageConfig::default(),
        |genesis| genesis.replace("2020-01-01T00:00:00Z", &begun.to_rfc3339()),
    )
    .await;
    assert!(
        h.node.header_shadow.slot_times().is_some(),
        "a node with a Shelley genesis gives every slot its time"
    );
    let tip = h.bootstrap(CONWAY.0, CONWAY.1).await;
    assert!(tip.0 < 30, "control: in the past");
    let zero = &h.node.shelley_genesis.as_ref().unwrap().system_start;
    let zero = chrono::DateTime::parse_from_rfc3339(zero).unwrap();
    let zero = zero.with_timezone(&chrono::Utc);
    let early = |slot: u64| {
        let onset = zero + chrono::Duration::seconds(slot as i64);
        (onset - chrono::Utc::now()).num_milliseconds()
    };

    // Two blocks of the pool in slots that follow each other, the first at least 9 s
    // from now. One slot apart, the second is 1 s early when the first one's slot
    // begins: well inside the 2 s, whenever the client's timer fires.
    let mut from = (chrono::Utc::now() - zero).num_seconds() as u64 + 10;
    let (first, second) = loop {
        let (_, first) = won(&h, CONWAY, from, (2, tip.1), WIRE_CONWAY).await;
        let parent = Hash32::from_bytes(first.1);
        let (_, second) = won(&h, CONWAY, first.0 + 1, (3, parent), WIRE_CONWAY).await;
        if second.0 == first.0 + 1 {
            break (first, second);
        }
        from = first.0 + 1;
    };
    assert!(second.0 < tip.0 + WINDOW, "control: in the forecast range");
    if early(second.0) <= 4_500 {
        return None;
    }

    // Made ahead: on a busy machine that alone can take the half second there is below.
    let mut lc = manager(&h, tip.0).await;

    // Alone and 4.5 s early, the second header ends its session.
    let wait = (early(second.0) - 4_500).max(0) as u64;
    tokio::time::sleep(Duration::from_millis(wait)).await;
    let alone = offer(&h, tip, 40_021, second.clone()).await;
    if early(second.0) <= 2_500 {
        return None; // perhaps judged when it was no longer too early
    }
    assert_eq!(alone, Err(()), "control: alone it is too early");

    // 1.5 s before the first slot: that header is tolerated and waits for its slot,
    // the second is 2.5 s early when its bytes come.
    let wait = (early(first.0) - 1_500).max(0) as u64;
    tokio::time::sleep(Duration::from_millis(wait)).await;
    let addr: SocketAddr = ([127, 0, 0, 1], 40_020).into();
    let hash = second.1;
    let (server, task, cancel) = start(&mut lc, addr, tip, vec![first, second.clone()]);
    if early(second.0) <= 2_000 {
        cancel.cancel();
        server.abort();
        return None; // not sent while it was too early
    }

    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let taken = lc
            .candidate_chains
            .read()
            .await
            .get(&addr)
            .is_some_and(|c| c.pending_headers.iter().any(|p| p.hash == hash));
        if taken {
            break;
        }
        assert!(!task.is_finished(), "the session of the honest peer ended");
        assert!(std::time::Instant::now() < deadline, "never taken");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(early(second.0) <= 0, "and not before its slot began");
    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    server.abort();
    Some(())
}

/// A signed chain on `tip`: the second slot the pool wins, and one header past the
/// forecast range and the Genesis window of `tip`.
async fn thin_chain(h: &Harness, tip: (u64, Hash32), honest: &Served) -> Served {
    let near = signed_block(h, CONWAY, honest[1].0, 2, tip.1, |_| {}).await;
    let near = served(h, &near);
    let parent = Hash32::from_bytes(near.1);
    let far = signed_block(h, CONWAY, tip.0 + WINDOW + 5, 3, parent, |_| {}).await;
    vec![near, served(h, &far)]
}

/// The next header of a peer lies past the forecast range, so it waits for our own
/// chain. The density rule knows its slot all the same (`setLatestSlot` before
/// `checkTime`, `Client.hs` L1503-1505; `hasBlockAfter`, `Genesis/Governor.hs`
/// L401-413): the peer has one block in the window, a denser one is there, and the
/// thin one is disconnected while it waits. Our own chain never moves here.
#[tokio::test(flavor = "multi_thread")]
async fn the_density_rule_ends_a_thin_peer_whose_next_header_waits() {
    let mut h = Harness::new_with(CONWAY.1, K, dugite_storage::StorageConfig::default()).await;
    let tip = late_tip(&mut h).await;
    let (honest, _) = honest_chain(&h, tip).await;
    assert!(honest.len() as u64 > K, "control: more than k");
    let thin = thin_chain(&h, tip, &honest).await;
    let (near, far) = (thin[0].0, thin[1].0);
    assert!(near < tip.0 + WINDOW, "control: in the window");
    let honest_last = honest.last().unwrap().0;

    let mut lc = manager(&h, tip.0).await;
    let mut genesis = start_governor(&h, &mut lc).await;
    let honest_addr: SocketAddr = "127.0.0.1:39811".parse().unwrap();
    let thin_addr: SocketAddr = "127.0.0.1:39812".parse().unwrap();
    let registry = lc.peer_registry.clone();
    let honest_session = start(&mut lc, honest_addr, tip, honest);
    eventually("the dense chain is taken in", || {
        registry.get(&honest_addr).is_some_and(|p| {
            p.fragment_snapshot().head_slot()
                == crate::genesis_peer_state::WithOrigin::At(honest_last)
        })
    })
    .await;
    // Its second header comes only once the test has its state: the governor removes
    // it from the registry with the verdict.
    let pace = Arc::new(tokio::sync::Semaphore::new(1));
    let (thin_server, thin_task, thin_cancel) =
        start_paced(&mut lc, thin_addr, tip, thin, pace.clone());
    let mut thin_state = None;
    eventually("the thin peer registers", || {
        thin_state = registry.get(&thin_addr);
        thin_state.is_some()
    })
    .await;
    pace.add_permits(1);

    let evicted = tokio::time::timeout(Duration::from_secs(20), genesis.actions.recv())
        .await
        .expect("the density rule disconnects the thin peer");
    assert!(
        matches!(evicted, Some(GddAction::DisconnectPeer(addr, _)) if addr == thin_addr),
        "the thin one, not the dense one"
    );
    // During the wait: the header is known by its slot, and is not a candidate.
    let thin_state = thin_state.unwrap();
    let at = crate::genesis_peer_state::WithOrigin::At;
    assert_eq!(thin_state.latest_slot(), Some(at(far)));
    assert_eq!(thin_state.fragment_snapshot().head_slot(), at(near));
    assert!(!thin_task.is_finished(), "the session waits");
    assert!(!honest_session.1.is_finished(), "nor did the other one end");
    let refused = &h.node.metrics.header_check_refused_total;
    assert_eq!(refused.load(std::sync::atomic::Ordering::Relaxed), 0);

    // What the node does on that action ends the wait.
    thin_cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), thin_task)
        .await
        .expect("the wait ends")
        .unwrap();
    thin_server.abort();
    let (server, task, cancel) = honest_session;
    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    server.abort();
    genesis.task.abort();
}

/// While a header waits for our own chain, for as long as that takes, the client reads
/// nothing and asks for nothing more. So the peer has at most one reply under way for
/// each request that was in flight when the wait began, and those are never more than
/// the pipeline is deep. The ingress limit of the ChainSync client is made for exactly
/// that many replies of 1,400 bytes (`n2n_ingress_limit`, with cardano-diffusion's
/// `chainSyncProtocolLimits`; `the_chainsync_limit_follows_the_pipeline_depth`), so an
/// honest peer that answers all of them during our wait does not overrun our queue and
/// is not cut off by our mux for a wait of ours.
#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_header_leaves_no_more_requests_open_than_the_mux_has_room_for() {
    use std::sync::atomic::Ordering;

    let mut h = Harness::new_with(CONWAY.1, K, dugite_storage::StorageConfig::default()).await;
    let tip = late_tip(&mut h).await;
    let (honest, _) = honest_chain(&h, tip).await;
    let thin = thin_chain(&h, tip, &honest).await;
    let (near, far) = (thin[0].1, thin[1].0);
    assert!(far > tip.0 + WINDOW, "control: past the forecast range");

    let asked = Arc::new(AtomicUsize::new(0));
    let mut lc = manager(&h, tip.0).await;
    let addr: SocketAddr = "127.0.0.1:39821".parse().unwrap();
    let server = {
        let asked = asked.clone();
        move |mut egress: mpsc::Receiver<(u16, Direction, Bytes)>, ingress: mpsc::Sender<Bytes>| async move {
            let point = dugite_network::codec::Point::Specific(tip.0, *tip.1.as_bytes());
            // A peer that is far ahead: the client asks as far ahead as it ever does.
            let (tip_slot, tip_hash, tip_block_number) = (far + 1_000_000, [0x77; 32], 1_000_000);
            let mut headers = thin.into_iter();
            while let Some((_, _, data)) = egress.recv().await {
                let reply = match cs_decode(&data) {
                    Ok(ChainSyncMessage::MsgFindIntersect(_)) => {
                        ChainSyncMessage::MsgIntersectFound {
                            point: point.clone(),
                            tip_slot,
                            tip_hash,
                            tip_block_number,
                        }
                    }
                    Ok(ChainSyncMessage::MsgRequestNext) => {
                        match asked.fetch_add(1, Ordering::SeqCst) {
                            0 => ChainSyncMessage::MsgRollBackward {
                                point: point.clone(),
                                tip_slot,
                                tip_hash,
                                tip_block_number,
                            },
                            _ => match headers.next() {
                                Some((_, _, header)) => ChainSyncMessage::MsgRollForward {
                                    header,
                                    tip_slot,
                                    tip_hash,
                                    tip_block_number,
                                },
                                None => continue,
                            },
                        }
                    }
                    _ => continue,
                };
                if ingress.send(Bytes::from(cs_encode(&reply))).await.is_err() {
                    return;
                }
            }
        }
    };
    let (server, task, cancel) = connect(&mut lc, addr, server);

    let candidates = lc.candidate_chains.clone();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let taken = candidates
            .read()
            .await
            .get(&addr)
            .is_some_and(|c| c.pending_headers.iter().any(|p| p.hash == near));
        if taken {
            break;
        }
        assert!(!task.is_finished(), "the session ended");
        assert!(std::time::Instant::now() < deadline, "the near header");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The second header waits now. Until the client has asked for nothing in a second.
    let mut seen = (asked.load(Ordering::SeqCst), std::time::Instant::now());
    while seen.1.elapsed() < Duration::from_secs(1) {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let now = asked.load(Ordering::SeqCst);
        if now != seen.0 {
            seen = (now, std::time::Instant::now());
        }
        assert!(std::time::Instant::now() < deadline + Duration::from_secs(20));
    }
    assert!(
        !task.is_finished(),
        "the session waits, and nobody is blamed"
    );
    // Answered: the rollback and the two headers.
    let open = seen
        .0
        .checked_sub(3)
        .expect("the client asked for both headers");
    let depth = super::super::peer_connection::chainsync_pipeline_depth();
    assert!(open >= 1, "control: the client asks ahead");
    assert!(
        open <= depth,
        "{open} requests are open, the pipeline is {depth} deep"
    );

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("the wait ends")
        .unwrap();
    server.abort();
}

/// The dynamo's next header waits for our own chain, which moves only as far as the
/// jumpers' candidates let it. So the jumpers are sent to the header before it first
/// (`jgOnRollForward`, `Client.hs` L1502).
#[tokio::test(flavor = "multi_thread")]
async fn the_jumpers_jump_while_the_header_of_the_dynamo_waits() {
    use crate::csj::{CsjInstruction, CsjRegistry};
    let mut h = Harness::new_with(CONWAY.1, K, dugite_storage::StorageConfig::default()).await;
    let tip = late_tip(&mut h).await;
    let (honest, _) = honest_chain(&h, tip).await;
    let thin = thin_chain(&h, tip, &honest).await;
    let near = (thin[0].0, thin[0].1);

    let mut lc = manager(&h, tip.0).await;
    // Only the header past the window is far enough on for a jump.
    let csj = CsjRegistry::new(true, WINDOW);
    lc.csj = Some(csj.clone());
    // Nobody jumps once the node has caught up.
    let (_state, state_rx) = tokio::sync::watch::channel(GsmSnapshot {
        state: GenesisSyncState::Syncing,
        loe_slot: Some(0),
        genesis_mode: true,
    });
    lc.gsm_snapshot_rx = state_rx;
    let dynamo: SocketAddr = "127.0.0.1:39821".parse().unwrap();
    let jumper: SocketAddr = "127.0.0.1:39822".parse().unwrap();
    let pace = Arc::new(tokio::sync::Semaphore::new(0));
    let (server, task, cancel) = start_paced(&mut lc, dynamo, tip, thin, pace.clone());
    // `MsgRollBackward` alone gives a jump, to the intersection (L1617).
    eventually("the intersection", || {
        csj.fragment_head_slot(&dynamo) == Some(tip.0)
    })
    .await;
    csj.register(
        jumper,
        false,
        crate::genesis_peer_state::WithOrigin::At(tip.0),
    );
    assert!(matches!(
        csj.next_instruction(&jumper),
        CsjInstruction::Jump(jump) if jump.tip_point() == Some((tip.0, *tip.1.as_bytes()))
    ));
    pace.add_permits(1);
    eventually("the first header", || {
        csj.fragment_head_slot(&dynamo) == Some(near.0)
    })
    .await;
    assert!(
        matches!(csj.next_instruction(&jumper), CsjInstruction::Wait),
        "control: too near for a jump"
    );
    pace.add_permits(1);
    let mut last = None;
    eventually("the jump", || {
        if let CsjInstruction::Jump(jump) = csj.next_instruction(&jumper) {
            last = jump.tip_point();
        }
        last == Some(near)
    })
    .await;
    assert!(!task.is_finished(), "the session waits");
    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    server.abort();
}

/// `checkTime` comes before `checkValid` (`Client.hs` L1505-1518): a header with a wrong
/// number past the forecast range waits as a right one does, and is refused for its
/// number once our own chain reaches far enough.
#[tokio::test(flavor = "multi_thread")]
async fn a_header_with_a_wrong_number_is_refused_after_the_wait() {
    let mut h = Harness::new_with(CONWAY.1, K, dugite_storage::StorageConfig::default()).await;
    let tip = late_tip(&mut h).await;
    let (cbor, near) = won(&h, CONWAY, tip.0 + 6, (2, tip.1), WIRE_CONWAY).await;
    // Past the range from our tip, and within the one from the block before it.
    let slot = tip.0 + WINDOW + 5;
    let far = signed_block(&h, CONWAY, slot, 4, Hash32::from_bytes(near.1), |_| {}).await;
    let far = served(&h, &far);

    let mut lc = manager(&h, tip.0).await;
    let addr: SocketAddr = "127.0.0.1:39831".parse().unwrap();
    let registry = lc.peer_registry.clone();
    let (server, task, _cancel) = start(&mut lc, addr, tip, vec![near.clone(), far]);
    let at = crate::genesis_peer_state::WithOrigin::At;
    eventually("the second header arrives", || {
        registry
            .get(&addr)
            .is_some_and(|p| p.latest_slot() == Some(at(slot)))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!task.is_finished(), "it waits");

    h.deliver(&cbor).await;
    assert_eq!(
        h.ledger_tip_point().await,
        Point::Specific(SlotNo(near.0), Hash32::from_bytes(near.1)),
        "control: our chain moved"
    );
    let outcome = tokio::time::timeout(Duration::from_secs(20), task).await;
    let outcome = outcome.expect("the session ends").expect("no panic");
    assert!(
        matches!(&outcome, ClientProtocolOutcome::Failed(why) if why.contains("does not follow its chain")),
        "{outcome:?}"
    );
    server.abort();
}

/// A header on a block known to be invalid ends the session (`checkKnownInvalid`,
/// `Client.hs` L1652). The tip itself may be invalid, and so may a block that only we
/// could not apply.
#[tokio::test(flavor = "multi_thread")]
async fn a_header_on_an_invalid_block_ends_the_session() {
    use dugite_storage::InvalidCause::{self, Block, Ours};
    for (marked, cause, taken) in [
        (0, Block, 1),
        (0, Ours, 3),
        (1, Block, 2),
        // The last one is the tip.
        (2, Block, 3),
    ] as [(usize, InvalidCause, usize); 4]
    {
        let case = format!("{marked} {cause:?}");
        let mut h = Harness::new_with(CONWAY.1, K, dugite_storage::StorageConfig::default()).await;
        let tip = late_tip(&mut h).await;
        let headers = honest_chain(&h, tip).await.0[..3].to_vec();
        let mut lc = manager(&h, tip.0).await;
        let addr: SocketAddr = "127.0.0.1:39831".parse().unwrap();
        let blocks = h.node.header_shadow.invalid_blocks();
        let (slot, hash) = (
            SlotNo(headers[marked].0),
            Hash32::from_bytes(headers[marked].1),
        );
        let mut cache = blocks.write().await;
        cache.insert_for(hash, slot, "test".into(), cause);
        drop(cache);

        // One header at a time, so that the rule for the next header is what ends it.
        let pace = Arc::new(tokio::sync::Semaphore::new(0));
        let registry = lc.peer_registry.clone();
        let (server, task, cancel) = start_paced(&mut lc, addr, tip, headers.clone(), pace.clone());
        let mut state = None;
        eventually("the peer registers", || {
            state = registry.get(&addr);
            state.is_some()
        })
        .await;
        let state = state.unwrap();
        for n in 1..=headers.len() {
            pace.add_permits(1);
            eventually("the header is taken or refused", || {
                state.fragment_snapshot().len() == n || task.is_finished()
            })
            .await;
        }
        assert_eq!(state.fragment_snapshot().len(), taken, "{case}");
        assert_eq!(task.is_finished(), taken < 3, "{case}");
        cancel.cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(5), task).await;
        let outcome = outcome.expect("it ends when asked").expect("no panic");
        let failed = matches!(outcome, ClientProtocolOutcome::Failed(_));
        assert_eq!(failed, taken < 3, "{case}: {outcome:?}");
        server.abort();
    }
}

/// A block of the peer's chain is found to be invalid while the peer has nothing more
/// to send (`invalidBlockRejector`, `Client.hs` L2103). Only the tip is exempt.
#[tokio::test(flavor = "multi_thread")]
async fn a_block_found_invalid_later_ends_the_sessions_that_have_it() {
    use dugite_storage::InvalidCause::{Block, Ours};
    let mut h = Harness::new_with(CONWAY.1, K, dugite_storage::StorageConfig::default()).await;
    let tip = late_tip(&mut h).await;
    let headers = honest_chain(&h, tip).await.0[..3].to_vec();
    let mut lc = manager(&h, tip.0).await;
    let addr: SocketAddr = "127.0.0.1:39841".parse().unwrap();
    let registry = lc.peer_registry.clone();
    let (server, task, _cancel) = start(&mut lc, addr, tip, headers.clone());
    // An honest peer has offered the first header and may not have validated its block.
    let honest: SocketAddr = "127.0.0.1:39842".parse().unwrap();
    let first = headers[..1].to_vec();
    let (honest_server, honest_task, _honest_cancel) = start(&mut lc, honest, tip, first);
    eventually("the chains are taken in", || {
        [addr, honest]
            .iter()
            .all(|a| registry.get(a).is_some_and(|p| p.is_idling()))
    })
    .await;
    let blocks = h.node.header_shadow.invalid_blocks();
    for (at, cause) in [(2, Block), (1, Ours)] {
        let (slot, hash) = (SlotNo(headers[at].0), Hash32::from_bytes(headers[at].1));
        let mut cache = blocks.write().await;
        cache.insert_for(hash, slot, "test".into(), cause);
        drop(cache);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!task.is_finished(), "{at} {cause:?}");
    }
    let (slot, hash) = (SlotNo(headers[0].0), Hash32::from_bytes(headers[0].1));
    let mut cache = blocks.write().await;
    cache.insert_for(hash, slot, "test".into(), Block);
    drop(cache);
    let outcome = tokio::time::timeout(Duration::from_secs(20), task).await;
    let outcome = outcome.expect("the session ends").expect("no panic");
    assert!(
        matches!(outcome, ClientProtocolOutcome::Failed(_)),
        "{outcome:?}"
    );
    assert!(
        !lc.candidate_chains.read().await.contains_key(&addr),
        "nothing is fetched from it any more"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!honest_task.is_finished(), "the honest peer stays");
    server.abort();
    honest_server.abort();
}

/// In Genesis mode a peer that has no more headers, or rolls one back, is held to the
/// age of that header (`HistoricityCheck`): the last one, and the oldest one rolled
/// back. The genesis of the harness is from 2020.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_whose_chain_ends_long_ago_is_not_synced_from() {
    let mut h = Harness::new_with(CONWAY.1, K, dugite_storage::StorageConfig::default()).await;
    let tip = late_tip(&mut h).await;
    let headers = honest_chain(&h, tip).await.0[..2].to_vec();
    let age = {
        let start = chrono::DateTime::parse_from_rfc3339("2020-01-01T00:00:00Z").unwrap();
        (chrono::Utc::now() - start.with_timezone(&chrono::Utc)).num_seconds() as u64
    };
    // The last header is a few hundred seconds younger than the genesis.
    for (cutoff, ends) in [
        (None, false),
        (Some(age + 3_600), false),
        (Some(3_600), true),
    ] {
        let mut lc = manager(&h, tip.0).await;
        lc.historicity_cutoff_secs = cutoff;
        let genesis = start_governor(&h, &mut lc).await;
        let addr: SocketAddr = "127.0.0.1:39851".parse().unwrap();
        let registry = lc.peer_registry.clone();
        let (server, task, cancel) = start(&mut lc, addr, tip, headers.clone());
        let mut state = None;
        eventually("the answer to the last request", || {
            state = registry.get(&addr).or(state.take());
            task.is_finished() || state.as_ref().is_some_and(|p| p.is_idling())
        })
        .await;
        assert_eq!(task.is_finished(), ends, "cutoff {cutoff:?}");
        cancel.cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(5), task).await;
        let outcome = outcome.expect("it ends when asked").expect("no panic");
        let failed = matches!(outcome, ClientProtocolOutcome::Failed(_));
        assert_eq!(failed, ends, "cutoff {cutoff:?}: {outcome:?}");
        server.abort();
        genesis.task.abort();
    }
}

/// A peer can roll back to any slot, also one whose time no clock can show. That is no
/// point of its chain, which ends the session (`RolledBackPastIntersection`) before the
/// age of any header is asked for (`attemptRollback` comes first, `Client.hs`
/// L1549-1591). On its chain the rewound header is too old here.
#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_off_the_chain_is_refused_before_its_age_is_judged() {
    let mut h = Harness::new_with(CONWAY.1, K, dugite_storage::StorageConfig::default()).await;
    let tip = late_tip(&mut h).await;
    let (_, _, header) = honest_chain(&h, tip).await.0.remove(0);
    let (intersection, tip_hash) = (*tip.1.as_bytes(), *tip.1.as_bytes());
    let back_to = |slot: u64, hash: [u8; 32]| ChainSyncMessage::MsgRollBackward {
        point: dugite_network::codec::Point::Specific(slot, hash),
        tip_slot: tip.0,
        tip_hash,
        tip_block_number: 1,
    };
    let past = super::super::sync::ChainSyncClientResult::RolledBackPastIntersection;
    for (slot, hash, off_chain) in [
        (10_000_000_000_000, [7; 32], true),
        (u64::MAX, [7; 32], true),
        (tip.0, [7; 32], true),
        (tip.0, intersection, false),
    ] {
        let mut lc = manager(&h, tip.0).await;
        lc.historicity_cutoff_secs = Some(3_600);
        let genesis = start_governor(&h, &mut lc).await;
        let addr: SocketAddr = "127.0.0.1:39881".parse().unwrap();
        let mut replies = vec![
            back_to(tip.0, intersection),
            ChainSyncMessage::MsgRollForward {
                header: header.clone(),
                tip_slot: tip.0,
                tip_hash,
                tip_block_number: 1,
            },
            back_to(slot, hash),
            ChainSyncMessage::MsgAwaitReply,
        ];
        // For the requests that are out when the session ends.
        replies.extend((0..1_000).map(|_| back_to(tip.0, intersection)));
        let (server, task, _cancel) = connect(&mut lc, addr, |egress, ingress| {
            answer(egress, ingress, tip, replies)
        });
        let outcome = tokio::time::timeout(Duration::from_secs(20), task).await;
        let outcome = outcome.expect("the session ends").expect("no panic");
        let case = format!("slot {slot}: {outcome:?}");
        assert_eq!(
            lc.metrics.chainsync_sessions_ended(past),
            u64::from(off_chain),
            "{case}"
        );
        match outcome {
            ClientProtocolOutcome::Ended => assert!(off_chain, "{case}"),
            ClientProtocolOutcome::Failed(why) => assert!(
                !off_chain && why.contains("historical MsgRollBackward"),
                "{case}"
            ),
        }
        server.abort();
        genesis.task.abort();
    }
}

/// A signed header whose VRF key is not the pool's is refused by the stake distribution of
/// our ledger. That is a failure of the peer also when we have applied no block since the
/// start, as in cardano-node: its connection is closed. The header is not followed.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_by_the_state_we_started_from_is_a_failure_of_the_peer() {
    let mut h = Harness::new_with(CONWAY.1, K, dugite_storage::StorageConfig::default()).await;
    let tip = late_tip(&mut h).await;
    let bad = signed_block(&h, CONWAY, tip.0 + 1, 2, tip.1, |hd| hd.vrf_vkey[0] ^= 1).await;
    let bad = served(&h, &bad);
    let mut lc = manager(&h, tip.0).await;
    // A start from the ledger state as it is: no block is applied on this one.
    let shadow = super::super::header_shadow::HeaderShadow::new(lc.metrics.clone());
    shadow.publish(&*h.node.ledger_state.read().await);
    lc.header_shadow = Arc::new(shadow);
    let addr: SocketAddr = "127.0.0.1:39881".parse().unwrap();
    let (server, task, _cancel) = start(&mut lc, addr, tip, vec![bad]);
    let outcome = tokio::time::timeout(Duration::from_secs(20), task)
        .await
        .expect("the session ends")
        .unwrap();
    match &outcome {
        ClientProtocolOutcome::Failed(why) => assert!(why.contains("is not valid"), "{why}"),
        ClientProtocolOutcome::Ended => panic!("the peer keeps its connection"),
    }
    let queued = lc.candidate_chains.read().await;
    assert!(
        queued
            .get(&addr)
            .is_none_or(|c| c.pending_headers.is_empty()),
        "nothing is fetched from it"
    );
    drop(queued);
    server.abort();

    // It was our only peer, which the operator is told after five minutes. Not while we
    // follow another one that has not been refused.
    let (log, _guard) = super::super::header_shadow_tests::Log::start();
    let later = tokio::time::Instant::now() + Duration::from_secs(301);
    let other: SocketAddr = "127.0.0.1:39882".parse().unwrap();
    let follows = CandidateChainState {
        intersected: true,
        ..Default::default()
    };
    lc.candidate_chains.write().await.insert(other, follows);
    lc.notice_if_every_peer_is_refused(later).await;
    assert_eq!(log.take(), "");
    lc.candidate_chains.write().await.remove(&other);
    lc.notice_if_every_peer_is_refused(later).await;
    let error = log.take();
    assert!(
        error.contains("Either the peers or this node's own state are wrong"),
        "{error}"
    );
}

/// A header that finds no room for its check for 300 s ends the session, unjudged,
/// and the peer is not held to account.
#[test]
fn a_header_nobody_could_check_does_not_go_on() {
    // A block is applied with several threads, the clock stands still with one only.
    let applies = tokio::runtime::Runtime::new().unwrap();
    let (h, tip, headers) = applies.block_on(async {
        let mut h = Harness::new_with(CONWAY.1, K, dugite_storage::StorageConfig::default()).await;
        let tip = late_tip(&mut h).await;
        // The later ones answer the requests that are out when the session ends.
        let headers = honest_chain(&h, tip).await.0;
        (h, tip, headers)
    });
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(nobody_could_check(&h, tip, headers));
}

async fn nobody_could_check(h: &Harness, tip: (u64, Hash32), headers: Served) {
    let mut lc = manager(h, tip.0).await;
    let (log, _guard) = super::super::header_shadow_tests::Log::start();
    let permits = h.node.header_shadow.permits();
    let all = u32::try_from(permits.available_permits()).unwrap();
    let _held = permits.acquire_many_owned(all).await.unwrap();

    let addr: SocketAddr = "127.0.0.1:39861".parse().unwrap();
    let start_at = tokio::time::Instant::now();
    let (server, task, _cancel) = start(&mut lc, addr, tip, headers);
    let outcome = task.await.unwrap();
    assert!(start_at.elapsed() >= super::super::header_wait::OWN_CHAIN_STALL);
    assert!(
        matches!(outcome, ClientProtocolOutcome::Ended),
        "the peer is not blamed: {outcome:?}"
    );
    let stalled = super::super::sync::ChainSyncClientResult::OwnChainStalled;
    assert_eq!(lc.metrics.chainsync_sessions_ended(stalled), 1);
    let m = &h.node.metrics;
    let read = |n: &std::sync::atomic::AtomicU64| n.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(read(&m.header_check_unmeasured_unfinished_total), 1);
    assert_eq!(read(&m.header_check_received_total), 1);
    let queued = lc.candidate_chains.read().await;
    assert!(
        queued
            .get(&addr)
            .is_none_or(|c| c.pending_headers.is_empty()),
        "nothing is fetched from it"
    );
    drop(queued);
    server.abort();

    // Once can pass. When it is so again with our only peer, and our ledger has stood still,
    // the operator is told that it is this node. Not while we follow another peer, which may have nothing to send.
    let other: SocketAddr = "127.0.0.1:39862".parse().unwrap();
    let follows = CandidateChainState {
        intersected: true,
        ..Default::default()
    };
    log.take();
    let now = tokio::time::Instant::now() + Duration::from_secs(420);
    lc.notice_if_our_state_ends_every_session(now).await;
    assert_eq!(log.take(), "", "once");
    lc.header_shadow.stalled(addr, now);
    lc.candidate_chains.write().await.insert(other, follows);
    lc.notice_if_our_state_ends_every_session(now).await;
    assert_eq!(log.take(), "", "another peer is followed");
    lc.candidate_chains.write().await.remove(&other);
    lc.notice_if_our_state_ends_every_session(now).await;
    let error = log.take();
    for part in [
        " ERROR ",
        "sessions=2 peers=1 minutes=7",
        "no peer is at fault",
    ] {
        assert!(error.contains(part), "no {part} in {error}");
    }
}

/// While our own epoch change holds the ledger and the store for seconds, an honest
/// peer goes on or waits. It is never at fault for it.
#[tokio::test(flavor = "multi_thread")]
async fn an_honest_peer_outlasts_our_own_epoch_change() {
    let mut h = Harness::new_with(CONWAY.1, K, dugite_storage::StorageConfig::default()).await;
    let tip = late_tip(&mut h).await;
    let headers = honest_chain(&h, tip).await.0;
    let mut lc = manager(&h, tip.0).await;
    let genesis = start_governor(&h, &mut lc).await;
    let ledger = h.node.ledger_state.clone().write_owned().await;
    let chain_db = h.node.chain_db.clone();
    let store = chain_db.write().await;

    let addr: SocketAddr = "127.0.0.1:39871".parse().unwrap();
    let registry = lc.peer_registry.clone();
    let (server, task, cancel) = start(&mut lc, addr, tip, headers.clone());
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(!task.is_finished());
    drop((ledger, store));
    eventually("the whole chain is taken in", || {
        registry
            .get(&addr)
            .is_some_and(|p| p.fragment_snapshot().len() == headers.len())
    })
    .await;
    assert!(!task.is_finished(), "the peer is not blamed");
    let refused = &h.node.metrics.header_check_refused_total;
    assert_eq!(refused.load(std::sync::atomic::Ordering::Relaxed), 0);
    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    server.abort();
    genesis.task.abort();
}

/// Chain selection prefers the higher block number, then the higher opcert number of one
/// pool, then the lower VRF output. A header that gives itself a better one is no
/// candidate, although its signature is right. The honest header of the slot is one.
#[tokio::test(flavor = "multi_thread")]
async fn a_header_that_only_claims_to_win_the_selection_is_no_candidate() {
    let mut h = Harness::new_with(CONWAY.1, K, dugite_storage::StorageConfig::default()).await;
    h.node.consensus.set_strict_verification(true);
    let tip = h.bootstrap(CONWAY.0, CONWAY.1).await;
    let (cbor, honest) = won(&h, CONWAY, tip.0 + 1, (2, tip.1), WIRE_CONWAY).await;
    let slot = honest.0;
    // It still wins the slot.
    let lower = (0u8..=255)
        .map(|b| vec![b; 64])
        .find(|output| wins(output))
        .expect("half of all outputs win");
    let honest_output = h.decode(&cbor).unwrap().header.vrf_result.output;
    assert!(lower < honest_output, "control");

    type Edit = Box<dyn FnOnce(&mut BlockHeader)>;
    let claims: [(&str, u64, Edit); 4] = [
        (
            "a lower VRF output",
            2,
            Box::new(move |hd| hd.vrf_result.output = lower),
        ),
        (
            "a higher opcert number",
            2,
            Box::new(|hd| hd.operational_cert.sequence_number += 1),
        ),
        ("the next block number", 3, Box::new(|_| {})),
        ("a block number k higher", 2 + K, Box::new(|_| {})),
    ];
    for (i, (claim, number, edit)) in claims.into_iter().enumerate() {
        let forged = signed_block(&h, CONWAY, slot, number, tip.1, edit).await;
        let end = offer(&h, tip, 40_101 + i as u16, served(&h, &forged)).await;
        assert_eq!(end, Err(()), "{claim}");
    }
    assert_eq!(offer(&h, tip, 40_110, honest).await, Ok(()), "control");
}
