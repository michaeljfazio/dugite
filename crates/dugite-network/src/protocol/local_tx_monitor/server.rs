//! LocalTxMonitor server — snapshot-based mempool monitoring.
//!
//! Captures a mempool snapshot on MsgAcquire. All subsequent queries
//! (MsgNextTx, MsgHasTx, MsgGetSizes) operate on that frozen snapshot.

use minicbor::{Decoder, Encoder};
use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use crate::error::ProtocolError;
use crate::mux::channel::MuxChannel;
use crate::MempoolProvider;
use dugite_primitives::era::Era;
use dugite_primitives::transaction::Transaction;

// Message tags
const TAG_DONE: u64 = 0;
const TAG_ACQUIRE: u64 = 1; // Also MsgAwaitAcquire (same tag, different state)
const TAG_ACQUIRED: u64 = 2;
const TAG_RELEASE: u64 = 3;
const TAG_NEXT_TX: u64 = 5;
const TAG_REPLY_NEXT_TX: u64 = 6;
const TAG_HAS_TX: u64 = 7;
const TAG_REPLY_HAS_TX: u64 = 8;
const TAG_GET_SIZES: u64 = 9;
const TAG_REPLY_GET_SIZES: u64 = 10;

/// How often a client's `MsgAwaitAcquire` looks for a change of the mempool.
const AWAIT_POLL: Duration = Duration::from_millis(50);

/// Snapshot of mempool state at a point in time.
struct MonitorSnapshot {
    /// Transaction hashes in the snapshot.
    tx_hashes: Vec<[u8; 32]>,
    /// The transactions of `tx_hashes`, shared with the pool. A client holds one snapshot at a
    /// time, so what it keeps alive is at most one full pool.
    txs: Vec<Arc<Transaction>>,
    /// Set for O(1) membership checks.
    tx_set: HashSet<[u8; 32]>,
    /// Haskell's `msNumBytes`: the sum of every transaction's charge (`sizeTxF` + 4), the
    /// `sizeInBytes` of `MsgReplyGetSizes`.
    charged_bytes: usize,
    /// Haskell's `txMeasureByteSize capacity`: the byte capacity read WITH the snapshot, the
    /// `capacityInBytes` of `MsgReplyGetSizes`. Not re-read later: `recvMsgGetSizes` reads
    /// nothing from the mempool (ouroboros-consensus `LocalTxMonitor/Server.hs` L37-43, L66-74).
    capacity_bytes: usize,
    /// Index of next tx to yield for MsgNextTx.
    next_tx_index: usize,
    /// The slot of the snapshot, as `MsgAcquired` gave it.
    slot: u64,
}

/// The bytes of a pooled `tx` for a client: as they were submitted or, from Dijkstra on, as a
/// block has them, with the result of phase 2 (`EraLocalTxMonitorTx`, ouroboros-consensus 6.1.0.0
/// `Shelley/Eras.hs` L169-176).
fn monitored_tx(tx: &Transaction) -> Option<Cow<'_, [u8]>> {
    let submitted = tx.raw_cbor.as_deref()?;
    if tx.era < Era::Dijkstra {
        return Some(Cow::Borrowed(submitted));
    }
    let mut in_block = Vec::with_capacity(submitted.len() + 1);
    dugite_serialization::encode::encode_dijkstra_transaction_in_block(&mut in_block, tx);
    Some(Cow::Owned(in_block))
}

/// LocalTxMonitor server.
pub struct LocalTxMonitorServer;

impl LocalTxMonitorServer {
    /// Run the LocalTxMonitor server loop.
    pub async fn run<M: MempoolProvider>(
        channel: &mut MuxChannel,
        mempool: &M,
    ) -> Result<(), ProtocolError> {
        let mut snapshot: Option<MonitorSnapshot> = None;

        loop {
            let msg_bytes = channel.recv().await.map_err(ProtocolError::from)?;
            let mut dec = Decoder::new(&msg_bytes);

            let _arr_len = dec.array().map_err(|e| ProtocolError::CborDecode {
                protocol: "LocalTxMonitor",
                reason: e.to_string(),
            })?;
            let tag = dec.u64().map_err(|e| ProtocolError::CborDecode {
                protocol: "LocalTxMonitor",
                reason: e.to_string(),
            })?;

            match tag {
                TAG_DONE => {
                    return Ok(());
                }
                TAG_ACQUIRE => {
                    // The same tag is MsgAcquire in StIdle and MsgAwaitAcquire in
                    // StAcquired. The second is answered only once the mempool is
                    // no longer the one the client has: `check (not (snapshot
                    // `isSameSnapshot` snapshot'))`, the same txs and the same
                    // slot (ouroboros-consensus 5.5.0.0
                    // `MiniProtocol/LocalTxMonitor/Server.hs` L89-98, L104-110).
                    // The mempool has no way to wait for a change, so look for one
                    // every `AWAIT_POLL`. If the client goes, the connection ends
                    // this task.
                    let snap = loop {
                        if snapshot.is_some() {
                            tokio::time::sleep(AWAIT_POLL).await;
                        }
                        let snap = mempool.snapshot();
                        let same = snapshot.as_ref().is_some_and(|had: &MonitorSnapshot| {
                            had.slot == snap.slot
                                && had.tx_hashes.len() == snap.tx_hashes.len()
                                && had
                                    .tx_hashes
                                    .iter()
                                    .zip(&snap.tx_hashes)
                                    .all(|(had, now)| had.as_slice() == now.as_ref() as &[u8])
                        });
                        if !same {
                            break snap;
                        }
                    };

                    // Convert tx hashes to [u8; 32] arrays
                    let tx_hashes: Vec<[u8; 32]> = snap
                        .tx_hashes
                        .iter()
                        .map(|h| {
                            let mut arr = [0u8; 32];
                            arr.copy_from_slice(h.as_ref());
                            arr
                        })
                        .collect();
                    let tx_set: HashSet<[u8; 32]> = tx_hashes.iter().copied().collect();

                    snapshot = Some(MonitorSnapshot {
                        tx_hashes,
                        txs: snap.txs,
                        tx_set,
                        charged_bytes: snap.charged_bytes,
                        capacity_bytes: snap.capacity_bytes,
                        next_tx_index: 0,
                        slot: snap.slot,
                    });

                    // Send MsgAcquired(slot)
                    let mut buf = Vec::new();
                    let mut enc = Encoder::new(&mut buf);
                    enc.array(2).expect("infallible");
                    enc.u64(TAG_ACQUIRED).expect("infallible");
                    enc.u64(snap.slot).expect("infallible");
                    channel.send(buf).await.map_err(ProtocolError::from)?;
                }
                TAG_RELEASE => {
                    // #880: MsgRelease has client agency only in StAcquired.
                    // Reject it from StIdle (no snapshot held) with a
                    // StateViolation, mirroring the strict MsgNextTx handling —
                    // Haskell only permits MsgRelease from StAcquired.
                    if snapshot.is_none() {
                        return Err(ProtocolError::StateViolation {
                            protocol: "LocalTxMonitor",
                            expected: "StAcquired".to_string(),
                            actual: "StIdle (no snapshot)".to_string(),
                        });
                    }
                    // Release the snapshot, return to StIdle
                    snapshot = None;
                }
                TAG_NEXT_TX => {
                    let snap = snapshot.as_mut().ok_or(ProtocolError::StateViolation {
                        protocol: "LocalTxMonitor",
                        expected: "StAcquired".to_string(),
                        actual: "StIdle (no snapshot)".to_string(),
                    })?;

                    let mut buf = Vec::new();
                    let mut enc = Encoder::new(&mut buf);

                    // `recvMsgNextTx` serves the snapshot's own txs and reads nothing from the
                    // mempool (ouroboros-consensus 5.5.0.0 `LocalTxMonitor/Server.hs`
                    // L54-61): a tx that has left the pool since the acquire is still sent.
                    // Only a tx built in memory has no bytes to send.
                    let next = snap
                        .txs
                        .get(snap.next_tx_index)
                        .and_then(|tx| Some((tx.era, monitored_tx(tx)?)));
                    snap.next_tx_index += 1;
                    if let Some((era, tx_cbor)) = next {
                        // #874: MsgReplyNextTx present = [6, <GenTx>] where
                        // <GenTx> is the era-tagged CBOR-in-CBOR form
                        // cardano-node uses (byte-identical to MsgSubmitTx),
                        // so ogmios and other Haskell mempool monitors can
                        // decode it:
                        //   [6, [era_index, tag(24) bstr(tx_cbor)]]
                        // The HFC era index is 0-based (Conway=6); the
                        // per-era Shelley GenTx ToCBOR wraps the tx in
                        // tag(24). Previously we emitted a bare bytestring
                        // [6, bstr(tx)] which no Haskell decoder accepts.
                        enc.array(2).expect("infallible");
                        enc.u64(TAG_REPLY_NEXT_TX).expect("infallible");
                        enc.array(2).expect("infallible");
                        enc.u32(era.to_era_index()).expect("infallible");
                        enc.tag(minicbor::data::Tag::new(24)).expect("infallible");
                        enc.bytes(&tx_cbor).expect("infallible");
                    } else {
                        // No more transactions — MsgReplyNextTx with no tx
                        enc.array(1).expect("infallible");
                        enc.u64(TAG_REPLY_NEXT_TX).expect("infallible");
                    }
                    channel.send(buf).await.map_err(ProtocolError::from)?;
                }
                TAG_HAS_TX => {
                    let snap = snapshot.as_ref().ok_or(ProtocolError::StateViolation {
                        protocol: "LocalTxMonitor",
                        expected: "StAcquired".to_string(),
                        actual: "StIdle (no snapshot)".to_string(),
                    })?;

                    // MsgHasTx = [7, GenTxId]. For a Cardano HFC block the
                    // GenTxId is a `OneEraGenTxId`, which is an ARRAY
                    // `[era_index, bstr(32)]` — NOT a bare byte string.
                    //
                    // Captured off the wire from cardano-cli 11.0.1
                    // (`query tx-mempool ... tx-exists`), Conway:
                    //
                    //   82 07 82 06 5820 <32-byte txid>
                    //   ^^ ^^ ^^ ^^ ^^^^
                    //   |  |  |  |  +-- bstr(32) the tx id
                    //   |  |  |  +----- era index 6 = Conway
                    //   |  |  +-------- array(2) : the OneEraGenTxId
                    //   |  +----------- 7 = MsgHasTx
                    //   +-------------- array(2)
                    //
                    // This decoder previously read a bare `bstr`, so the real
                    // message failed to decode and NO REPLY WAS EVER SENT —
                    // `cardano-cli ... tx-exists` hung indefinitely against
                    // dugite while `info` and `next-tx` worked. The unit test
                    // helper encoded the bare form too, so the tests PINNED
                    // the bug rather than catching it (the #948 shape).
                    //
                    // The bare form is still accepted: it costs one branch,
                    // and rejecting it would break any client written against
                    // dugite's previous behaviour. The era index is read and
                    // discarded — a tx id is era-agnostic, and Haskell's
                    // `HasTx` likewise only compares the hash.
                    let mut tx_id = [0u8; 32];
                    match dec.datatype() {
                        Ok(minicbor::data::Type::Array) => {
                            dec.array().map_err(|e| ProtocolError::CborDecode {
                                protocol: "LocalTxMonitor",
                                reason: format!("MsgHasTx GenTxId array header: {e}"),
                            })?;
                            let _era = dec.u32().map_err(|e| ProtocolError::CborDecode {
                                protocol: "LocalTxMonitor",
                                reason: format!("MsgHasTx GenTxId era index: {e}"),
                            })?;
                            let b = dec.bytes().map_err(|e| ProtocolError::CborDecode {
                                protocol: "LocalTxMonitor",
                                reason: format!("MsgHasTx GenTxId hash: {e}"),
                            })?;
                            if b.len() == 32 {
                                tx_id.copy_from_slice(b);
                            }
                        }
                        _ => {
                            let b = dec.bytes().map_err(|e| ProtocolError::CborDecode {
                                protocol: "LocalTxMonitor",
                                reason: format!("MsgHasTx tx id (bare form): {e}"),
                            })?;
                            if b.len() == 32 {
                                tx_id.copy_from_slice(b);
                            }
                        }
                    }

                    let has = snap.tx_set.contains(&tx_id);
                    tracing::debug!(
                        queried_txid = %hex::encode(tx_id),
                        snapshot_size = snap.tx_hashes.len(),
                        result = has,
                        "LocalTxMonitor has-tx query"
                    );

                    // MsgReplyHasTx(bool)
                    let mut buf = Vec::new();
                    let mut enc = Encoder::new(&mut buf);
                    enc.array(2).expect("infallible");
                    enc.u64(TAG_REPLY_HAS_TX).expect("infallible");
                    enc.bool(has).expect("infallible");
                    channel.send(buf).await.map_err(ProtocolError::from)?;
                }
                TAG_GET_SIZES => {
                    let snap = snapshot.as_ref().ok_or(ProtocolError::StateViolation {
                        protocol: "LocalTxMonitor",
                        expected: "StAcquired".to_string(),
                        actual: "StIdle (no snapshot)".to_string(),
                    })?;

                    // MsgReplyGetSizes = [10, [capacityInBytes, sizeInBytes, numberOfTxs]], each a
                    // Word32 (ouroboros-network `LocalTxMonitor/Codec.hs` L95-101). All three come
                    // from the snapshot taken at MsgAcquire. Haskell's byte sums are Word32 with
                    // overflow ignored, i.e. they wrap; `as u32` does the same.
                    let mut buf = Vec::new();
                    let mut enc = Encoder::new(&mut buf);
                    enc.array(2).expect("infallible");
                    enc.u64(TAG_REPLY_GET_SIZES).expect("infallible");
                    enc.array(3).expect("infallible");
                    enc.u32(snap.capacity_bytes as u32).expect("infallible");
                    enc.u32(snap.charged_bytes as u32).expect("infallible");
                    enc.u32(snap.tx_hashes.len() as u32).expect("infallible");
                    channel.send(buf).await.map_err(ProtocolError::from)?;
                }
                _ => {
                    return Err(ProtocolError::InvalidMessage {
                        protocol: "LocalTxMonitor",
                        tag: tag as u8,
                        reason: format!("unexpected message tag: {tag}"),
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use dugite_primitives::hash::Hash;
    use dugite_primitives::mempool::{
        MempoolAddError, MempoolAddResult, MempoolProvider, MempoolSnapshot,
    };
    use dugite_primitives::value::Lovelace;
    use std::collections::HashMap;
    use std::sync::atomic::AtomicUsize;
    use tokio::sync::mpsc;

    // ─── Test infrastructure ─────────────────────────────────────────────────

    /// The mock charges each tx its length plus this (Conway: `sizeTxF + 4` is the wire length
    /// plus 3), and holds `cap * MOCK_BYTES_PER_CAP_UNIT + MOCK_CAP_BYTES_EXTRA` bytes, so the
    /// charged sum, the wire sum, the tx count and the byte capacity can never coincide.
    const MOCK_TX_CHARGE_EXTRA: usize = 3;
    const MOCK_BYTES_PER_CAP_UNIT: usize = 1000;
    const MOCK_CAP_BYTES_EXTRA: usize = 7;

    type MockTxs = Arc<std::sync::Mutex<HashMap<[u8; 32], (Vec<u8>, usize)>>>;

    /// Mock mempool for testing. Stores tx hashes, CBOR bytes, and sizes.
    struct MockMempool {
        /// Transaction data: hash → (cbor_bytes, size).
        txs: MockTxs,
        /// Capacity in transactions.
        cap: usize,
        slot: Arc<std::sync::atomic::AtomicU64>,
    }

    impl MockMempool {
        fn new(cap: usize) -> Self {
            Self {
                txs: MockTxs::default(),
                cap,
                slot: Arc::new(10.into()),
            }
        }

        fn with_txs(txs: Vec<([u8; 32], Vec<u8>)>, cap: usize) -> Self {
            let mut map = HashMap::new();
            for (hash, cbor) in txs {
                let size = cbor.len();
                map.insert(hash, (cbor, size));
            }
            Self {
                txs: Arc::new(std::sync::Mutex::new(map)),
                cap,
                slot: Arc::new(10.into()),
            }
        }
    }

    impl MempoolProvider for MockMempool {
        fn add_tx(
            &self,
            _: Hash<32>,
            _: Transaction,
            _: usize,
        ) -> Result<MempoolAddResult, MempoolAddError> {
            Ok(MempoolAddResult::Added)
        }
        fn add_tx_with_fee(
            &self,
            _: Hash<32>,
            _: Transaction,
            _: usize,
            _: Lovelace,
        ) -> Result<MempoolAddResult, MempoolAddError> {
            Ok(MempoolAddResult::Added)
        }
        fn contains(&self, tx_hash: &Hash<32>) -> bool {
            self.txs.lock().unwrap().contains_key(&tx_hash.0)
        }
        fn get_tx(&self, tx_hash: &Hash<32>) -> Option<Transaction> {
            self.txs.lock().unwrap().get(&tx_hash.0).map(|_| {
                let mut tx = Transaction::empty_with_hash(*tx_hash);
                tx.era = dugite_primitives::era::Era::Conway;
                tx
            })
        }
        fn get_tx_size(&self, tx_hash: &Hash<32>) -> Option<usize> {
            self.txs.lock().unwrap().get(&tx_hash.0).map(|(_, s)| *s)
        }
        fn get_tx_cbor(&self, tx_hash: &Hash<32>) -> Option<Vec<u8>> {
            self.txs
                .lock()
                .unwrap()
                .get(&tx_hash.0)
                .map(|(cbor, _)| cbor.clone())
        }
        fn tx_hashes_ordered(&self) -> Vec<Hash<32>> {
            self.txs
                .lock()
                .unwrap()
                .keys()
                .map(|k| Hash::from_bytes(*k))
                .collect()
        }
        fn len(&self) -> usize {
            self.txs.lock().unwrap().len()
        }
        fn total_bytes(&self) -> usize {
            self.txs.lock().unwrap().values().map(|(_, s)| s).sum()
        }
        fn capacity(&self) -> usize {
            self.cap
        }
        fn charged_bytes(&self) -> usize {
            self.txs
                .lock()
                .unwrap()
                .values()
                .map(|(_, s)| s + MOCK_TX_CHARGE_EXTRA)
                .sum()
        }
        fn capacity_bytes(&self) -> usize {
            self.cap * MOCK_BYTES_PER_CAP_UNIT + MOCK_CAP_BYTES_EXTRA
        }
        fn snapshot(&self) -> MempoolSnapshot {
            let (tx_hashes, txs): (Vec<_>, Vec<_>) = self
                .txs
                .lock()
                .unwrap()
                .iter()
                .map(|(id, (cbor, _))| {
                    let mut tx = Transaction::empty_with_hash(Hash::from_bytes(*id));
                    tx.era = dugite_primitives::era::Era::Conway;
                    tx.raw_cbor = Some(cbor.clone());
                    (tx.hash, Arc::new(tx))
                })
                .unzip();
            MempoolSnapshot {
                tx_count: tx_hashes.len(),
                total_bytes: self.total_bytes(),
                charged_bytes: self.charged_bytes(),
                capacity_bytes: self.capacity_bytes(),
                slot: self.slot.load(std::sync::atomic::Ordering::SeqCst),
                tx_hashes,
                txs,
            }
        }
    }

    /// Create a test MuxChannel with egress receiver and ingress sender.
    fn make_test_channel() -> (
        MuxChannel,
        mpsc::Receiver<(u16, crate::mux::Direction, Bytes)>,
        mpsc::Sender<Bytes>,
    ) {
        let (egress_tx, egress_rx) = mpsc::channel(64);
        let (ingress_tx, ingress_rx) = mpsc::channel(64);
        let channel = MuxChannel::new(
            9, // LocalTxMonitor protocol ID
            crate::mux::Direction::ResponderDir,
            egress_tx,
            ingress_rx,
            1_000_000,
            Arc::new(AtomicUsize::new(0)),
        );
        (channel, egress_rx, ingress_tx)
    }

    /// CBOR-encode a message with the given tag and no extra fields.
    fn encode_tag_only(tag: u64) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(1).unwrap();
        enc.u64(tag).unwrap();
        buf
    }

    /// CBOR-encode MsgHasTx exactly as cardano-cli 11.0.1 puts it on the wire:
    /// `[7, [era_index, bstr(32)]]`.
    ///
    /// The previous version of this helper emitted a BARE `[7, bstr(32)]`,
    /// matching what the server's decoder happened to expect rather than what
    /// any real client sends. Both halves agreed, both were wrong, and the
    /// tests passed while `cardano-cli ... tx-exists` hung forever against a
    /// live node. Encoding the true wire bytes here is what makes these tests
    /// capable of failing.
    fn encode_has_tx(tx_hash: &[u8; 32]) -> Vec<u8> {
        encode_has_tx_era(tx_hash, 6) // 6 = Conway
    }

    fn encode_has_tx_era(tx_hash: &[u8; 32], era: u32) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u64(TAG_HAS_TX).unwrap();
        enc.array(2).unwrap();
        enc.u32(era).unwrap();
        enc.bytes(tx_hash).unwrap();
        buf
    }

    /// The legacy bare form, still accepted for backward compatibility.
    fn encode_has_tx_bare(tx_hash: &[u8; 32]) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u64(TAG_HAS_TX).unwrap();
        enc.bytes(tx_hash).unwrap();
        buf
    }

    /// Decode the tag from a CBOR response.
    fn decode_tag(data: &[u8]) -> u64 {
        let mut dec = Decoder::new(data);
        dec.array().unwrap();
        dec.u64().unwrap()
    }

    /// Send bytes through ingress channel.
    async fn send_raw(ingress_tx: &mpsc::Sender<Bytes>, data: Vec<u8>) {
        ingress_tx.send(Bytes::from(data)).await.unwrap();
    }

    /// Receive response bytes from egress channel.
    async fn recv_raw(
        egress_rx: &mut mpsc::Receiver<(u16, crate::mux::Direction, Bytes)>,
    ) -> Vec<u8> {
        let (_, _, bytes) = egress_rx.recv().await.unwrap();
        bytes.to_vec()
    }

    // ─── MsgAcquire / MsgAcquired tests ──────────────────────────────────────

    #[tokio::test]
    async fn acquire_returns_acquired_with_slot() {
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let mempool = MockMempool::new(100);
        mempool.slot.store(42, std::sync::atomic::Ordering::SeqCst);

        let handle =
            tokio::spawn(async move { LocalTxMonitorServer::run(&mut channel, &mempool).await });

        // Send MsgAcquire (tag 1).
        send_raw(&ingress_tx, encode_tag_only(TAG_ACQUIRE)).await;

        // Should receive MsgAcquired(slot).
        let resp = recv_raw(&mut egress_rx).await;
        let mut dec = Decoder::new(&resp);
        dec.array().unwrap();
        let tag = dec.u64().unwrap();
        assert_eq!(tag, TAG_ACQUIRED);
        let slot = dec.u64().unwrap();
        assert_eq!(slot, 42);

        // Send MsgDone.
        send_raw(&ingress_tx, encode_tag_only(TAG_DONE)).await;
        handle.await.unwrap().unwrap();
    }

    // ─── MsgAwaitAcquire tests ───────────────────────────────────────────────

    /// A client that has the mempool's present state is not answered until the
    /// state changes: by its txs, or by its slot alone (`isSameSnapshot`).
    #[tokio::test(start_paused = true)]
    async fn await_acquire_waits_for_another_snapshot() {
        use std::sync::atomic::Ordering;
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let mempool = MockMempool::with_txs(vec![([1; 32], vec![0xAA])], 100);
        let txs = mempool.txs.clone();
        let slot = mempool.slot.clone();
        let handle =
            tokio::spawn(async move { LocalTxMonitorServer::run(&mut channel, &mempool).await });
        let acquired = |slot: u8| vec![0x82, 0x02, slot];
        send_raw(&ingress_tx, encode_tag_only(TAG_ACQUIRE)).await;
        assert_eq!(recv_raw(&mut egress_rx).await, acquired(10));

        let changes: [(&str, u8, &dyn Fn()); 4] = [
            ("a new tx", 10, &|| {
                txs.lock().unwrap().insert([2; 32], (vec![0xBB], 1));
            }),
            ("a tx in the place of another", 10, &|| {
                let mut txs = txs.lock().unwrap();
                txs.remove(&[2; 32]);
                txs.insert([3; 32], (vec![0xCC], 1));
            }),
            ("the slot", 11, &|| slot.store(11, Ordering::SeqCst)),
            ("an empty mempool", 11, &|| txs.lock().unwrap().clear()),
        ];
        for (what, slot, change) in changes {
            send_raw(&ingress_tx, encode_tag_only(TAG_ACQUIRE)).await;
            let early =
                tokio::time::timeout(Duration::from_secs(600), recv_raw(&mut egress_rx)).await;
            assert!(early.is_err(), "answered before {what}: {early:?}");
            change();
            let reply = tokio::time::timeout(Duration::from_secs(1), recv_raw(&mut egress_rx));
            assert_eq!(reply.await.expect(what), acquired(slot), "{what}");
        }

        // A released client asks anew, and is answered at once.
        send_raw(&ingress_tx, encode_tag_only(TAG_RELEASE)).await;
        send_raw(&ingress_tx, encode_tag_only(TAG_ACQUIRE)).await;
        assert_eq!(recv_raw(&mut egress_rx).await, acquired(11));
        send_raw(&ingress_tx, encode_tag_only(TAG_DONE)).await;
        handle.await.unwrap().unwrap();
    }

    // ─── MsgHasTx tests ─────────────────────────────────────────────────────

    /// GOLDEN — the exact bytes cardano-cli 11.0.1 puts on the wire.
    ///
    /// Captured with a unix-socket proxy sitting between
    /// `cardano-cli conway query tx-mempool --socket-path <sock> tx-exists <id>`
    /// and a live cardano-node 11.0.1 on the devnet:
    ///
    ///   [cli->node] proto=9 len=38
    ///     hex=8207820658200bece18e734ce8e83f662dfa904925ce25a695b8999e3d6a7ff2539e0efe5482
    ///   [node->cli] proto=9 len=3 hex=8208f4          <- [8, false]
    ///
    /// dugite answered the identical request with NOTHING, and the client hung
    /// indefinitely. A same-process round-trip could never have caught that:
    /// the encoder and decoder in this file agreed with each other on a shape
    /// no real client uses. Pinning the captured bytes is the durable guard.
    #[tokio::test]
    async fn has_tx_decodes_the_real_cardano_cli_wire_bytes() {
        const CAPTURED: &str =
            "8207820658200bece18e734ce8e83f662dfa904925ce25a695b8999e3d6a7ff2539e0efe5482";
        let msg = hex::decode(CAPTURED).expect("valid hex");

        let mut tx_hash = [0u8; 32];
        tx_hash.copy_from_slice(
            &hex::decode("0bece18e734ce8e83f662dfa904925ce25a695b8999e3d6a7ff2539e0efe5482")
                .unwrap(),
        );

        // The tx IS in the mempool, so a correct decode must answer `true`.
        // A decoder that mis-reads the id would answer `false`, and one that
        // fails outright would answer nothing at all.
        let mempool = MockMempool::with_txs(vec![(tx_hash, vec![0x01, 0x02])], 100);
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();

        let handle =
            tokio::spawn(async move { LocalTxMonitorServer::run(&mut channel, &mempool).await });

        send_raw(&ingress_tx, encode_tag_only(TAG_ACQUIRE)).await;
        let _ = recv_raw(&mut egress_rx).await;

        send_raw(&ingress_tx, msg).await;
        let resp = recv_raw(&mut egress_rx).await;

        // cardano-node's reply to the same query shape is `82 08 f4`/`f5`.
        assert_eq!(
            hex::encode(&resp),
            "8208f5",
            "must reply MsgReplyHasTx(true) with the byte shape cardano-node uses"
        );

        send_raw(&ingress_tx, encode_tag_only(TAG_DONE)).await;
        handle.await.unwrap().unwrap();
    }

    /// The legacy bare-bstr form keeps working — dugite accepted it before, and
    /// silently dropping support would be a gratuitous break.
    #[tokio::test]
    async fn has_tx_still_accepts_the_legacy_bare_form() {
        let tx_hash = [0xAA; 32];
        let mempool = MockMempool::with_txs(vec![(tx_hash, vec![0x01, 0x02])], 100);
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();

        let handle =
            tokio::spawn(async move { LocalTxMonitorServer::run(&mut channel, &mempool).await });

        send_raw(&ingress_tx, encode_tag_only(TAG_ACQUIRE)).await;
        let _ = recv_raw(&mut egress_rx).await;

        send_raw(&ingress_tx, encode_has_tx_bare(&tx_hash)).await;
        let resp = recv_raw(&mut egress_rx).await;
        assert_eq!(hex::encode(&resp), "8208f5");

        send_raw(&ingress_tx, encode_tag_only(TAG_DONE)).await;
        handle.await.unwrap().unwrap();
    }

    /// Every era index must decode — the id is era-agnostic and the server must
    /// not special-case Conway.
    #[tokio::test]
    async fn has_tx_accepts_any_era_index() {
        for era in [0u32, 1, 2, 3, 4, 5, 6, 7] {
            let tx_hash = [0xCC; 32];
            let mempool = MockMempool::with_txs(vec![(tx_hash, vec![0x01])], 100);
            let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
            let handle =
                tokio::spawn(
                    async move { LocalTxMonitorServer::run(&mut channel, &mempool).await },
                );

            send_raw(&ingress_tx, encode_tag_only(TAG_ACQUIRE)).await;
            let _ = recv_raw(&mut egress_rx).await;
            send_raw(&ingress_tx, encode_has_tx_era(&tx_hash, era)).await;
            let resp = recv_raw(&mut egress_rx).await;
            assert_eq!(hex::encode(&resp), "8208f5", "era index {era} must decode");

            send_raw(&ingress_tx, encode_tag_only(TAG_DONE)).await;
            handle.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn has_tx_returns_true_for_present_tx() {
        let tx_hash = [0xAA; 32];
        let mempool = MockMempool::with_txs(vec![(tx_hash, vec![0x01, 0x02])], 100);
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();

        let handle =
            tokio::spawn(async move { LocalTxMonitorServer::run(&mut channel, &mempool).await });

        // Acquire snapshot.
        send_raw(&ingress_tx, encode_tag_only(TAG_ACQUIRE)).await;
        let _ = recv_raw(&mut egress_rx).await;

        // Query HasTx for a tx that exists.
        send_raw(&ingress_tx, encode_has_tx(&tx_hash)).await;
        let resp = recv_raw(&mut egress_rx).await;

        let mut dec = Decoder::new(&resp);
        dec.array().unwrap();
        let tag = dec.u64().unwrap();
        assert_eq!(tag, TAG_REPLY_HAS_TX);
        let has = dec.bool().unwrap();
        assert!(has, "should report tx as present");

        send_raw(&ingress_tx, encode_tag_only(TAG_DONE)).await;
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn has_tx_returns_false_for_absent_tx() {
        let mempool = MockMempool::with_txs(vec![([0xAA; 32], vec![0x01])], 100);
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();

        let handle =
            tokio::spawn(async move { LocalTxMonitorServer::run(&mut channel, &mempool).await });

        // Acquire.
        send_raw(&ingress_tx, encode_tag_only(TAG_ACQUIRE)).await;
        let _ = recv_raw(&mut egress_rx).await;

        // Query HasTx for a tx that does NOT exist.
        send_raw(&ingress_tx, encode_has_tx(&[0xBB; 32])).await;
        let resp = recv_raw(&mut egress_rx).await;

        let mut dec = Decoder::new(&resp);
        dec.array().unwrap();
        assert_eq!(dec.u64().unwrap(), TAG_REPLY_HAS_TX);
        assert!(!dec.bool().unwrap(), "should report tx as absent");

        send_raw(&ingress_tx, encode_tag_only(TAG_DONE)).await;
        handle.await.unwrap().unwrap();
    }

    // ─── MsgNextTx tests ────────────────────────────────────────────────────

    #[tokio::test]
    async fn next_tx_iterates_all_then_empty() {
        let tx1_hash = [0x01; 32];
        let tx2_hash = [0x02; 32];
        let tx1_cbor = vec![0xAA, 0xBB];
        let tx2_cbor = vec![0xCC, 0xDD];

        let mempool = MockMempool::with_txs(
            vec![(tx1_hash, tx1_cbor.clone()), (tx2_hash, tx2_cbor.clone())],
            100,
        );
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();

        let handle =
            tokio::spawn(async move { LocalTxMonitorServer::run(&mut channel, &mempool).await });

        // Acquire.
        send_raw(&ingress_tx, encode_tag_only(TAG_ACQUIRE)).await;
        let _ = recv_raw(&mut egress_rx).await;

        // Iterate: should get 2 transactions, then empty.
        // #874: each present reply is [6, [era_index, tag(24) bstr(tx_cbor)]].
        let mut received_cbors = Vec::new();
        for _ in 0..2 {
            send_raw(&ingress_tx, encode_tag_only(TAG_NEXT_TX)).await;
            let resp = recv_raw(&mut egress_rx).await;
            let mut dec = Decoder::new(&resp);
            let arr_len = dec.array().unwrap();
            let tag = dec.u64().unwrap();
            assert_eq!(tag, TAG_REPLY_NEXT_TX);
            if arr_len == Some(2) {
                // GenTx = array(2) [era_index, tag(24) bstr(tx_cbor)].
                assert_eq!(dec.array().unwrap(), Some(2), "GenTx must be array(2)");
                assert_eq!(
                    dec.u32().unwrap(),
                    dugite_primitives::era::Era::Conway.to_era_index(),
                    "era index must be the HFC index (Conway=6)"
                );
                assert_eq!(
                    dec.tag().unwrap().as_u64(),
                    24,
                    "tx must be CBOR-in-CBOR tag(24)"
                );
                let cbor = dec.bytes().unwrap().to_vec();
                received_cbors.push(cbor);
            }
        }
        assert_eq!(received_cbors.len(), 2, "should receive 2 transactions");
        assert!(
            received_cbors.contains(&tx1_cbor) && received_cbors.contains(&tx2_cbor),
            "delivered tx CBORs must round-trip verbatim inside tag(24)"
        );

        // Third NextTx → empty (array len 1, no tx body).
        send_raw(&ingress_tx, encode_tag_only(TAG_NEXT_TX)).await;
        let resp = recv_raw(&mut egress_rx).await;
        let mut dec = Decoder::new(&resp);
        let arr_len = dec.array().unwrap();
        assert_eq!(dec.u64().unwrap(), TAG_REPLY_NEXT_TX);
        assert_eq!(arr_len, Some(1), "empty NextTx reply should be array(1)");

        send_raw(&ingress_tx, encode_tag_only(TAG_DONE)).await;
        handle.await.unwrap().unwrap();
    }

    /// A client gets a Dijkstra transaction with the result of phase 2, which is not in what
    /// was submitted, and an older one as it was submitted.
    #[test]
    fn a_dijkstra_tx_is_served_as_a_block_has_it() {
        for era in [Era::Conway, Era::Dijkstra] {
            for is_valid in [true, false] {
                let tx = Transaction {
                    raw_cbor: Some(vec![0x83, 0xa1, 0x00, 0x01, 0xa0, 0xf6]),
                    raw_body_cbor: Some(vec![0xa1, 0x00, 0x01]),
                    raw_witness_cbor: Some(vec![0xa0]),
                    is_valid,
                    era,
                    ..Transaction::empty_with_hash(Hash::from_bytes([1; 32]))
                };
                let served = monitored_tx(&tx).unwrap();
                if era == Era::Conway {
                    assert_eq!(served, tx.raw_cbor.as_deref().unwrap());
                } else {
                    let flag = if is_valid { 0xf5 } else { 0xf4 };
                    assert_eq!(*served, [0x84, 0xa1, 0x00, 0x01, 0xa0, 0xf6, flag]);
                }
            }
        }
    }

    /// #880: MsgRelease has client agency only in StAcquired — sending it from
    /// StIdle (before any MsgAcquire) must be a protocol StateViolation, not a
    /// silent no-op.
    #[tokio::test]
    async fn release_before_acquire_is_state_violation() {
        let mempool = MockMempool::new(100);
        let (mut channel, _egress_rx, ingress_tx) = make_test_channel();
        let handle =
            tokio::spawn(async move { LocalTxMonitorServer::run(&mut channel, &mempool).await });

        send_raw(&ingress_tx, encode_tag_only(TAG_RELEASE)).await;

        let result = handle.await.unwrap();
        assert!(
            matches!(
                result,
                Err(ProtocolError::StateViolation {
                    protocol: "LocalTxMonitor",
                    ..
                })
            ),
            "MsgRelease from StIdle must be a StateViolation, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn next_tx_empty_mempool() {
        let mempool = MockMempool::new(100);
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();

        let handle =
            tokio::spawn(async move { LocalTxMonitorServer::run(&mut channel, &mempool).await });

        // Acquire.
        send_raw(&ingress_tx, encode_tag_only(TAG_ACQUIRE)).await;
        let _ = recv_raw(&mut egress_rx).await;

        // NextTx on empty snapshot → immediately empty.
        send_raw(&ingress_tx, encode_tag_only(TAG_NEXT_TX)).await;
        let resp = recv_raw(&mut egress_rx).await;
        let mut dec = Decoder::new(&resp);
        let arr_len = dec.array().unwrap();
        assert_eq!(dec.u64().unwrap(), TAG_REPLY_NEXT_TX);
        assert_eq!(arr_len, Some(1), "empty mempool NextTx = array(1)");

        send_raw(&ingress_tx, encode_tag_only(TAG_DONE)).await;
        handle.await.unwrap().unwrap();
    }

    // ─── MsgGetSizes tests ──────────────────────────────────────────────────

    #[tokio::test]
    async fn get_sizes_reports_correct_values() {
        // Create mempool with known sizes.
        let mempool = MockMempool::with_txs(
            vec![
                ([0x01; 32], vec![0; 100]), // 100 bytes
                ([0x02; 32], vec![0; 200]), // 200 bytes
            ],
            500,
        );
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();

        let handle =
            tokio::spawn(async move { LocalTxMonitorServer::run(&mut channel, &mempool).await });

        // Acquire.
        send_raw(&ingress_tx, encode_tag_only(TAG_ACQUIRE)).await;
        let _ = recv_raw(&mut egress_rx).await;

        // GetSizes.
        send_raw(&ingress_tx, encode_tag_only(TAG_GET_SIZES)).await;
        let resp = recv_raw(&mut egress_rx).await;

        // Response: [10, [capacity, total_bytes, tx_count]]
        let mut dec = Decoder::new(&resp);
        dec.array().unwrap(); // outer
        assert_eq!(dec.u64().unwrap(), TAG_REPLY_GET_SIZES);
        dec.array().unwrap(); // inner [capacity, size, count]
        let capacity = dec.u64().unwrap();
        let total_bytes = dec.u64().unwrap();
        let tx_count = dec.u64().unwrap();

        // capacityInBytes is the byte capacity (not the 500-tx count), sizeInBytes the charged
        // sum (100+3 and 200+3, not the 300 wire bytes), numberOfTxs the count.
        assert_eq!(capacity, 500 * 1000 + 7);
        assert_eq!(total_bytes, (100 + 3) + (200 + 3));
        assert_eq!(tx_count, 2);

        send_raw(&ingress_tx, encode_tag_only(TAG_DONE)).await;
        handle.await.unwrap().unwrap();
    }

    // ─── MsgRelease tests ───────────────────────────────────────────────────

    #[tokio::test]
    async fn release_drops_snapshot_and_allows_reacquire() {
        let mempool = MockMempool::with_txs(vec![([0x01; 32], vec![0xAA])], 100);
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();

        let handle =
            tokio::spawn(async move { LocalTxMonitorServer::run(&mut channel, &mempool).await });

        // Acquire.
        send_raw(&ingress_tx, encode_tag_only(TAG_ACQUIRE)).await;
        let _ = recv_raw(&mut egress_rx).await;

        // Release.
        send_raw(&ingress_tx, encode_tag_only(TAG_RELEASE)).await;

        // Re-acquire should succeed.
        send_raw(&ingress_tx, encode_tag_only(TAG_ACQUIRE)).await;
        let resp = recv_raw(&mut egress_rx).await;
        assert_eq!(decode_tag(&resp), TAG_ACQUIRED);

        send_raw(&ingress_tx, encode_tag_only(TAG_DONE)).await;
        handle.await.unwrap().unwrap();
    }

    // ─── MsgAwaitAcquire (re-snapshot) test ─────────────────────────────────

    #[tokio::test]
    async fn await_acquire_from_acquired_state() {
        // MsgAwaitAcquire (tag 1) sent from StAcquired should capture a new snapshot.
        // Both MsgAcquire and MsgAwaitAcquire share tag 1.
        let mempool = MockMempool::with_txs(vec![([0x01; 32], vec![0xAA])], 100);
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();
        let slot = mempool.slot.clone();

        let handle =
            tokio::spawn(async move { LocalTxMonitorServer::run(&mut channel, &mempool).await });

        // First acquire at slot 10.
        send_raw(&ingress_tx, encode_tag_only(TAG_ACQUIRE)).await;
        let resp = recv_raw(&mut egress_rx).await;
        let mut dec = Decoder::new(&resp);
        dec.array().unwrap();
        assert_eq!(dec.u64().unwrap(), TAG_ACQUIRED);
        assert_eq!(dec.u64().unwrap(), 10);

        // Advance slot and re-acquire (MsgAwaitAcquire = same tag 1).
        slot.store(20, std::sync::atomic::Ordering::SeqCst);
        send_raw(&ingress_tx, encode_tag_only(TAG_ACQUIRE)).await;
        let resp = recv_raw(&mut egress_rx).await;
        let mut dec = Decoder::new(&resp);
        dec.array().unwrap();
        assert_eq!(dec.u64().unwrap(), TAG_ACQUIRED);
        assert_eq!(dec.u64().unwrap(), 20, "re-acquire should use new slot");

        send_raw(&ingress_tx, encode_tag_only(TAG_DONE)).await;
        handle.await.unwrap().unwrap();
    }

    // ─── State violation tests ──────────────────────────────────────────────

    #[tokio::test]
    async fn next_tx_without_acquire_returns_state_violation() {
        let mempool = MockMempool::new(100);
        let (mut channel, _egress_rx, ingress_tx) = make_test_channel();

        let handle =
            tokio::spawn(async move { LocalTxMonitorServer::run(&mut channel, &mempool).await });

        // Send MsgNextTx without acquiring first.
        send_raw(&ingress_tx, encode_tag_only(TAG_NEXT_TX)).await;

        let result = handle.await.unwrap();
        assert!(result.is_err(), "NextTx without Acquire should error");
        match result.unwrap_err() {
            ProtocolError::StateViolation { protocol, .. } => {
                assert_eq!(protocol, "LocalTxMonitor");
            }
            other => panic!("expected StateViolation, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn has_tx_without_acquire_returns_state_violation() {
        let mempool = MockMempool::new(100);
        let (mut channel, _egress_rx, ingress_tx) = make_test_channel();

        let handle =
            tokio::spawn(async move { LocalTxMonitorServer::run(&mut channel, &mempool).await });

        // Send MsgHasTx without acquiring first.
        send_raw(&ingress_tx, encode_has_tx(&[0xAA; 32])).await;

        let result = handle.await.unwrap();
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ProtocolError::StateViolation { .. }
        ));
    }

    #[tokio::test]
    async fn get_sizes_without_acquire_returns_state_violation() {
        let mempool = MockMempool::new(100);
        let (mut channel, _egress_rx, ingress_tx) = make_test_channel();

        let handle =
            tokio::spawn(async move { LocalTxMonitorServer::run(&mut channel, &mempool).await });

        // Send MsgGetSizes without acquiring first.
        send_raw(&ingress_tx, encode_tag_only(TAG_GET_SIZES)).await;

        let result = handle.await.unwrap();
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ProtocolError::StateViolation { .. }
        ));
    }

    // ─── Unknown tag test ───────────────────────────────────────────────────

    #[tokio::test]
    async fn unknown_tag_returns_invalid_message() {
        let mempool = MockMempool::new(100);
        let (mut channel, _egress_rx, ingress_tx) = make_test_channel();

        let handle =
            tokio::spawn(async move { LocalTxMonitorServer::run(&mut channel, &mempool).await });

        // Send a message with an unknown tag (99).
        send_raw(&ingress_tx, encode_tag_only(99)).await;

        let result = handle.await.unwrap();
        assert!(result.is_err());
        match result.unwrap_err() {
            ProtocolError::InvalidMessage { protocol, tag, .. } => {
                assert_eq!(protocol, "LocalTxMonitor");
                assert_eq!(tag, 99);
            }
            other => panic!("expected InvalidMessage, got {other:?}"),
        }
    }

    // ─── MsgDone test ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn msg_done_terminates_cleanly() {
        let mempool = MockMempool::new(100);
        let (mut channel, _egress_rx, ingress_tx) = make_test_channel();

        let handle =
            tokio::spawn(async move { LocalTxMonitorServer::run(&mut channel, &mempool).await });

        send_raw(&ingress_tx, encode_tag_only(TAG_DONE)).await;
        let result = handle.await.unwrap();
        assert!(result.is_ok());
    }

    // ─── Snapshot isolation test ─────────────────────────────────────────────

    #[tokio::test]
    async fn snapshot_is_frozen_after_acquire() {
        // The snapshot should reflect the mempool state at the time of MsgAcquire,
        // not any changes made afterwards. Since our mock doesn't mutate, we verify
        // that iteration returns exactly the expected number of transactions.
        let mempool = MockMempool::with_txs(
            vec![
                ([0x01; 32], vec![0xAA]),
                ([0x02; 32], vec![0xBB]),
                ([0x03; 32], vec![0xCC]),
            ],
            100,
        );
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();

        let handle =
            tokio::spawn(async move { LocalTxMonitorServer::run(&mut channel, &mempool).await });

        // Acquire.
        send_raw(&ingress_tx, encode_tag_only(TAG_ACQUIRE)).await;
        let _ = recv_raw(&mut egress_rx).await;

        // GetSizes should report 3 txs.
        send_raw(&ingress_tx, encode_tag_only(TAG_GET_SIZES)).await;
        let resp = recv_raw(&mut egress_rx).await;
        let mut dec = Decoder::new(&resp);
        dec.array().unwrap();
        assert_eq!(dec.u64().unwrap(), TAG_REPLY_GET_SIZES);
        dec.array().unwrap();
        let _capacity = dec.u64().unwrap();
        let _total_bytes = dec.u64().unwrap();
        let tx_count = dec.u64().unwrap();
        assert_eq!(tx_count, 3);

        // Iterate all 3 txs via NextTx.
        let mut count = 0;
        for _ in 0..4 {
            send_raw(&ingress_tx, encode_tag_only(TAG_NEXT_TX)).await;
            let resp = recv_raw(&mut egress_rx).await;
            let mut dec = Decoder::new(&resp);
            let arr_len = dec.array().unwrap();
            assert_eq!(dec.u64().unwrap(), TAG_REPLY_NEXT_TX);
            if arr_len == Some(2) {
                count += 1;
            }
        }
        assert_eq!(count, 3, "should iterate exactly 3 transactions");

        send_raw(&ingress_tx, encode_tag_only(TAG_DONE)).await;
        handle.await.unwrap().unwrap();
    }

    // ─── Full protocol walk test ─────────────────────────────────────────────

    #[tokio::test]
    async fn full_protocol_walk() {
        // Complete protocol state machine walk:
        // StIdle → MsgAcquire → StAcquired → HasTx → NextTx → GetSizes → Release → StIdle → Done
        let tx_hash = [0x42; 32];
        let tx_cbor = vec![0xDE, 0xAD];
        let mempool = MockMempool::with_txs(vec![(tx_hash, tx_cbor)], 200);
        let (mut channel, mut egress_rx, ingress_tx) = make_test_channel();

        let handle =
            tokio::spawn(async move { LocalTxMonitorServer::run(&mut channel, &mempool).await });

        // 1. Acquire
        send_raw(&ingress_tx, encode_tag_only(TAG_ACQUIRE)).await;
        let resp = recv_raw(&mut egress_rx).await;
        assert_eq!(decode_tag(&resp), TAG_ACQUIRED);

        // 2. HasTx (true)
        send_raw(&ingress_tx, encode_has_tx(&tx_hash)).await;
        let resp = recv_raw(&mut egress_rx).await;
        let mut dec = Decoder::new(&resp);
        dec.array().unwrap();
        assert_eq!(dec.u64().unwrap(), TAG_REPLY_HAS_TX);
        assert!(dec.bool().unwrap());

        // 3. HasTx (false — different hash)
        send_raw(&ingress_tx, encode_has_tx(&[0xFF; 32])).await;
        let resp = recv_raw(&mut egress_rx).await;
        let mut dec = Decoder::new(&resp);
        dec.array().unwrap();
        assert_eq!(dec.u64().unwrap(), TAG_REPLY_HAS_TX);
        assert!(!dec.bool().unwrap());

        // 4. NextTx (should get the tx)
        send_raw(&ingress_tx, encode_tag_only(TAG_NEXT_TX)).await;
        let resp = recv_raw(&mut egress_rx).await;
        let mut dec = Decoder::new(&resp);
        let arr_len = dec.array().unwrap();
        assert_eq!(dec.u64().unwrap(), TAG_REPLY_NEXT_TX);
        assert_eq!(arr_len, Some(2), "should have tx body");

        // 5. NextTx (no more txs)
        send_raw(&ingress_tx, encode_tag_only(TAG_NEXT_TX)).await;
        let resp = recv_raw(&mut egress_rx).await;
        let mut dec = Decoder::new(&resp);
        let arr_len = dec.array().unwrap();
        assert_eq!(dec.u64().unwrap(), TAG_REPLY_NEXT_TX);
        assert_eq!(arr_len, Some(1), "should be empty");

        // 6. GetSizes
        send_raw(&ingress_tx, encode_tag_only(TAG_GET_SIZES)).await;
        let resp = recv_raw(&mut egress_rx).await;
        assert_eq!(decode_tag(&resp), TAG_REPLY_GET_SIZES);

        // 7. Release
        send_raw(&ingress_tx, encode_tag_only(TAG_RELEASE)).await;

        // 8. Done
        send_raw(&ingress_tx, encode_tag_only(TAG_DONE)).await;
        handle.await.unwrap().unwrap();
    }
}
