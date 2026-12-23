//! High-level N2C (node-to-client) connection client.
//!
//! Provides a convenience wrapper that composes Bearer -> Mux -> Handshake -> protocol
//! channels into a single connected client suitable for CLI tools and other consumers.
//!
//! This is NOT the N2C server (which runs inside the node). This is the client
//! that connects TO the node via Unix domain socket.

use std::path::Path;

use tracing::debug;

use crate::bearer::unix::UnixBearer;
use crate::error::NetworkError;
use crate::mux::channel::MuxChannel;
use crate::mux::{Direction, Mux};

/// Result of a tip query.
///
/// `GetLedgerTip` (Shelley BlockQuery tag 0) returns a bare `Point`
/// `[slot, hash]` — it does **not** carry a block number. Callers that need
/// the block number must issue `GetChainBlockNo` (top-level outer tag 2, via
/// [`N2CClient::query_block_no`]) separately.
///
/// Accordingly, [`TipResult::block_no`] is `Option<u64>`:
/// - `None` when populated from a raw `GetLedgerTip` response.
/// - `Some(_)` when a caller has back-filled it from `GetChainBlockNo`.
///
/// See issue #407.
#[derive(Debug, Clone)]
pub struct TipResult {
    /// Slot number at the tip.
    pub slot: u64,
    /// Block header hash (32 bytes).
    pub hash: Vec<u8>,
    /// Block number at the tip, if known. `GetLedgerTip` never populates this
    /// — use `GetChainBlockNo` if the value is required.
    pub block_no: Option<u64>,
    /// Epoch number (filled in by caller if needed).
    pub epoch: u64,
    /// Era index (filled in by caller if needed).
    pub era: u32,
}

/// High-level N2C client connected to a Cardano node via Unix socket.
///
/// After construction via [`connect`](Self::connect), provides access to
/// protocol channels for LocalStateQuery, LocalTxSubmission, and LocalTxMonitor.
pub struct N2CClient {
    /// Negotiated protocol version.
    pub version: u16,
    /// LocalStateQuery channel (protocol 7).
    pub state_query_channel: MuxChannel,
    /// LocalTxSubmission channel (protocol 6).
    pub tx_submission_channel: MuxChannel,
    /// LocalTxMonitor channel (protocol 9).
    pub tx_monitor_channel: MuxChannel,
    /// LocalChainSync channel (protocol 5).
    pub chain_sync_channel: MuxChannel,
    /// Ends the connection task when the client is dropped, after what the
    /// channels have queued (`MsgRelease`, `MsgDone`) has been written.
    _close_on_drop: tokio_util::sync::DropGuard,
    /// The node's current era index, as `GetCurrentEra` last reported it.
    /// Every `QueryIfCurrent` is built in this era (see [`Self::block_query`]).
    block_query_era: Option<u8>,
    /// Whether a `MsgAcquire` is outstanding. LocalStateQuery answers a `MsgQuery`
    /// only in `StAcquired`; a query sent from `StIdle` is a protocol violation
    /// that a node answers by closing the bearer ("mux: bearer closed").
    acquired: bool,
}

impl N2CClient {
    /// Connect to a Cardano node via Unix domain socket.
    ///
    /// Performs the N2C handshake with the given `network_magic` and returns
    /// a connected client with protocol channels ready for use.
    pub async fn connect<P: AsRef<Path>>(
        socket_path: P,
        network_magic: u64,
    ) -> Result<Self, NetworkError> {
        let stream = tokio::net::UnixStream::connect(socket_path.as_ref())
            .await
            .map_err(|e| NetworkError::Bearer(crate::error::BearerError::Io(e)))?;

        let bearer = UnixBearer::new(stream);
        let mut mux = Mux::new(bearer, true); // we are initiator

        // Subscribe protocol channels
        let mut handshake_channel = mux.subscribe(0, Direction::InitiatorDir, 65536);
        // LocalStateQuery replies are bounded by LEDGER SIZE, not by a protocol
        // constant, and the ledger only grows. 16 MiB was already too small:
        // mainnet's `NewEpochState` (tag 12) is 16,809,984 bytes and overran it
        // by 32 KiB, so `query ledger-state` failed on mainnet with
        // `IngressQueueOverrun` while working everywhere smaller. cardano-cli
        // reports that as a timeout, which is why it read as a client problem.
        //
        // 256 MiB is ~15x today's mainnet reply — headroom for years of growth
        // rather than a value that needs revisiting next epoch. This buffer is
        // per-channel and only fills while a reply is being reassembled, so the
        // cost is bounded by what is actually in flight, not by the cap.
        let state_query_channel = mux.subscribe(7, Direction::InitiatorDir, 268_435_456);
        let tx_submission_channel = mux.subscribe(6, Direction::InitiatorDir, 65536);
        let tx_monitor_channel = mux.subscribe(9, Direction::InitiatorDir, 65536);
        let chain_sync_channel = mux.subscribe(5, Direction::InitiatorDir, 4_194_304);

        // Start the mux. Dropping the guard ends it, on a handshake failure too.
        let close_on_drop = mux.close_token().drop_guard();
        tokio::spawn(async move { mux.run().await });

        // Run N2C handshake with the provided network magic
        let our_data = crate::handshake::n2c::N2CVersionData::new(network_magic);
        let handshake_result =
            crate::handshake::run_n2c_handshake_client(&mut handshake_channel, &our_data)
                .await
                .map_err(NetworkError::Handshake)?;

        Ok(Self {
            version: handshake_result.version,
            state_query_channel,
            tx_submission_channel,
            tx_monitor_channel,
            chain_sync_channel,
            _close_on_drop: close_on_drop,
            block_query_era: None,
            acquired: false,
        })
    }

    /// Get the negotiated N2C protocol version.
    pub fn version(&self) -> u16 {
        self.version
    }

    // ── Raw channel I/O ──────────────────────────────────────────────────

    /// Send raw CBOR bytes on the LocalStateQuery channel.
    pub async fn send_query(&mut self, msg: Vec<u8>) -> Result<(), NetworkError> {
        self.state_query_channel
            .send(msg)
            .await
            .map_err(NetworkError::Mux)
    }

    /// Receive raw CBOR bytes from the LocalStateQuery channel.
    pub async fn recv_query(&mut self) -> Result<Vec<u8>, NetworkError> {
        self.state_query_channel
            .recv()
            .await
            .map_err(NetworkError::Mux)
    }

    /// Send raw CBOR bytes on the LocalTxSubmission channel.
    pub async fn send_tx_submission(&mut self, msg: Vec<u8>) -> Result<(), NetworkError> {
        self.tx_submission_channel
            .send(msg)
            .await
            .map_err(NetworkError::Mux)
    }

    /// Receive raw CBOR bytes from the LocalTxSubmission channel.
    pub async fn recv_tx_submission(&mut self) -> Result<Vec<u8>, NetworkError> {
        self.tx_submission_channel
            .recv()
            .await
            .map_err(NetworkError::Mux)
    }

    // ── LocalStateQuery: acquire / release / done ────────────────────────

    /// Send a `MsgQuery`, refusing locally when no state is acquired.
    ///
    /// LocalStateQuery permits `MsgQuery` only in `StAcquired`. Sending one
    /// from `StIdle` is not answered with an error: the node ends the
    /// connection, which the caller sees as an opaque "mux: bearer closed".
    async fn send_acquired_query(&mut self, msg: Vec<u8>) -> Result<(), NetworkError> {
        if !self.acquired {
            return Err(protocol_err(
                "LocalStateQuery: a query needs an acquired state; call acquire() first".into(),
            ));
        }
        self.send_query(msg).await
    }

    /// Acquire the ledger state at the volatile tip for subsequent queries.
    ///
    /// Sends `MsgAcquire` (tag 8) with VolatileTip target on the
    /// LocalStateQuery channel and waits for `MsgAcquired` (tag 1).
    pub async fn acquire(&mut self) -> Result<(), NetworkError> {
        // MsgAcquire VolatileTip = [8] (just the tag, no target payload)
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(1).map_err(cbor_err)?;
        enc.u32(8).map_err(cbor_err)?; // MsgAcquire VolatileTip
        self.send_query(buf).await?;

        let resp = self.recv_query().await?;
        let mut dec = minicbor::Decoder::new(&resp);
        let _ = dec.array();
        let tag = dec
            .u32()
            .map_err(|e| protocol_err(format!("bad acquire response: {e}")))?;
        if tag != 1 {
            // tag 1 = MsgAcquired, tag 2 = MsgFailure
            return Err(protocol_err(format!("expected MsgAcquired(1), got {tag}")));
        }
        self.acquired = true;
        debug!("State acquired");
        Ok(())
    }

    /// Release the acquired ledger state.
    ///
    /// Sends `MsgRelease` (tag 5) on the LocalStateQuery channel.
    pub async fn release(&mut self) -> Result<(), NetworkError> {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(1).map_err(cbor_err)?;
        enc.u32(5).map_err(cbor_err)?; // MsgRelease
        self.acquired = false;
        self.send_query(buf).await
    }

    /// Send `MsgDone` (tag 7) to end the LocalStateQuery protocol.
    pub async fn done(&mut self) -> Result<(), NetworkError> {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(1).map_err(cbor_err)?;
        enc.u32(7).map_err(cbor_err)?; // MsgDone
        self.send_query(buf).await
    }

    // ── LocalStateQuery: high-level query methods ────────────────────────

    /// Query the chain tip (`GetLedgerTip` -- Shelley query tag 0).
    ///
    /// Returns a [`TipResult`] populated from the wire `Point` — `slot` and
    /// `hash` are set; `block_no` is `None` because `GetLedgerTip` does not
    /// carry a block number (see issue #407 and the [`TipResult`] docs).
    ///
    /// `epoch` and `era` default to 0; callers fill them via
    /// [`query_epoch`](Self::query_epoch) / [`query_era`](Self::query_era).
    /// Callers that need the block number should call
    /// [`query_block_no`](Self::query_block_no).
    pub async fn query_tip(&mut self) -> Result<TipResult, NetworkError> {
        self.query_chain_point().await
    }

    /// Query the ledger tip (`GetLedgerTip` -- Shelley query tag 0).
    ///
    /// A `QueryIfCurrent`, so it needs a Shelley-family ledger: a node still in
    /// Byron refuses it. [`query_tip`](Self::query_tip) works in every era.
    pub async fn query_ledger_tip(&mut self) -> Result<TipResult, NetworkError> {
        let result = self.send_shelley_query(0).await?;
        parse_ledger_tip_result(&result)
    }

    /// Query the chain's tip point (`GetChainPoint` -- top-level query tag 3).
    ///
    /// Wire format: `MsgQuery [3, [3]]`, no `QueryIfCurrent` wrapper and no era, so it is
    /// answered in every era, Byron included. This is the query cardano-cli's
    /// `query tip` builds the tip from (`queryChainPoint`), with `GetChainBlockNo` and
    /// `GetCurrentEra`. The reply is `MsgResult [4, Point]`: `[]` for Origin, otherwise
    /// `[slot, hash]`; at Origin the slot and hash are 0 and empty.
    pub async fn query_chain_point(&mut self) -> Result<TipResult, NetworkError> {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).map_err(cbor_err)?;
        enc.u32(3).map_err(cbor_err)?; // MsgQuery
        enc.array(1).map_err(cbor_err)?;
        enc.u32(3).map_err(cbor_err)?; // GetChainPoint (top-level tag 3)
        self.send_acquired_query(buf).await?;
        let result = self.recv_query().await?;
        let (slot, hash) = parse_chain_point_result(&result)?.unwrap_or((0, Vec::new()));
        Ok(TipResult {
            slot,
            hash,
            block_no: None,
            epoch: 0,
            era: 0,
        })
    }

    /// Query the current epoch number (`GetEpochNo` -- Shelley query tag 1).
    pub async fn query_epoch(&mut self) -> Result<u64, NetworkError> {
        let result = self.send_shelley_query(1).await?;
        parse_epoch_result(&result)
    }

    /// Query the current era (`GetCurrentEra` -- QueryHardFork sub-tag 1).
    ///
    /// Wire format: `MsgQuery [3, [2, [1]]]` — QueryHardFork, GetCurrentEra.
    /// Response is unwrapped (no HFC success envelope).
    pub async fn query_era(&mut self) -> Result<u32, NetworkError> {
        let payload = encode_hard_fork_query(1)?; // sub-tag 1 = GetCurrentEra
        self.send_acquired_query(payload).await?;
        let resp = self.recv_query().await?;

        let mut dec = minicbor::Decoder::new(&resp);
        let _ = dec.array();
        let tag = dec
            .u32()
            .map_err(|e| protocol_err(format!("bad MsgResult tag: {e}")))?;
        if tag != 4 {
            return Err(protocol_err(format!("expected MsgResult(4), got {tag}")));
        }
        let era = dec
            .u32()
            .map_err(|e| protocol_err(format!("bad era result: {e}")))?;
        Ok(era)
    }

    /// Query the system start time (`GetSystemStart` -- top-level query tag 1).
    ///
    /// Wire format: `MsgQuery [3, [1]]` — top-level GetSystemStart, no BlockQuery wrapper.
    /// Returns an ISO-8601 UTC string, e.g. `"2022-10-25T00:00:00Z"`.
    pub async fn query_system_start(&mut self) -> Result<String, NetworkError> {
        let mut payload = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut payload);
        enc.array(2).map_err(cbor_err)?;
        enc.u32(3).map_err(cbor_err)?; // MsgQuery
        enc.array(1).map_err(cbor_err)?;
        enc.u32(1).map_err(cbor_err)?; // GetSystemStart (top-level tag 1)
        self.send_acquired_query(payload).await?;
        let resp = self.recv_query().await?;

        let mut dec = minicbor::Decoder::new(&resp);
        let _ = dec.array();
        let tag = dec
            .u32()
            .map_err(|e| protocol_err(format!("bad MsgResult tag: {e}")))?;
        if tag != 4 {
            return Err(protocol_err(format!("expected MsgResult(4), got {tag}")));
        }
        // SystemStart encoded as UTCTime: [year, day_of_year, pico_of_day]
        let _ = dec.array();
        let year = dec
            .u32()
            .map_err(|e| protocol_err(format!("bad year: {e}")))?;
        let day_of_year = dec
            .u32()
            .map_err(|e| protocol_err(format!("bad day: {e}")))?;
        let pico_of_day = dec
            .u64()
            .map_err(|e| protocol_err(format!("bad pico: {e}")))?;

        Ok(utctime_to_iso8601(year, day_of_year, pico_of_day))
    }

    /// Query the chain block number (`GetChainBlockNo` -- top-level query tag 2).
    ///
    /// Wire format: `MsgQuery [3, [2]]` — top-level query, no BlockQuery/QueryIfCurrent wrapper.
    /// Returns the current block number, or 0 if at chain Origin.
    pub async fn query_block_no(&mut self) -> Result<u64, NetworkError> {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).map_err(cbor_err)?;
        enc.u32(3).map_err(cbor_err)?; // MsgQuery
        enc.array(1).map_err(cbor_err)?;
        enc.u32(2).map_err(cbor_err)?; // GetChainBlockNo (top-level tag 2)
        self.send_acquired_query(buf).await?;
        let result = self.recv_query().await?;
        // Response: MsgResult [4, WithOrigin BlockNo]
        // WithOrigin: Origin = word(0), At n = array(2)[1, n]
        let mut dec = minicbor::Decoder::new(&result);
        strip_msg_result(&mut dec)?;
        match dec.datatype().unwrap_or(minicbor::data::Type::Undefined) {
            minicbor::data::Type::U8
            | minicbor::data::Type::U16
            | minicbor::data::Type::U32
            | minicbor::data::Type::U64 => {
                // Origin encoded as bare word(0)
                Ok(dec.u64().unwrap_or(0))
            }
            _ => {
                // At n encoded as array(2)[1, n]
                let _ = dec.array();
                let _disc = dec.u64().unwrap_or(0);
                dec.u64()
                    .map_err(|e| protocol_err(format!("bad block_no: {e}")))
            }
        }
    }

    /// Query protocol parameters (`GetCurrentPParams` -- Shelley query tag 3).
    ///
    /// Returns a JSON string matching `cardano-cli 10.x` output format.
    pub async fn query_protocol_params(&mut self) -> Result<String, NetworkError> {
        let result = self.send_shelley_query(3).await?;
        parse_protocol_params_cbor(&result)
    }

    /// Query the stake distribution (`GetStakeDistribution2` -- Shelley query tag 37).
    ///
    /// Tag 5 (`GetStakeDistribution`) is not in `decodeShelleyQuery` any more and is never
    /// sent. The reply is a `PoolDistr`, `array(2) [Map pool IndividualPoolStake, total
    /// active stake]`, inside the `QueryIfCurrent` success wrapper. Returns the raw
    /// `MsgResult` payload; `parse_pool_distr` reads it strictly.
    pub async fn query_stake_distribution(&mut self) -> Result<Vec<u8>, NetworkError> {
        // `GetStakeDistribution` (tag 5) is no longer in `decodeShelleyQuery`; its
        // replacement is `GetStakeDistribution2` (tag 37).
        self.send_shelley_query(37).await
    }

    /// Query the stake distribution of some pools (`GetPoolDistr2` -- Shelley query tag 36).
    ///
    /// Wire format of the argument: `Maybe (Set (KeyHash StakePool))`, `array(1) [tag(258)
    /// [<pool_hash>, ...]]`. The reply has the shape of
    /// [`query_stake_distribution`](Self::query_stake_distribution)'s, with only these pools
    /// and the total active stake of all.
    pub async fn query_pool_distr(
        &mut self,
        pool_ids: &[Vec<u8>],
    ) -> Result<Vec<u8>, NetworkError> {
        let mut inner = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut inner);
        enc.array(2).map_err(cbor_err)?;
        enc.u32(36).map_err(cbor_err)?; // GetPoolDistr2
        encode_maybe_pool_set(&mut enc, Some(pool_ids))?;
        self.block_query(&inner).await
    }

    /// Query the set of registered stake pool IDs
    /// (`GetStakePools` -- Shelley query tag 16).
    ///
    /// Returns raw MsgResult CBOR payload: `tag(258) Set<KeyHash 28>`.
    pub async fn query_stake_pools(&mut self) -> Result<Vec<u8>, NetworkError> {
        self.send_shelley_query(16).await
    }

    /// Query non-myopic member rewards
    /// (`GetNonMyopicMemberRewards` -- Shelley query tag 2).
    ///
    /// `stake_amounts` is the list of hypothetical delegator stakes (lovelace)
    /// to evaluate against every registered pool. Each is sent as `Left coin` of
    /// the request's `Set (Either Coin (Credential Staking))`: ouroboros-consensus
    /// release-5.4.0.1 `Shelley/Ledger/Query.hs` L730-731 writes it with
    /// `toCBOR`, i.e. `tag(258) [[0, coin], ..]` (cardano-binary `ToCBOR (Set a)`
    /// and `ToCBOR (Either a b)`, `ToCBOR.hs` L688-690, L807-808). The reply is
    /// keyed by the same `Either`.
    ///
    /// Returns raw MsgResult CBOR payload for the CLI to parse.
    pub async fn query_non_myopic_member_rewards(
        &mut self,
        stake_amounts: &[u64],
    ) -> Result<Vec<u8>, NetworkError> {
        // Inner: array(2)[2, tag(258) [ [0, amount] ... ]]
        let mut inner = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut inner);
        enc.array(2).map_err(cbor_err)?;
        enc.u32(2).map_err(cbor_err)?; // GetNonMyopicMemberRewards
                                       // A `Set`: cardano-binary's `decodeSetSkel` refuses anything but strictly ascending
                                       // elements, so the amounts are sorted and deduplicated (cardano-node rejects
                                       // `--stake 2 --stake 1`).
        let mut amounts = stake_amounts.to_vec();
        amounts.sort_unstable();
        amounts.dedup();
        enc.tag(minicbor::data::Tag::new(258)).map_err(cbor_err)?;
        enc.array(amounts.len() as u64).map_err(cbor_err)?;
        for amount in &amounts {
            enc.array(2).map_err(cbor_err)?;
            enc.u8(0).map_err(cbor_err)?; // Left
            enc.u64(*amount).map_err(cbor_err)?;
        }
        self.block_query(&inner).await
    }

    /// Query UTxOs by specific transaction inputs (`GetUTxOByTxIn` -- Shelley query tag 15).
    ///
    /// Each input is a `(tx_hash_bytes, output_index)` pair.
    /// Returns raw MsgResult CBOR payload.
    pub async fn query_utxo_by_txin(
        &mut self,
        inputs: &[(Vec<u8>, u32)],
    ) -> Result<Vec<u8>, NetworkError> {
        // Inner: array(2)[15, tag(258) Set<TxIn>]
        let mut inner = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut inner);
        enc.array(2).map_err(cbor_err)?;
        enc.u32(15).map_err(cbor_err)?; // GetUTxOByTxIn
                                        // tag(258) Set<TxIn> where TxIn = [tx_hash, output_index]
        enc.tag(minicbor::data::Tag::new(258)).map_err(cbor_err)?;
        enc.array(inputs.len() as u64).map_err(cbor_err)?;
        for (tx_hash, index) in inputs {
            enc.array(2).map_err(cbor_err)?;
            enc.bytes(tx_hash).map_err(cbor_err)?;
            enc.u32(*index).map_err(cbor_err)?;
        }
        self.block_query(&inner).await
    }

    /// Query UTxOs at a specific address (`GetUTxOByAddress` -- Shelley query tag 6).
    ///
    /// `addr_bytes` is the raw address bytes (e.g. decoded from bech32).
    /// Returns raw MsgResult CBOR payload.
    pub async fn query_utxo_by_address(
        &mut self,
        addr_bytes: &[u8],
    ) -> Result<Vec<u8>, NetworkError> {
        // Inner: array(2)[6, tag(258) [addr_bytes]]: the argument is a `Set Addr`.
        let mut inner = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut inner);
        enc.array(2).map_err(cbor_err)?;
        enc.u32(6).map_err(cbor_err)?; // GetUTxOByAddress
        enc.tag(minicbor::data::Tag::new(258)).map_err(cbor_err)?;
        enc.array(1).map_err(cbor_err)?;
        enc.bytes(addr_bytes).map_err(cbor_err)?;
        self.block_query(&inner).await
    }

    /// Query the entire UTxO set (`GetUTxOWhole` -- Shelley query tag 7).
    ///
    /// Returns raw MsgResult CBOR payload. Warning: response can be very large
    /// on mainnet (~10M UTxO entries).
    pub async fn query_utxo_whole(&mut self) -> Result<Vec<u8>, NetworkError> {
        self.send_shelley_query(7).await
    }

    /// Query stake pool parameters (`GetStakePoolParams` -- Shelley query tag 17).
    ///
    /// Returns raw MsgResult CBOR payload.
    ///
    /// `GetStakePoolParams` takes a `Set (KeyHash StakePool)` (`(2, 17)` in
    /// `decodeShelleyQuery`) and an empty set selects nothing, so this asks
    /// `GetStakePools` first and queries every pool it names when `pool_ids` is `None`;
    /// with `Some(ids)` only those pools are sent (cardano-cli's `--stake-pool-id`).
    pub async fn query_pool_params(
        &mut self,
        pool_ids: Option<&[Vec<u8>]>,
    ) -> Result<Vec<u8>, NetworkError> {
        let ids: Vec<Vec<u8>> = match pool_ids {
            Some(ids) => ids.to_vec(),
            None => self.all_pool_ids().await?,
        };
        let mut inner = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut inner);
        enc.array(2).map_err(cbor_err)?;
        enc.u32(17).map_err(cbor_err)?; // GetStakePoolParams
        encode_pool_set(&mut enc, &ids)?;
        self.block_query(&inner).await
    }

    /// Every registered pool id (`GetStakePools`).
    async fn all_pool_ids(&mut self) -> Result<Vec<Vec<u8>>, NetworkError> {
        let pools = self.query_stake_pools().await?;
        let mut dec = minicbor::Decoder::new(&pools);
        strip_msg_result(&mut dec)?;
        strip_hfc_wrapper(&mut dec)?;
        let pos = dec.position();
        if dec.tag().is_err() {
            dec.set_position(pos);
        }
        let mut ids: Vec<Vec<u8>> = Vec::new();
        match dec
            .array()
            .map_err(|e| protocol_err(format!("bad pool set: {e}")))?
        {
            Some(n) => {
                for _ in 0..n {
                    ids.push(
                        dec.bytes()
                            .map_err(|e| protocol_err(format!("bad pool id: {e}")))?
                            .to_vec(),
                    );
                }
            }
            None => {
                while dec.datatype().ok() != Some(minicbor::data::Type::Break) {
                    ids.push(
                        dec.bytes()
                            .map_err(|e| protocol_err(format!("bad pool id: {e}")))?
                            .to_vec(),
                    );
                }
            }
        }
        Ok(ids)
    }

    /// Query DRep state (`GetDRepState` -- Shelley query tag 25).
    ///
    /// Returns raw MsgResult CBOR payload.
    ///
    /// `(2, 25)`: the argument is a `Set (Credential DRepRole)`; an empty set means every
    /// DRep (`queryDRepState nes creds | null creds = <every DRep>`).
    pub async fn query_drep_state(&mut self) -> Result<Vec<u8>, NetworkError> {
        let mut inner = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut inner);
        enc.array(2).map_err(cbor_err)?;
        enc.u32(25).map_err(cbor_err)?; // GetDRepState
        enc.tag(minicbor::data::Tag::new(258)).map_err(cbor_err)?;
        enc.array(0).map_err(cbor_err)?;
        self.block_query(&inner).await
    }

    /// Query DRep stake distribution (`GetDRepStakeDistr` -- Shelley query tag 26).
    ///
    /// `dreps` is the set to query. Each entry is `(drep_type, hash_opt)` where
    /// `drep_type` is 0=keyHash, 1=scriptHash, 2=alwaysAbstain, 3=alwaysNoConfidence.
    /// For the abstain/no-confidence variants `hash_opt` is `None`.
    ///
    /// An empty `dreps` slice returns the full distribution (the dugite server
    /// ignores the filter and always returns all entries).
    ///
    /// Returns raw MsgResult CBOR payload (`Map<DRep, Coin>`).
    pub async fn query_drep_stake_distr(
        &mut self,
        dreps: &[(u8, Option<Vec<u8>>)],
    ) -> Result<Vec<u8>, NetworkError> {
        // Inner: array(2)[26, tag(258) Set<DRep>]
        let mut inner = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut inner);
        enc.array(2).map_err(cbor_err)?;
        enc.u32(26).map_err(cbor_err)?; // GetDRepStakeDistr
        enc.tag(minicbor::data::Tag::new(258)).map_err(cbor_err)?;
        enc.array(dreps.len() as u64).map_err(cbor_err)?;
        for (drep_type, hash_opt) in dreps {
            match (*drep_type, hash_opt) {
                (0, Some(hash)) | (1, Some(hash)) => {
                    enc.array(2).map_err(cbor_err)?;
                    enc.u32(*drep_type as u32).map_err(cbor_err)?;
                    enc.bytes(hash).map_err(cbor_err)?;
                }
                (2, _) | (3, _) => {
                    enc.array(1).map_err(cbor_err)?;
                    enc.u32(*drep_type as u32).map_err(cbor_err)?;
                }
                _ => {
                    return Err(NetworkError::Protocol(
                        crate::error::ProtocolError::CborDecode {
                            protocol: "LocalStateQuery",
                            reason: format!(
                                "invalid DRep selector: type={}, hash_present={}",
                                drep_type,
                                hash_opt.is_some()
                            ),
                        },
                    ));
                }
            }
        }
        self.block_query(&inner).await
    }

    /// Query constitution (`GetConstitution` -- Shelley query tag 23).
    ///
    /// Returns raw MsgResult CBOR payload.
    pub async fn query_constitution(&mut self) -> Result<Vec<u8>, NetworkError> {
        self.send_shelley_query(23).await
    }

    /// Query committee members state (`GetCommitteeMembersState` -- Shelley query tag 27).
    ///
    /// Returns raw MsgResult CBOR payload.
    ///
    /// `(4, 27)`: cold credentials, hot credentials and member statuses, each a `Set`;
    /// three empty sets select every member.
    pub async fn query_committee_state(&mut self) -> Result<Vec<u8>, NetworkError> {
        let mut inner = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut inner);
        enc.array(4).map_err(cbor_err)?;
        enc.u32(27).map_err(cbor_err)?; // GetCommitteeMembersState
        for _ in 0..3 {
            enc.tag(minicbor::data::Tag::new(258)).map_err(cbor_err)?;
            enc.array(0).map_err(cbor_err)?;
        }
        self.block_query(&inner).await
    }

    /// Query governance state (`GetGovState` -- Shelley query tag 24).
    ///
    /// Returns raw MsgResult CBOR payload.
    pub async fn query_gov_state(&mut self) -> Result<Vec<u8>, NetworkError> {
        self.send_shelley_query(24).await
    }

    /// Query the pool delegation and the reward balance of one stake credential.
    ///
    /// `GetFilteredDelegationsAndRewardAccounts`, tag 10. The node matches the credential type
    /// as well as the hash.
    pub async fn query_stake_address_info(
        &mut self,
        is_script: bool,
        credential_hash: &[u8; 28],
    ) -> Result<Vec<u8>, NetworkError> {
        let inner = encode_stake_credential_query(10, is_script, credential_hash)?;
        self.block_query(&inner).await
    }

    /// Query the registration deposit of one stake credential (`GetStakeDelegDeposits`, tag 22).
    pub async fn query_stake_deleg_deposits(
        &mut self,
        is_script: bool,
        credential_hash: &[u8; 28],
    ) -> Result<Vec<u8>, NetworkError> {
        let inner = encode_stake_credential_query(22, is_script, credential_hash)?;
        self.block_query(&inner).await
    }

    /// Query the DRep one stake credential delegates to (`GetFilteredVoteDelegatees`, tag 28).
    pub async fn query_filtered_vote_delegatees(
        &mut self,
        is_script: bool,
        credential_hash: &[u8; 28],
    ) -> Result<Vec<u8>, NetworkError> {
        let inner = encode_stake_credential_query(28, is_script, credential_hash)?;
        self.block_query(&inner).await
    }

    /// Query all governance proposals (`GetProposals`, tag 31, with the empty set of ids).
    pub async fn query_proposals(&mut self) -> Result<Vec<u8>, NetworkError> {
        let mut inner = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut inner);
        enc.array(2).map_err(cbor_err)?;
        enc.u32(31).map_err(cbor_err)?;
        enc.tag(minicbor::data::Tag::new(258)).map_err(cbor_err)?;
        enc.array(0).map_err(cbor_err)?;
        self.block_query(&inner).await
    }

    /// Query stake snapshots (`GetStakeSnapshots` -- Shelley query tag 20).
    ///
    /// Returns raw MsgResult CBOR payload. Requests snapshots for all pools.
    ///
    /// Note: `GetStakeSnapshots` takes a mandatory `Set (KeyHash StakePool)` argument.
    /// An empty set requests all pools. See [`Self::query_stake_snapshots_for_pools`]
    /// for per-pool filtering.
    pub async fn query_stake_snapshot(&mut self) -> Result<Vec<u8>, NetworkError> {
        self.query_stake_snapshots_for_pools(&[]).await
    }

    /// Query stake snapshots for a specific set of pools
    /// (`GetStakeSnapshots` -- Shelley query tag 20).
    ///
    /// Each entry in `pool_ids` must be a 28-byte pool key hash. Pass an empty
    /// slice to request snapshots for all pools.
    ///
    /// Wire format:
    /// `[3, [0, [0, [6, [20, [tag(258) [<pool_hash>, ...]]]]]]]`
    ///
    /// Returns raw MsgResult CBOR payload.
    pub async fn query_stake_snapshots_for_pools(
        &mut self,
        pool_ids: &[Vec<u8>],
    ) -> Result<Vec<u8>, NetworkError> {
        let inner = encode_get_stake_snapshots_query(pool_ids)?;
        self.block_query(&inner).await
    }

    /// Query account state (`GetAccountState` -- Shelley query tag 29).
    ///
    /// Returns raw MsgResult CBOR payload (treasury and reserves).
    pub async fn query_account_state(&mut self) -> Result<Vec<u8>, NetworkError> {
        self.send_shelley_query(29).await
    }

    /// Query the full `NewEpochState` (`DebugNewEpochState` -- Shelley query
    /// tag 12).
    ///
    /// This is what `cardano-cli query ledger-state` issues, and the reply that
    /// carries `EpochState.esNonMyopic` at `NewEpochState[3][3]`.
    ///
    /// Returns raw MsgResult CBOR payload.
    pub async fn query_debug_new_epoch_state(&mut self) -> Result<Vec<u8>, NetworkError> {
        self.send_shelley_query(SHELLEY_TAG_DEBUG_NEW_EPOCH_STATE)
            .await
    }

    /// Query the genesis configuration (`GetGenesisConfig` -- Shelley query tag 11).
    ///
    /// Returns the raw MsgResult CBOR payload: `CompactGenesis`, `array(15)`.
    pub async fn query_genesis_config(&mut self) -> Result<Vec<u8>, NetworkError> {
        self.send_shelley_query(11).await
    }

    /// Query consensus chain-dependent state (`DebugChainDepState` -- Shelley query tag 13).
    ///
    /// Returns the PraosState CBOR (nonces, opcert counters, last slot).
    pub async fn query_chain_dep_state(&mut self) -> Result<Vec<u8>, NetworkError> {
        self.send_shelley_query(13).await
    }

    /// Query ratification state (`GetRatifyState` -- Shelley query tag 32).
    ///
    /// Returns raw MsgResult CBOR payload.
    pub async fn query_ratify_state(&mut self) -> Result<Vec<u8>, NetworkError> {
        self.send_shelley_query(32).await
    }

    /// Query era history (`GetInterpreter`) via HardFork combinator.
    ///
    /// Wire format: `MsgQuery [3, [0, [2, [0]]]]` where 0=BlockQuery, 2=QueryHardFork, 0=GetInterpreter.
    /// A query like any other: it needs [`acquire`](Self::acquire) first, and without
    /// one this returns an error instead of sending (the node would close the bearer).
    /// Returns raw MsgResult payload bytes.
    pub async fn query_era_history(&mut self) -> Result<Vec<u8>, NetworkError> {
        let buf = encode_hard_fork_query(0)?; // 0 = GetInterpreter
        self.send_acquired_query(buf).await?;
        self.recv_query().await
    }

    /// Query pool state (`GetPoolState` -- Shelley query tag 19).
    ///
    /// `pool_ids` is `None` for every pool (`cardano-cli --all-stake-pools`,
    /// wire `Maybe (Set …) = array(0)`), or `Some(ids)` for a specific set
    /// (wire `array(1) [tag(258) Set<pool_id>]`) — each entry a 28-byte pool
    /// key hash. Returns raw MsgResult CBOR payload (`array(4)`: poolParams,
    /// futurePoolParams, retiring, deposits — see
    /// `dugite-node`'s `stake::handle_pool_state`).
    pub async fn query_pool_state(
        &mut self,
        pool_ids: Option<&[Vec<u8>]>,
    ) -> Result<Vec<u8>, NetworkError> {
        let mut inner = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut inner);
        enc.array(2).map_err(cbor_err)?;
        enc.u32(19).map_err(cbor_err)?; // GetPoolState
        encode_maybe_pool_set(&mut enc, pool_ids)?;
        self.block_query(&inner).await
    }

    /// Query SPO (stake pool operator) stake distribution (`GetSPOStakeDistr`
    /// -- Shelley query tag 30).
    ///
    /// `pool_ids` is the set to query — each entry a 28-byte pool key hash.
    /// An empty slice returns the full distribution (`querySPOStakeDistr`
    /// guards on `null keys`, unlike `GetPoolState`). Returns raw MsgResult
    /// CBOR payload (`Map<pool_hash(28), Coin>`).
    pub async fn query_spo_stake_distr(
        &mut self,
        pool_ids: &[Vec<u8>],
    ) -> Result<Vec<u8>, NetworkError> {
        let mut inner = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut inner);
        enc.array(2).map_err(cbor_err)?;
        enc.u32(30).map_err(cbor_err)?; // GetSPOStakeDistr
        encode_pool_set(&mut enc, pool_ids)?;
        self.block_query(&inner).await
    }

    /// Query the future protocol parameters (`GetFuturePParams` -- Shelley
    /// query tag 33).
    ///
    /// Returns `Ok(None)` when no protocol-parameter update is pending
    /// (wire `Maybe PParams = array(0)`), or `Ok(Some(json))` when one is —
    /// the wire payload is then the *identical* positional `array(31)`
    /// PParams `GetCurrentPParams` (tag 3) carries, so the JSON is produced
    /// by feeding a reconstructed MsgResult through the same
    /// [`parse_protocol_params_cbor`] `query_protocol_params` already uses,
    /// rather than a second hand-written field table that could drift from
    /// it.
    pub async fn query_future_pparams(&mut self) -> Result<Option<String>, NetworkError> {
        let raw = self.send_shelley_query(33).await?;
        let mut decoder = minicbor::Decoder::new(&raw);
        strip_msg_result(&mut decoder)?;
        strip_hfc_wrapper(&mut decoder)?;
        let maybe_len = decoder
            .array()
            .map_err(|e| protocol_err(format!("bad Maybe PParams wrapper: {e}")))?
            .unwrap_or(0);
        if maybe_len == 0 {
            return Ok(None);
        }
        // `maybe_len == 1`: the decoder is now positioned at the inner
        // `PParams` array(31) header. Reconstruct a minimal MsgResult
        // (`[4, [<pparams>]]`) over just those trailing bytes so the shared
        // parser — which expects to strip its own MsgResult+HFC wrapper —
        // can run unmodified.
        let inner_start = decoder.position();
        let mut synthetic = vec![0x82u8, 0x04, 0x81];
        synthetic.extend_from_slice(&raw[inner_start..]);
        parse_protocol_params_cbor(&synthetic).map(Some)
    }

    /// Query the ledger peer snapshot (`GetLedgerPeerSnapshot` -- Shelley
    /// query tag 34).
    ///
    /// `big_only` selects cardano-cli's `--all-ledger-peers` behaviour when
    /// `false` is passed as `Some(false)` on a V23+ connection (peerKind 0 =
    /// All); `Some(true)` requests only the "big" pools cumulatively holding
    /// 90% of stake (peerKind 1). `None` uses the legacy V19-V22 request
    /// shape (`array(1)[34]`, no peerKind byte at all) — the only shape a
    /// pre-V23 node accepts (#456).
    pub async fn query_ledger_peer_snapshot(
        &mut self,
        big_only: Option<bool>,
    ) -> Result<Vec<u8>, NetworkError> {
        let mut inner = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut inner);
        match big_only {
            // `(1, 34)` is a decoding failure: `GetLedgerPeerSnapshot` always takes a peer
            // kind, 0 for all peers.
            None => {
                enc.array(2).map_err(cbor_err)?;
                enc.u32(34).map_err(cbor_err)?;
                enc.u8(0).map_err(cbor_err)?;
            }
            Some(big) => {
                enc.array(2).map_err(cbor_err)?;
                enc.u32(34).map_err(cbor_err)?;
                enc.u8(if big { 1 } else { 0 }).map_err(cbor_err)?;
            }
        }
        self.block_query(&inner).await
    }

    /// Query a stake pool's default governance vote
    /// (`QueryStakePoolDefaultVote` -- Shelley query tag 35, V20+).
    ///
    /// `pool_id` is a single 28-byte pool key hash (NOT a set). Returns raw
    /// MsgResult CBOR payload: a bare word8 DefaultVote
    /// (0=DefaultNo, 1=DefaultAbstain, 2=DefaultNoConfidence).
    pub async fn query_stake_pool_default_vote(
        &mut self,
        pool_id: &[u8],
    ) -> Result<Vec<u8>, NetworkError> {
        let mut inner = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut inner);
        enc.array(2).map_err(cbor_err)?;
        enc.u32(35).map_err(cbor_err)?; // QueryStakePoolDefaultVote
        enc.bytes(pool_id).map_err(cbor_err)?;
        self.block_query(&inner).await
    }

    /// Evaluate a transaction and return script execution costs (`EvaluateTx` -- Shelley query tag 36).
    ///
    /// This queries the node to evaluate the Plutus scripts in the given transaction
    /// and return the actual execution units consumed by each script.
    ///
    /// The `tx_body_cbor` should be the raw CBOR-encoded transaction body.
    /// Returns a CBOR-encoded evaluation result that can be parsed into script costs.
    pub async fn evaluate_tx(&mut self, tx_body_cbor: &[u8]) -> Result<Vec<u8>, NetworkError> {
        // Inner: array(2)[36, tx_body_cbor]
        let mut inner = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut inner);
        enc.array(2).map_err(cbor_err)?;
        enc.u32(36).map_err(cbor_err)?; // EvaluateTx
        enc.bytes(tx_body_cbor).map_err(cbor_err)?;
        self.block_query(&inner).await
    }

    // ── LocalTxMonitor ───────────────────────────────────────────────────

    /// Acquire a mempool snapshot. Returns the slot number.
    pub async fn monitor_acquire(&mut self) -> Result<u64, NetworkError> {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(1).map_err(cbor_err)?;
        enc.u32(1).map_err(cbor_err)?;

        self.tx_monitor_channel
            .send(buf)
            .await
            .map_err(NetworkError::Mux)?;

        let resp = self
            .tx_monitor_channel
            .recv()
            .await
            .map_err(NetworkError::Mux)?;
        let mut dec = minicbor::Decoder::new(&resp);
        let _ = dec.array();
        let tag = dec
            .u32()
            .map_err(|e| protocol_err_for("LocalTxMonitor", format!("bad monitor acquire: {e}")))?;
        if tag != 2 {
            return Err(protocol_err_for(
                "LocalTxMonitor",
                format!("expected MsgAcquired(2), got {tag}"),
            ));
        }
        let slot = dec
            .u64()
            .map_err(|e| protocol_err_for("LocalTxMonitor", format!("bad mempool slot: {e}")))?;
        Ok(slot)
    }

    /// Check if a transaction is in the mempool.
    pub async fn monitor_has_tx(&mut self, tx_hash: &[u8; 32]) -> Result<bool, NetworkError> {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).map_err(cbor_err)?;
        enc.u32(7).map_err(cbor_err)?;
        enc.bytes(tx_hash).map_err(cbor_err)?;

        self.tx_monitor_channel
            .send(buf)
            .await
            .map_err(NetworkError::Mux)?;

        let resp = self
            .tx_monitor_channel
            .recv()
            .await
            .map_err(NetworkError::Mux)?;
        let mut dec = minicbor::Decoder::new(&resp);
        let _ = dec.array();
        let tag = dec
            .u32()
            .map_err(|e| protocol_err_for("LocalTxMonitor", format!("bad monitor has_tx: {e}")))?;
        if tag != 8 {
            return Err(protocol_err_for(
                "LocalTxMonitor",
                format!("expected MsgReplyHasTx(8), got {tag}"),
            ));
        }
        let has_tx = dec.bool().unwrap_or(false);
        Ok(has_tx)
    }

    /// Get mempool sizes (capacity, size, num_txs).
    pub async fn monitor_get_sizes(&mut self) -> Result<(u32, u32, u32), NetworkError> {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(1).map_err(cbor_err)?;
        enc.u32(9).map_err(cbor_err)?;

        self.tx_monitor_channel
            .send(buf)
            .await
            .map_err(NetworkError::Mux)?;

        let resp = self
            .tx_monitor_channel
            .recv()
            .await
            .map_err(NetworkError::Mux)?;
        let mut dec = minicbor::Decoder::new(&resp);
        let _ = dec.array();
        let tag = dec.u32().map_err(|e| {
            protocol_err_for("LocalTxMonitor", format!("bad monitor get_sizes: {e}"))
        })?;
        if tag != 10 {
            return Err(protocol_err_for(
                "LocalTxMonitor",
                format!("expected MsgReplyGetSizes(10), got {tag}"),
            ));
        }
        let _ = dec.array();
        let capacity = dec
            .u32()
            .map_err(|e| protocol_err_for("LocalTxMonitor", format!("bad capacity: {e}")))?;
        let size = dec
            .u32()
            .map_err(|e| protocol_err_for("LocalTxMonitor", format!("bad size: {e}")))?;
        let num_txs = dec
            .u32()
            .map_err(|e| protocol_err_for("LocalTxMonitor", format!("bad num_txs: {e}")))?;
        Ok((capacity, size, num_txs))
    }

    /// Get the next transaction from the mempool snapshot.
    ///
    /// Returns `Some((tx_hash, tx_cbor))` for the next transaction, or `None` if
    /// there are no more transactions in the mempool.
    ///
    /// The server sends `[6, tx_cbor]` for a present tx, or `[6]` when exhausted.
    /// The tx hash is computed from the returned CBOR (Blake2b-256).
    pub async fn monitor_next_tx(&mut self) -> Result<Option<(Vec<u8>, Vec<u8>)>, NetworkError> {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(1).map_err(cbor_err)?;
        enc.u32(5).map_err(cbor_err)?; // MsgNextTx (tag 5)

        self.tx_monitor_channel
            .send(buf)
            .await
            .map_err(NetworkError::Mux)?;

        let resp = self
            .tx_monitor_channel
            .recv()
            .await
            .map_err(NetworkError::Mux)?;
        let mut dec = minicbor::Decoder::new(&resp);
        let arr_len = dec.array();
        let tag = dec
            .u32()
            .map_err(|e| protocol_err_for("LocalTxMonitor", format!("bad monitor next_tx: {e}")))?;

        match tag {
            6 => {
                // MsgReplyNextTx — array(1) means no tx, array(2) means tx present
                let has_tx = matches!(arr_len, Ok(Some(n)) if n >= 2);
                if has_tx {
                    // #874: the present reply is [6, <GenTx>] where
                    //   <GenTx> = [era_index, tag(24) bstr(tx_cbor)]
                    // (byte-identical to MsgSubmitTx). Accept a bare bytestring
                    // defensively for interop with peers still emitting the old
                    // flat shape.
                    let era_index = match dec.datatype() {
                        Ok(minicbor::data::Type::Array) => {
                            let _ = dec.array().map_err(|e| {
                                protocol_err_for("LocalTxMonitor", format!("bad GenTx array: {e}"))
                            })?;
                            dec.u32().map_err(|e| {
                                protocol_err_for(
                                    "LocalTxMonitor",
                                    format!("bad GenTx era index: {e}"),
                                )
                            })?
                        }
                        // Legacy flat shape [6, bstr(tx)] — no era wrapper.
                        _ => u32::MAX,
                    };
                    let tx_cbor = match dec.datatype() {
                        Ok(minicbor::data::Type::Tag) => {
                            let _ = dec.tag();
                            dec.bytes()
                                .map_err(|e| {
                                    protocol_err_for(
                                        "LocalTxMonitor",
                                        format!("bad GenTx tx bytes: {e}"),
                                    )
                                })?
                                .to_vec()
                        }
                        _ => dec
                            .bytes()
                            .map_err(|e| {
                                protocol_err_for(
                                    "LocalTxMonitor",
                                    format!("bad GenTx tx bytes: {e}"),
                                )
                            })?
                            .to_vec(),
                    };
                    // Canonical tx id = blake2b_256(raw_body_cbor) — the body-span
                    // hash the decoder computes — NOT blake2b over the whole tx
                    // CBOR (#874 Related). Fall back to the whole-tx hash only if
                    // the era is unknown / the tx fails to decode.
                    let tx_hash = match dugite_serialization::decode_transaction(
                        era_index as u16,
                        &tx_cbor,
                    ) {
                        Ok(tx) => tx.hash.as_bytes().to_vec(),
                        Err(_) => dugite_primitives::hash::blake2b_256(&tx_cbor)
                            .as_ref()
                            .to_vec(),
                    };
                    Ok(Some((tx_hash, tx_cbor)))
                } else {
                    Ok(None)
                }
            }
            other => Err(protocol_err_for(
                "LocalTxMonitor",
                format!("unexpected next_tx response tag: {other}"),
            )),
        }
    }

    /// Send `MsgDone` (tag 0) for the LocalTxMonitor protocol — ends the session.
    pub async fn monitor_done(&mut self) -> Result<(), NetworkError> {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(1).map_err(cbor_err)?;
        enc.u32(0).map_err(cbor_err)?; // TAG_DONE

        self.tx_monitor_channel
            .send(buf)
            .await
            .map_err(NetworkError::Mux)
    }

    /// Send `MsgRelease` (tag 3) for the LocalTxMonitor protocol — releases snapshot, returns to StIdle.
    pub async fn monitor_release(&mut self) -> Result<(), NetworkError> {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(1).map_err(cbor_err)?;
        enc.u32(3).map_err(cbor_err)?; // TAG_RELEASE

        self.tx_monitor_channel
            .send(buf)
            .await
            .map_err(NetworkError::Mux)
    }

    // ── LocalTxSubmission ────────────────────────────────────────────────

    /// Submit a signed transaction via the LocalTxSubmission protocol.
    ///
    /// `tx_cbor` is the raw CBOR bytes of the signed transaction.
    /// Returns `Ok(())` if accepted, or an error with the rejection reason.
    pub async fn submit_tx(&mut self, tx_cbor: &[u8]) -> Result<(), NetworkError> {
        // MsgSubmitTx: [0, [era_id, tag(24, tx_bytes)]]
        // era_id is the node's current era (HFC index, `GetCurrentEra`); the tx is
        // wrapped in CBOR tag 24 (wrapCBORinCBOR)
        // `GetCurrentEra` is a LocalStateQuery query, so it needs an acquired state;
        // a connection that has not asked anything yet acquires just for it.
        let era = match self.block_query_era {
            Some(era) => era,
            None => {
                self.acquire().await?;
                let era = self.current_block_query_era().await;
                self.release().await.ok();
                era?
            }
        };
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).map_err(cbor_err)?;
        enc.u32(0).map_err(cbor_err)?;
        enc.array(2).map_err(cbor_err)?;
        enc.u8(era).map_err(cbor_err)?;
        enc.tag(minicbor::data::Tag::new(24)).map_err(cbor_err)?;
        enc.bytes(tx_cbor).map_err(cbor_err)?;

        self.send_tx_submission(buf).await?;

        let resp = self.recv_tx_submission().await?;
        let mut dec = minicbor::Decoder::new(&resp);
        let _ = dec.array();
        let msg_tag = dec.u32().map_err(|e| {
            protocol_err_for("LocalTxSubmission", format!("bad tx response tag: {e}"))
        })?;

        match msg_tag {
            1 => Ok(()),
            2 => {
                // MsgRejectTx is a normal protocol outcome, not a codec
                // failure — surface it as TxRejected so the CLI reports
                // "LocalTxSubmission: transaction rejected: …" instead of the
                // pre-#925 "LocalStateQuery: CBOR decode error: …".
                let reason = decode_reject_reason(&mut dec)
                    .unwrap_or_else(|| "unknown rejection reason".to_string());
                Err(NetworkError::TxRejected { reason })
            }
            other => Err(protocol_err_for(
                "LocalTxSubmission",
                format!("unexpected tx submission response tag: {other}"),
            )),
        }
    }

    // ── Internal helpers ─────────────────────────────────────────────────

    /// Send a BlockQuery in the node's current era and return the raw MsgResult payload bytes.
    ///
    /// Wire format: `MsgQuery [3, [0, [0, [era, [shelley_tag]]]]]`
    /// - Layer 0: MsgQuery(3)
    /// - Layer 1: BlockQuery constructor (0)
    /// - Layer 2: QueryIfCurrent (0)
    /// - Layer 3: era NS index, from `GetCurrentEra`
    /// - Layer 4: `[shelley_tag]`
    async fn send_shelley_query(&mut self, shelley_tag: u32) -> Result<Vec<u8>, NetworkError> {
        let inner = shelley_query_inner(shelley_tag)?;
        self.block_query(&inner).await
    }

    /// The era to name in a `QueryIfCurrent`: the node's current one.
    ///
    /// cardano-cli asks `GetCurrentEra` first and then queries in that era
    /// (`QueryIfCurrent` for any other era is answered with an era mismatch, so
    /// a client that names a fixed era works only while the node is in it). The
    /// answer is cached for the life of the connection and dropped when a reply
    /// reports a mismatch.
    ///
    /// Byron has no Shelley-family queries, so a node still in Byron is refused
    /// here rather than sent a query it cannot answer.
    async fn current_block_query_era(&mut self) -> Result<u8, NetworkError> {
        if let Some(era) = self.block_query_era {
            return Ok(era);
        }
        let era = self.query_era().await?;
        if era == 0 {
            return Err(protocol_err(
                "the node is in the Byron era, which has no Shelley-family ledger queries".into(),
            ));
        }
        let era = u8::try_from(era)
            .map_err(|_| protocol_err(format!("the node reported era index {era}")))?;
        self.block_query_era = Some(era);
        Ok(era)
    }

    /// Send a `QueryIfCurrent` (era-specific) `BlockQuery` in the node's current
    /// era and return the raw `MsgResult` payload.
    ///
    /// `inner` is the era's own query, `array(n) [tag, args..]`. A reply that is
    /// the `Left (MismatchEraInfo ..)` branch is an error, not a payload: the
    /// success branch is `array(1)` and the mismatch `array(2)` (see
    /// [`era_mismatch_error`]).
    async fn block_query(&mut self, inner: &[u8]) -> Result<Vec<u8>, NetworkError> {
        let era = self.current_block_query_era().await?;
        let buf = encode_block_query(era, inner)?;
        self.send_acquired_query(buf).await?;
        let reply = self.recv_query().await?;
        if let Some(err) = era_mismatch_error(&reply) {
            self.block_query_era = None;
            return Err(err);
        }
        Ok(reply)
    }
}

// ── Free-standing helpers ────────────────────────────────────────────────

/// `GetProposedPParamsUpdates` — Shelley LocalStateQuery tag 4.
///
/// Deprecated at N2C V20+ and gone from `decodeShelleyQuery`, so the client no longer
/// sends it (its method, once mistaken for the ledger-state query, is removed). Kept
/// as the constant a wire-bytes test pins against tag 12 (`DebugNewEpochState`).
pub const SHELLEY_TAG_PROPOSED_PPARAMS_UPDATES: u32 = 4;

/// `DebugNewEpochState` — Shelley LocalStateQuery tag 12.
///
/// The query carrying `NewEpochState`; what `cardano-cli query ledger-state`
/// issues.
pub const SHELLEY_TAG_DEBUG_NEW_EPOCH_STATE: u32 = 12;

/// Build the `MsgQuery` body for a Shelley-era `BlockQuery`, without sending
/// it.
///
/// The same composition [`N2CClient::send_shelley_query`] and
/// [`N2CClient::block_query`] put on the wire (`shelley_query_inner`, then
/// `encode_block_query`), so the bytes a named query sends can be pinned by a
/// test with no socket — the defect this
/// guards (#1070) was a call site wired to the wrong tag, which is invisible
/// to any test that only inspects the reply.
#[cfg(test)]
fn encode_shelley_query(era: u8, shelley_tag: u32) -> Result<Vec<u8>, NetworkError> {
    encode_block_query(era, &shelley_query_inner(shelley_tag)?)
}

/// A Shelley-family query with no arguments: `array(1) [tag]`.
fn shelley_query_inner(shelley_tag: u32) -> Result<Vec<u8>, NetworkError> {
    let mut inner = Vec::new();
    let mut enc = minicbor::Encoder::new(&mut inner);
    enc.array(1).map_err(cbor_err)?;
    enc.u32(shelley_tag).map_err(cbor_err)?;
    Ok(inner)
}

/// Convert a minicbor encode error into a `NetworkError`.
fn cbor_err<T: std::fmt::Display>(e: T) -> NetworkError {
    protocol_err(format!("CBOR encode error: {e}"))
}

/// Build a `NetworkError::Protocol` for the LocalStateQuery paths.
fn protocol_err(reason: String) -> NetworkError {
    protocol_err_for("LocalStateQuery", reason)
}

/// Build a `NetworkError::Protocol` labelled with the mini-protocol the
/// failure actually occurred on. Before #925 every N2C client error carried
/// the "LocalStateQuery" label, including LocalTxSubmission and
/// LocalTxMonitor failures.
fn protocol_err_for(protocol: &'static str, reason: String) -> NetworkError {
    NetworkError::Protocol(crate::error::ProtocolError::CborDecode { protocol, reason })
}

/// Clamp a CBOR array/map length header against the bytes still available in
/// the decoder input.
///
/// Every CBOR data item occupies at least one byte, so a well-formed container
/// can never declare more elements than there are remaining bytes. A malicious
/// or buggy N2C server can otherwise send a tiny (~9-byte) header declaring a
/// length near `2^64` and drive the client to allocate billions of elements
/// (OOM) or spin near-forever pushing default values (#873). Clamping the loop
/// bound to `total_len - decoder.position()` makes every such loop bounded by
/// the actual input length. `total_len` is the length of the slice the decoder
/// was constructed over.
fn bounded_cbor_len(declared: u64, total_len: usize, decoder: &minicbor::Decoder<'_>) -> usize {
    let remaining = total_len.saturating_sub(decoder.position());
    declared.min(remaining as u64) as usize
}

/// Encode a QueryHardFork query: `MsgQuery [3, [0, [2, [sub_tag]]]]`.
///
/// Sub-tags: 0=GetInterpreter (EraHistory), 1=GetCurrentEra.
fn encode_hard_fork_query(sub_tag: u32) -> Result<Vec<u8>, NetworkError> {
    // Layer 0: MsgQuery(3), Layer 1: BlockQuery(0),
    // Layer 2: QueryHardFork(2), [sub_tag]
    let mut buf = Vec::new();
    let mut enc = minicbor::Encoder::new(&mut buf);
    enc.array(2).map_err(cbor_err)?;
    enc.u32(3).map_err(cbor_err)?; // MsgQuery
    enc.array(2).map_err(cbor_err)?;
    enc.u32(0).map_err(cbor_err)?; // BlockQuery wrapper
    enc.array(2).map_err(cbor_err)?;
    enc.u32(2).map_err(cbor_err)?; // QueryHardFork
    enc.array(1).map_err(cbor_err)?;
    enc.u32(sub_tag).map_err(cbor_err)?;
    Ok(buf)
}

/// Encode the inner body of a `GetStakeSnapshots` (Shelley tag 20) query.
///
/// The argument is `Maybe (Set (KeyHash StakePool))` (ouroboros-consensus 88ae3dbc20
/// `Shelley/Ledger/Query.hs` L214-216, encoded at L762-763), and cardano-binary's `encodeMaybe`
/// writes `Nothing` as `array(0)` and `Just s` as `array(1) s`. An empty slice asks for all
/// pools: `[20, []]`; otherwise `[20, [tag(258) [<pool_hash>, ...]]]`.
///
/// Each pool ID must be a 28-byte key hash.
pub(crate) fn encode_get_stake_snapshots_query(
    pool_ids: &[Vec<u8>],
) -> Result<Vec<u8>, NetworkError> {
    let mut inner = Vec::new();
    let mut enc = minicbor::Encoder::new(&mut inner);
    enc.array(2).map_err(cbor_err)?;
    enc.u32(20).map_err(cbor_err)?; // GetStakeSnapshots
    encode_maybe_pool_set(&mut enc, (!pool_ids.is_empty()).then_some(pool_ids))?;
    Ok(inner)
}

/// `[tag, Set (Credential Staking)]` for one credential, `[0, key hash]` or `[1, script hash]`.
fn encode_stake_credential_query(
    tag: u32,
    is_script: bool,
    hash: &[u8; 28],
) -> Result<Vec<u8>, NetworkError> {
    let mut inner = Vec::new();
    let mut enc = minicbor::Encoder::new(&mut inner);
    enc.array(2).map_err(cbor_err)?;
    enc.u32(tag).map_err(cbor_err)?;
    enc.tag(minicbor::data::Tag::new(258)).map_err(cbor_err)?;
    enc.array(1).map_err(cbor_err)?;
    enc.array(2).map_err(cbor_err)?;
    enc.u8(u8::from(is_script)).map_err(cbor_err)?;
    enc.bytes(hash).map_err(cbor_err)?;
    Ok(inner)
}

/// `toCBOR (Maybe (Set (KeyHash StakePool)))`.
fn encode_maybe_pool_set(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    pool_ids: Option<&[Vec<u8>]>,
) -> Result<(), NetworkError> {
    let Some(ids) = pool_ids else {
        enc.array(0).map_err(cbor_err)?;
        return Ok(());
    };
    enc.array(1).map_err(cbor_err)?;
    encode_pool_set(enc, ids)
}

/// `toCBOR (Set (KeyHash StakePool))`. cardano-binary's `decodeSetSkel` refuses elements that
/// are not strictly ascending, so the ids are sorted and deduplicated.
fn encode_pool_set(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    pool_ids: &[Vec<u8>],
) -> Result<(), NetworkError> {
    let ids: std::collections::BTreeSet<&Vec<u8>> = pool_ids.iter().collect();
    enc.tag(minicbor::data::Tag::new(258)).map_err(cbor_err)?;
    enc.array(ids.len() as u64).map_err(cbor_err)?;
    for id in ids {
        enc.bytes(id).map_err(cbor_err)?;
    }
    Ok(())
}

/// Encode a BlockQuery (QueryIfCurrent) in `era` with the full HFC telescope.
///
/// Wire format: `MsgQuery [3, [0, [0, [era, <inner>]]]]`
/// - Layer 0: MsgQuery(3)
/// - Layer 1: BlockQuery constructor (0)
/// - Layer 2: QueryIfCurrent (0)
/// - Layer 3: era NS index (Shelley 1 .. Conway 6, Dijkstra 7)
/// - Layer 4: `inner` — pre-encoded era-specific query bytes
fn encode_block_query(era: u8, inner: &[u8]) -> Result<Vec<u8>, NetworkError> {
    let mut buf = Vec::new();
    let mut enc = minicbor::Encoder::new(&mut buf);
    enc.array(2).map_err(cbor_err)?;
    enc.u32(3).map_err(cbor_err)?; // MsgQuery
    enc.array(2).map_err(cbor_err)?;
    enc.u32(0).map_err(cbor_err)?; // BlockQuery
    enc.array(2).map_err(cbor_err)?;
    enc.u32(0).map_err(cbor_err)?; // QueryIfCurrent
    enc.array(2).map_err(cbor_err)?;
    enc.u8(era).map_err(cbor_err)?; // era NS index
    enc.writer_mut().extend_from_slice(inner);
    Ok(buf)
}

/// The HFC era name, as `singleEraName` reports it.
fn hfc_era_name(index: u64) -> &'static str {
    match index {
        0 => "Byron",
        1 => "Shelley",
        2 => "Allegra",
        3 => "Mary",
        4 => "Alonzo",
        5 => "Babbage",
        6 => "Conway",
        7 => "Dijkstra",
        _ => "an unknown era",
    }
}

/// If `reply` is `MsgResult [4, Left (MismatchEraInfo ..)]`, the error it stands for.
///
/// `encodeEitherMismatch` (ouroboros-consensus release-5.4.0.1
/// `HardFork/Combinator/Serialisation/Common.hs` L546-556) writes the success
/// branch as `array(1) [result]` and the mismatch as
/// `array(2) [[query era, name], [ledger era, name]]`. A `BlockQuery`'s reply
/// always carries one of the two, so an `array(2)` here is a mismatch.
fn era_mismatch_error(reply: &[u8]) -> Option<NetworkError> {
    let mut dec = minicbor::Decoder::new(reply);
    if dec.array().ok()? != Some(2) || dec.u32().ok()? != 4 {
        return None;
    }
    if dec.array().ok()? != Some(2) {
        return None;
    }
    let mut era = || -> Option<(u64, String)> {
        if dec.array().ok()? != Some(2) {
            return None;
        }
        let index = dec.u64().ok()?;
        let name = dec.str().map(str::to_string).unwrap_or_default();
        Some((index, name))
    };
    let (query_era, query_name) = era()?;
    let (ledger_era, ledger_name) = era()?;
    let name = |index: u64, reported: &str| {
        if reported.is_empty() {
            hfc_era_name(index).to_string()
        } else {
            reported.to_string()
        }
    };
    Some(protocol_err(format!(
        "era mismatch: the query was sent for era {query_era} ({}) but the node's ledger is in \
         era {ledger_era} ({})",
        name(query_era, &query_name),
        name(ledger_era, &ledger_name),
    )))
}

/// Strip the `MsgResult [4, ...]` envelope from a response payload.
fn strip_msg_result(decoder: &mut minicbor::Decoder) -> Result<(), NetworkError> {
    let _ = decoder.array();
    let tag = decoder.u32().unwrap_or(999);
    if tag != 4 {
        return Err(protocol_err(format!("expected MsgResult(4), got {tag}")));
    }
    Ok(())
}

/// Strip the HardFork Combinator EitherMismatch success wrapper `[result]`.
///
/// BlockQuery QueryIfCurrent results are wrapped in an array(1): `[result]`.
/// The HFC uses array length as discriminator: 1 = success, 2 = era mismatch.
/// After stripping, the decoder is positioned at the actual result.
/// If the response is unwrapped (non-BlockQuery), the position is reset
/// so the caller can parse directly.
fn strip_hfc_wrapper(decoder: &mut minicbor::Decoder) -> Result<(), NetworkError> {
    let pos = decoder.position();
    match decoder.array() {
        Ok(Some(1)) => {
            // HFC success: array(1) containing the result — decoder is now at the result
            Ok(())
        }
        Ok(Some(2)) => {
            // HFC era mismatch: array(2) [query_era, ledger_era]
            // This shouldn't happen in normal operation; reset and let caller handle.
            decoder.set_position(pos);
            Ok(())
        }
        _ => {
            decoder.set_position(pos);
            Ok(())
        }
    }
}

/// Parse a `GetLedgerTip` (Shelley BlockQuery tag 0) MsgResult into a [`TipResult`].
///
/// Wire shape (captured from cardano-node 10.6.2, see issue #407):
/// ```text
/// 82 04 81 82 1a 06884258 5820 <32-byte hash>
/// ```
/// i.e. `MsgResult [4, [[slot, hash]]]`:
/// - `[4, ...]`   — MsgResult envelope
/// - `array(1)`   — HFC EitherMismatch success wrapper (BlockQuery > QueryIfCurrent)
/// - `[slot, hash]` — bare `Point`
///
/// `GetLedgerTip` returns a `Point`, **not** a `Tip`: there is no block number
/// in the payload. The returned [`TipResult::block_no`] is therefore always
/// `None`. Callers that need the block number should call
/// [`N2CClient::query_block_no`] (`GetChainBlockNo`, top-level outer tag 2).
///
/// Dispatch-by-opcode: this function is specialised for tag 0 and does not
/// attempt to handle the legacy `[[slot, hash], block_no]` `Tip` shape. That
/// shape was previously emitted by dugite's own server as a bug — the server
/// now also emits the bare-Point form, so there is no legacy form to parse.
fn parse_ledger_tip_result(payload: &[u8]) -> Result<TipResult, NetworkError> {
    let mut dec = minicbor::Decoder::new(payload);
    strip_msg_result(&mut dec)?;
    strip_hfc_wrapper(&mut dec)?;

    // Point: [slot, hash]
    let point_len = dec
        .array()
        .map_err(|e| protocol_err(format!("bad ledger-tip point array: {e}")))?;
    if point_len != Some(2) {
        return Err(protocol_err(format!(
            "GetLedgerTip Point must be array(2), got {point_len:?}"
        )));
    }
    let slot = dec
        .u64()
        .map_err(|e| protocol_err(format!("bad slot: {e}")))?;
    let hash = dec
        .bytes()
        .map_err(|e| protocol_err(format!("bad hash: {e}")))?
        .to_vec();

    Ok(TipResult {
        slot,
        hash,
        block_no: None,
        epoch: 0,
        era: 0,
    })
}

/// Parse a `GetChainPoint` (top-level outer tag 3) MsgResult into a `(slot, hash)` pair.
///
/// Wire shape:
/// ```text
/// [4, [slot, hash]]   -- Point, top-level (no HFC wrapper)
/// [4, []]             -- Point::Origin
/// ```
///
/// Returns `None` for `Point::Origin`.
fn parse_chain_point_result(payload: &[u8]) -> Result<Option<(u64, Vec<u8>)>, NetworkError> {
    let mut dec = minicbor::Decoder::new(payload);
    strip_msg_result(&mut dec)?;
    // Top-level query: no HFC wrapper. Use strip_hfc_wrapper defensively — it
    // resets position if no `array(1)` is present, so top-level replies parse
    // correctly.
    strip_hfc_wrapper(&mut dec)?;

    let point_len = dec
        .array()
        .map_err(|e| protocol_err(format!("bad chain-point array: {e}")))?;
    match point_len {
        Some(0) => Ok(None),
        Some(2) => {
            let slot = dec
                .u64()
                .map_err(|e| protocol_err(format!("bad slot: {e}")))?;
            let hash = dec
                .bytes()
                .map_err(|e| protocol_err(format!("bad hash: {e}")))?
                .to_vec();
            Ok(Some((slot, hash)))
        }
        other => Err(protocol_err(format!(
            "GetChainPoint Point must be array(0|2), got {other:?}"
        ))),
    }
}

/// Parse a `GetEpochNo` MsgResult into a `u64`.
fn parse_epoch_result(payload: &[u8]) -> Result<u64, NetworkError> {
    let mut dec = minicbor::Decoder::new(payload);
    strip_msg_result(&mut dec)?;
    strip_hfc_wrapper(&mut dec)?;
    dec.u64()
        .map_err(|e| protocol_err(format!("bad epoch: {e}")))
}

/// Convert a UTCTime triple `(year, day_of_year, pico_of_day)` to ISO-8601 UTC.
fn utctime_to_iso8601(year: u32, day_of_year: u32, pico_of_day: u64) -> String {
    let is_leap = (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400);
    let days_in_months: [u32; 12] = if is_leap {
        [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    } else {
        [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    };
    let mut remaining = day_of_year;
    let mut month = 1u32;
    for &days in &days_in_months {
        if remaining <= days {
            break;
        }
        remaining -= days;
        month += 1;
    }
    let day = remaining;
    let secs_of_day = (pico_of_day / 1_000_000_000_000) as u32;
    let hours = secs_of_day / 3600;
    let minutes = (secs_of_day % 3600) / 60;
    let seconds = secs_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hours:02}:{minutes:02}:{seconds:02}Z")
}

/// Format a tagged rational `(num, den)` as a cardano-cli compatible decimal.
fn format_rational_decimal(num: u64, den: u64) -> String {
    if den == 0 {
        return "0.0".to_string();
    }
    let int_part = num / den;
    let remainder = num % den;
    if remainder == 0 {
        return format!("{int_part}.0");
    }
    let mut frac_digits = String::new();
    let mut rem = remainder;
    for _ in 0..12 {
        rem *= 10;
        frac_digits.push(char::from_digit((rem / den) as u32, 10).unwrap_or('0'));
        rem %= den;
        if rem == 0 {
            break;
        }
    }
    let trimmed = frac_digits.trim_end_matches('0');
    let trimmed = if trimmed.is_empty() { "0" } else { trimmed };
    format!("{int_part}.{trimmed}")
}

/// Decode one `costModels` map entry (`language => [cost, ...]`) and push its
/// rendered JSON fragment onto `cm_entries`. Split out of
/// `parse_protocol_params_cbor` so both the definite- and indefinite-length
/// map arms can share it without duplicating the (already-fiddly)
/// definite/indefinite handling for the nested cost array.
fn decode_one_cost_model_entry(
    decoder: &mut minicbor::Decoder<'_>,
    payload: &[u8],
    cm_entries: &mut Vec<String>,
) {
    let lang = decoder.u32().unwrap_or(0);
    let lang_name = match lang {
        0 => "PlutusV1",
        1 => "PlutusV2",
        2 => "PlutusV3",
        _ => "Unknown",
    };
    let mut costs = Vec::new();
    match decoder.array() {
        Ok(Some(cost_len)) => {
            // #873: a ~9-byte header must not push billions of zeros —
            // bound against remaining input.
            let cost_len = bounded_cbor_len(cost_len, payload.len(), decoder);
            for _ in 0..cost_len {
                // Stop on the first malformed cost entry instead of
                // silently pushing 0 forever.
                match decoder.i64() {
                    Ok(c) => costs.push(c),
                    Err(_) => break,
                }
            }
        }
        Ok(None) => loop {
            match decoder.datatype() {
                Ok(minicbor::data::Type::Break) => {
                    let _ = decoder.skip();
                    break;
                }
                Ok(_) => match decoder.i64() {
                    Ok(c) => costs.push(c),
                    Err(_) => break,
                },
                Err(_) => break,
            }
        },
        Err(_) => {}
    }
    let costs_str: Vec<String> = costs.iter().map(|c| c.to_string()).collect();
    cm_entries.push(format!("    \"{lang_name}\": [{}]", costs_str.join(", ")));
}

/// Parse protocol params from MsgResult CBOR into a JSON string matching
/// `cardano-cli 10.x` output format.
#[allow(clippy::too_many_lines)]
fn parse_protocol_params_cbor(payload: &[u8]) -> Result<String, NetworkError> {
    let mut decoder = minicbor::Decoder::new(payload);
    strip_msg_result(&mut decoder)?;
    strip_hfc_wrapper(&mut decoder)?;

    match decoder.datatype() {
        Ok(minicbor::data::Type::Array) => {
            let arr_len_declared = decoder
                .array()
                .map_err(|e| protocol_err(format!("bad array: {e}")))?
                .unwrap_or(0);
            // #873: never trust the declared count — bound it to the input.
            let arr_len = bounded_cbor_len(arr_len_declared, payload.len(), &decoder) as u64;

            let field_names: &[&str] = &[
                "txFeePerByte",
                "txFeeFixed",
                "maxBlockBodySize",
                "maxTxSize",
                "maxBlockHeaderSize",
                "stakeAddressDeposit",
                "stakePoolDeposit",
                "poolRetireMaxEpoch",
                "stakePoolTargetNum",
            ];

            let rational_fields: &[&str] =
                &["poolPledgeInfluence", "monetaryExpansion", "treasuryCut"];

            let mut entries = Vec::new();

            for i in 0..arr_len {
                match i {
                    0..=8 => {
                        let val = decoder.u64().unwrap_or(0);
                        if let Some(name) = field_names.get(i as usize) {
                            entries.push(format!("  \"{name}\": {val}"));
                        }
                    }
                    9..=11 => {
                        let _ = decoder.tag();
                        let _ = decoder.array();
                        let num = decoder.u64().unwrap_or(0);
                        let den = decoder.u64().unwrap_or(1);
                        if let Some(name) = rational_fields.get((i - 9) as usize) {
                            let decimal = format_rational_decimal(num, den);
                            entries.push(format!("  \"{name}\": {decimal}"));
                        }
                    }
                    12 => {
                        let _ = decoder.array();
                        let major = decoder.u64().unwrap_or(0);
                        let minor = decoder.u64().unwrap_or(0);
                        entries.push(format!(
                            "  \"protocolVersion\": {{\n    \"major\": {major},\n    \"minor\": {minor}\n  }}"
                        ));
                    }
                    13 => {
                        let val = decoder.u64().unwrap_or(0);
                        entries.push(format!("  \"minPoolCost\": {val}"));
                    }
                    14 => {
                        let val = decoder.u64().unwrap_or(0);
                        entries.push(format!("  \"utxoCostPerByte\": {val}"));
                    }
                    15 => {
                        let mut cm_entries = Vec::new();
                        // Real cost models are always encoded indefinite-length —
                        // 166+ params comfortably exceeds the threshold-23 rule
                        // (#938's class) that switches CBOR to indefinite framing
                        // — so `decoder.map()`/`.array()` returning `None` here is
                        // the COMMON case on real data, not an edge case. `None`
                        // still consumes the container's header; the elements must
                        // then be read in a loop terminated by an explicit `Break`
                        // marker (which itself must be consumed via `.skip()`), or
                        // the decoder cursor desyncs for every subsequent field —
                        // this was previously unhandled and broke every real
                        // `query protocol-parameters` call.
                        match decoder.map() {
                            Ok(Some(map_len)) => {
                                // #873: bound the language-count against the input.
                                let map_len = bounded_cbor_len(map_len, payload.len(), &decoder);
                                for _ in 0..map_len {
                                    decode_one_cost_model_entry(
                                        &mut decoder,
                                        payload,
                                        &mut cm_entries,
                                    );
                                }
                            }
                            Ok(None) => loop {
                                match decoder.datatype() {
                                    Ok(minicbor::data::Type::Break) => {
                                        let _ = decoder.skip();
                                        break;
                                    }
                                    Ok(_) => decode_one_cost_model_entry(
                                        &mut decoder,
                                        payload,
                                        &mut cm_entries,
                                    ),
                                    Err(_) => break,
                                }
                            },
                            Err(_) => {
                                let _ = decoder.skip();
                            }
                        }
                        entries.push(format!(
                            "  \"costModels\": {{\n{}\n  }}",
                            cm_entries.join(",\n")
                        ));
                    }
                    16 => {
                        let _ = decoder.array();
                        let _ = decoder.tag();
                        let _ = decoder.array();
                        let mem_num = decoder.u64().unwrap_or(0);
                        let mem_den = decoder.u64().unwrap_or(1);
                        let _ = decoder.tag();
                        let _ = decoder.array();
                        let step_num = decoder.u64().unwrap_or(0);
                        let step_den = decoder.u64().unwrap_or(1);
                        let mem_decimal = format_rational_decimal(mem_num, mem_den);
                        let step_decimal = format_rational_decimal(step_num, step_den);
                        entries.push(format!(
                            "  \"executionUnitPrices\": {{\n    \"priceMemory\": {mem_decimal},\n    \"priceSteps\": {step_decimal}\n  }}"
                        ));
                    }
                    17 => {
                        let _ = decoder.array();
                        let mem = decoder.u64().unwrap_or(0);
                        let steps = decoder.u64().unwrap_or(0);
                        entries.push(format!(
                            "  \"maxTxExecutionUnits\": {{\n    \"memory\": {mem},\n    \"steps\": {steps}\n  }}"
                        ));
                    }
                    18 => {
                        let _ = decoder.array();
                        let mem = decoder.u64().unwrap_or(0);
                        let steps = decoder.u64().unwrap_or(0);
                        entries.push(format!(
                            "  \"maxBlockExecutionUnits\": {{\n    \"memory\": {mem},\n    \"steps\": {steps}\n  }}"
                        ));
                    }
                    19 => {
                        let val = decoder.u64().unwrap_or(0);
                        entries.push(format!("  \"maxValueSize\": {val}"));
                    }
                    20 => {
                        let val = decoder.u64().unwrap_or(0);
                        entries.push(format!("  \"collateralPercentage\": {val}"));
                    }
                    21 => {
                        let val = decoder.u64().unwrap_or(0);
                        entries.push(format!("  \"maxCollateralInputs\": {val}"));
                    }
                    22 => {
                        let pvt_names = [
                            "pvtMotionNoConfidence",
                            "pvtCommitteeNormal",
                            "pvtCommitteeNoConfidence",
                            "pvtHardForkInitiation",
                            "pvtPPSecurityGroup",
                        ];
                        let _ = decoder.array();
                        let mut pvt_entries = Vec::new();
                        for name in &pvt_names {
                            let _ = decoder.tag();
                            let _ = decoder.array();
                            let num = decoder.u64().unwrap_or(0);
                            let den = decoder.u64().unwrap_or(1);
                            let decimal = format_rational_decimal(num, den);
                            pvt_entries.push(format!("    \"{name}\": {decimal}"));
                        }
                        entries.push(format!(
                            "  \"poolVotingThresholds\": {{\n{}\n  }}",
                            pvt_entries.join(",\n")
                        ));
                    }
                    23 => {
                        let dvt_names = [
                            "dvtMotionNoConfidence",
                            "dvtCommitteeNormal",
                            "dvtCommitteeNoConfidence",
                            "dvtUpdateToConstitution",
                            "dvtHardForkInitiation",
                            "dvtPPNetworkGroup",
                            "dvtPPEconomicGroup",
                            "dvtPPTechnicalGroup",
                            "dvtPPGovGroup",
                            "dvtTreasuryWithdrawal",
                        ];
                        let _ = decoder.array();
                        let mut dvt_entries = Vec::new();
                        for name in &dvt_names {
                            let _ = decoder.tag();
                            let _ = decoder.array();
                            let num = decoder.u64().unwrap_or(0);
                            let den = decoder.u64().unwrap_or(1);
                            let decimal = format_rational_decimal(num, den);
                            dvt_entries.push(format!("    \"{name}\": {decimal}"));
                        }
                        entries.push(format!(
                            "  \"drepVotingThresholds\": {{\n{}\n  }}",
                            dvt_entries.join(",\n")
                        ));
                    }
                    24 => {
                        let val = decoder.u64().unwrap_or(0);
                        entries.push(format!("  \"committeeMinSize\": {val}"));
                    }
                    25 => {
                        let val = decoder.u64().unwrap_or(0);
                        entries.push(format!("  \"committeeMaxTermLength\": {val}"));
                    }
                    26 => {
                        let val = decoder.u64().unwrap_or(0);
                        entries.push(format!("  \"govActionLifetime\": {val}"));
                    }
                    27 => {
                        let val = decoder.u64().unwrap_or(0);
                        entries.push(format!("  \"govActionDeposit\": {val}"));
                    }
                    28 => {
                        let val = decoder.u64().unwrap_or(0);
                        entries.push(format!("  \"dRepDeposit\": {val}"));
                    }
                    29 => {
                        let val = decoder.u64().unwrap_or(0);
                        entries.push(format!("  \"dRepActivity\": {val}"));
                    }
                    30 => {
                        let _ = decoder.tag();
                        let _ = decoder.array();
                        let num = decoder.u64().unwrap_or(0);
                        let den = decoder.u64().unwrap_or(1);
                        let decimal = format_rational_decimal(num, den);
                        entries.push(format!("  \"minFeeRefScriptCostPerByte\": {decimal}"));
                    }
                    _ => {
                        let _ = decoder.skip();
                    }
                }
            }
            Ok(format!("{{\n{}\n}}", entries.join(",\n")))
        }
        Ok(minicbor::data::Type::Map) => {
            let map_len_declared = decoder
                .map()
                .map_err(|e| protocol_err(format!("bad map: {e}")))?
                .unwrap_or(0);
            // #873: this branch skip()s each value and swallows decode errors, so
            // an unbounded declared count would spin — bound it to the input.
            let map_len = bounded_cbor_len(map_len_declared, payload.len(), &decoder);
            let mut entries = Vec::new();
            for _ in 0..map_len {
                let key = decoder.u32().unwrap_or(999);
                if decoder.skip().is_err() {
                    break;
                }
                entries.push(format!("  \"key_{key}\": \"skipped\""));
            }
            Ok(format!("{{\n{}\n}}", entries.join(",\n")))
        }
        Ok(minicbor::data::Type::String) => decoder
            .str()
            .map(|s| s.to_string())
            .map_err(|e| protocol_err(format!("bad string: {e}"))),
        Ok(dt) => Err(protocol_err(format!(
            "unexpected CBOR type for protocol params: {dt:?}"
        ))),
        Err(e) => Err(protocol_err(format!("decode error: {e}"))),
    }
}

// ── Transaction rejection decoding ───────────────────────────────────────

/// Decode the nested `MsgRejectTx` reason from CBOR wire format.
pub(crate) fn decode_reject_reason(decoder: &mut minicbor::Decoder<'_>) -> Option<String> {
    // `encodeEitherMismatch`: two eras when the tx is not of the ledger's, one element otherwise.
    if decoder.array().ok()? == Some(2) {
        let mut era = || {
            decoder.array().ok()?;
            decoder.u8().ok()?;
            Some(decoder.str().ok()?.to_string())
        };
        let (tx, ledger) = (era()?, era()?);
        return Some(format!(
            "the transaction is for the {tx} era, but the node is in the {ledger} era"
        ));
    }
    let _ = decoder.array().ok()?;
    let _era_idx = decoder.u8().ok()?;
    let n_errors = decoder.array().ok()??;
    if n_errors == 0 {
        return Some("no errors in ApplyTxError".to_string());
    }

    let mut reasons = Vec::new();
    for _ in 0..n_errors {
        if let Some(reason) = decode_conway_pred_failure(decoder) {
            reasons.push(reason);
        } else {
            reasons.push("(undecodable error)".to_string());
            break;
        }
    }
    Some(reasons.join("; "))
}

/// Read every entry of a CBOR map, definite or indefinite (`encodeMap` goes
/// indefinite above 23 entries, `Encoder.hs` L430-444). `entry` reads one
/// key and value and returns `None` on a decode error, which fails the map.
fn read_map_entries<'b, T>(
    decoder: &mut minicbor::Decoder<'b>,
    mut entry: impl FnMut(&mut minicbor::Decoder<'b>) -> Option<T>,
) -> Option<Vec<T>> {
    let mut out = Vec::new();
    match decoder.map().ok()? {
        Some(n) => {
            for _ in 0..n {
                out.push(entry(decoder)?);
            }
        }
        None => loop {
            if decoder.datatype().ok()? == minicbor::data::Type::Break {
                decoder.skip().ok()?;
                break;
            }
            out.push(entry(decoder)?);
        },
    }
    Some(out)
}

/// Decode a single `ConwayLedgerPredFailure` from the CBOR stream.
fn decode_conway_pred_failure(decoder: &mut minicbor::Decoder<'_>) -> Option<String> {
    let _ = decoder.array().ok()?;
    let tag = decoder.u8().ok()?;
    match tag {
        1 => decode_conway_utxow_failure(decoder),
        3 => decode_conway_gov_failure(decoder),
        7 => {
            let text = decoder.str().ok()?;
            Some(text.to_string())
        }
        8 => {
            // ConwayWithdrawalsMissingAccounts(Withdrawals)
            // Wire: { reward_account_bytes => coin, ... }
            let entries = read_map_entries(decoder, |decoder| {
                let addr = decoder.bytes().ok()?;
                let coin = decoder.u64().ok()?;
                Some(format!("{}=>{coin}", hex::encode(addr)))
            })?;
            Some(format!(
                "ConwayWithdrawalsMissingAccounts({})",
                entries.join(",")
            ))
        }
        9 => {
            // ConwayIncompleteWithdrawals(NonEmptyMap RewardAccount (Mismatch 'RelEQ Coin))
            // Wire: { reward_account_bytes => [supplied, expected], ... }
            let entries = read_map_entries(decoder, |decoder| {
                let addr = decoder.bytes().ok()?;
                let _ = decoder.array().ok()?;
                let supplied = decoder.u64().ok()?;
                let expected = decoder.u64().ok()?;
                Some(format!(
                    "{}=>supplied={supplied},expected={expected}",
                    hex::encode(addr)
                ))
            })?;
            Some(format!(
                "ConwayIncompleteWithdrawals({})",
                entries.join(",")
            ))
        }
        other => {
            let _ = decoder.skip();
            Some(format!("ConwayLedgerPredFailure(tag={other})"))
        }
    }
}

/// Decode `ConwayGovPredFailure` (Ledger tag 3 = ConwayGovFailure).
///
/// Wire shape: `array(N+1)[gov_tag, payload_items...]`
///
/// Inner tags:
///   0  = GovActionsDoNotExist   → [GovActionId, ...]
///   5  = DisallowedVoters       → [(Voter, GovActionId), ...]
///   9  = VotingOnExpiredGovAction → [(Voter, GovActionId), ...]
///   14 = VotersDoNotExist       → [Voter, ...]
///   16 = ProposalReturnAccountDoesNotExist → return_addr_bytes
///   18 = UnelectedCommitteeVoters → [Credential, ...]
fn decode_conway_gov_failure(decoder: &mut minicbor::Decoder<'_>) -> Option<String> {
    let _ = decoder.array().ok()?;
    let gov_tag = decoder.u8().ok()?;
    match gov_tag {
        // Tag 0: GovActionsDoNotExist — [GovActionId, ...]
        0 => {
            let n = decoder.array().ok().flatten().unwrap_or(0);
            let mut ids: Vec<String> = Vec::new();
            for _ in 0..n {
                if let Some(id) = decode_gov_action_id(decoder) {
                    ids.push(id);
                } else {
                    let _ = decoder.skip();
                }
            }
            Some(format!("GovActionsDoNotExist({})", ids.join(",")))
        }
        // Tag 5: DisallowedVoters — [(Voter, GovActionId), ...]
        5 => {
            let n = decoder.array().ok().flatten().unwrap_or(0);
            let mut parts: Vec<String> = Vec::new();
            for _ in 0..n {
                let _ = decoder.array().ok()?; // pair array
                let voter = decode_voter_str(decoder).unwrap_or_else(|| {
                    let _ = decoder.skip();
                    "?voter".to_string()
                });
                let action = decode_gov_action_id(decoder).unwrap_or_else(|| {
                    let _ = decoder.skip();
                    "?action".to_string()
                });
                parts.push(format!("{voter}@{action}"));
            }
            Some(format!("DisallowedVoters({})", parts.join(",")))
        }
        // Tag 9: VotingOnExpiredGovAction — [(Voter, GovActionId), ...]
        9 => {
            let n = decoder.array().ok().flatten().unwrap_or(0);
            let mut parts: Vec<String> = Vec::new();
            for _ in 0..n {
                let _ = decoder.array().ok()?;
                let voter = decode_voter_str(decoder).unwrap_or_else(|| {
                    let _ = decoder.skip();
                    "?voter".to_string()
                });
                let action = decode_gov_action_id(decoder).unwrap_or_else(|| {
                    let _ = decoder.skip();
                    "?action".to_string()
                });
                parts.push(format!("{voter}@{action}"));
            }
            Some(format!("VotingOnExpiredGovAction({})", parts.join(",")))
        }
        // Tag 14: VotersDoNotExist — [Voter, ...]
        14 => {
            let n = decoder.array().ok().flatten().unwrap_or(0);
            let mut voters: Vec<String> = Vec::new();
            for _ in 0..n {
                voters.push(decode_voter_str(decoder).unwrap_or_else(|| {
                    let _ = decoder.skip();
                    "?voter".to_string()
                }));
            }
            Some(format!("VotersDoNotExist({})", voters.join(",")))
        }
        // Tag 16: ProposalReturnAccountDoesNotExist — bytes
        16 => {
            let addr = decoder.bytes().ok()?;
            Some(format!(
                "ProposalReturnAccountDoesNotExist({})",
                hex::encode(addr)
            ))
        }
        // Tag 18: UnelectedCommitteeVoters — [Credential, ...]
        18 => {
            let n = decoder.array().ok().flatten().unwrap_or(0);
            let mut creds: Vec<String> = Vec::new();
            for _ in 0..n {
                let _ = decoder.array().ok()?;
                let disc = decoder.u8().ok().unwrap_or(99);
                let hash = decoder.bytes().ok().unwrap_or(&[]);
                creds.push(format!("{}:{}", disc, hex::encode(hash)));
            }
            Some(format!("UnelectedCommitteeVoters({})", creds.join(",")))
        }
        other => {
            let _ = decoder.skip();
            Some(format!("ConwayGovPredFailure(tag={other})"))
        }
    }
}

/// Decode a `GovActionId` from the CBOR stream: `array(2)[txhash_bytes, action_idx]`.
fn decode_gov_action_id(decoder: &mut minicbor::Decoder<'_>) -> Option<String> {
    let _ = decoder.array().ok()?;
    let hash = decoder.bytes().ok()?;
    let idx = decoder.u32().ok()?;
    Some(format!("{}#{}", hex::encode(hash), idx))
}

/// Decode a `Voter` from the CBOR stream: `array(2)[disc, hash28_bytes]`.
fn decode_voter_str(decoder: &mut minicbor::Decoder<'_>) -> Option<String> {
    let _ = decoder.array().ok()?;
    let disc = decoder.u8().ok()?;
    let hash = decoder.bytes().ok()?;
    let kind = match disc {
        0 => "CC-key",
        1 => "CC-script",
        2 => "DRep-key",
        3 => "DRep-script",
        4 => "SPO",
        _ => "?",
    };
    Some(format!("{kind}:{}", hex::encode(hash)))
}

/// Decode `ConwayUtxowPredFailure` which wraps `UtxoFailure`.
fn decode_conway_utxow_failure(decoder: &mut minicbor::Decoder<'_>) -> Option<String> {
    let _ = decoder.array().ok()?;
    let tag = decoder.u8().ok()?;
    match tag {
        // Tag 0: UtxoFailure — delegates to ConwayUtxoPredFailure
        0 => decode_conway_utxo_pred_failure(decoder),
        // Tag 1: InvalidWitnessesUTXOW — list of invalid vkey witnesses
        1 => {
            let _ = decoder.skip(); // skip the vkey list
            Some("InvalidWitnessesUTXOW: invalid witness signature(s)".to_string())
        }
        // Tag 2: MissingVKeyWitnessesUTXOW — tag(258) set of missing keyhashes
        2 => {
            let n = decode_tagged_set_count(decoder).unwrap_or(0);
            // Skip keyhash bytes
            for _ in 0..n {
                let _ = decoder.skip();
            }
            Some(format!(
                "MissingVKeyWitnessesUTXOW: {n} missing key witness(es)"
            ))
        }
        // Tag 3: MissingScriptWitnessesUTXOW
        3 => {
            let _ = decoder.skip();
            Some("MissingScriptWitnessesUTXOW: missing script witness(es)".to_string())
        }
        // Tag 13: ScriptIntegrityHashMismatch (formerly PPViewHashesDontMatch pre-PV11) — [supplied_maybe, expected_maybe]
        13 => {
            let _ = decoder.skip(); // supplied StrictMaybe
            let _ = decoder.skip(); // expected StrictMaybe
            Some("ScriptIntegrityHashMismatch: script data hash mismatch".to_string())
        }
        other => {
            let _ = decoder.skip();
            Some(format!("ConwayUtxowPredFailure(tag={other})"))
        }
    }
}

/// A bound of a `ValidityInterval`: `StrictMaybe SlotNo`, `[]` or `[slot]`.
fn decode_strict_maybe_slot(decoder: &mut minicbor::Decoder<'_>) -> Option<Option<u64>> {
    match decoder.array().ok()? {
        Some(0) => Some(None),
        Some(1) => decoder.u64().ok().map(Some),
        _ => None,
    }
}

/// Decode a `ConwayUtxoPredFailure` variant into a human-readable string.
fn decode_conway_utxo_pred_failure(decoder: &mut minicbor::Decoder<'_>) -> Option<String> {
    let _ = decoder.array().ok()?;
    let tag = decoder.u8().ok()?;
    match tag {
        // Tag 1: BadInputsUTxO — tag(258) set of TxIn
        1 => {
            let n = decode_tagged_set_count(decoder).unwrap_or(0);
            let mut inputs = Vec::new();
            for _ in 0..n {
                if let Some(txin) = decode_txin(decoder) {
                    inputs.push(txin);
                } else {
                    let _ = decoder.skip();
                }
            }
            Some(format!("BadInputsUTxO: [{}]", inputs.join(", ")))
        }
        // Tag 2: OutsideValidityIntervalUTxO — [ValidityInterval, current_slot]
        2 => {
            decoder.array().ok()?;
            let from = decode_strict_maybe_slot(decoder)?;
            let until = decode_strict_maybe_slot(decoder)?;
            let current = decoder.u64().ok()?;
            let bound = |slot: Option<u64>| slot.map_or("none".to_string(), |s| s.to_string());
            Some(format!(
                "OutsideValidityInterval: valid from slot {}, invalid from slot {}, current slot {current}",
                bound(from),
                bound(until)
            ))
        }
        // Tag 3: MaxTxSizeUTxO — [supplied, expected]
        3 => {
            let supplied = decoder.u64().ok().unwrap_or(0);
            let expected = decoder.u64().ok().unwrap_or(0);
            Some(format!(
                "MaxTxSizeUTxO: tx size {supplied} > max {expected}"
            ))
        }
        // Tag 4: InputSetEmptyUTxO
        4 => Some("InputSetEmptyUTxO: no inputs".to_string()),
        // Tag 5: FeeTooSmallUTxO — [min_fee, actual_fee] (swapped)
        5 => {
            let expected = decoder.u64().ok().unwrap_or(0);
            let supplied = decoder.u64().ok().unwrap_or(0);
            Some(format!(
                "FeeTooSmallUTxO: minimum fee {expected} lovelace, actual fee {supplied} lovelace"
            ))
        }
        // Tag 6: ValueNotConservedUTxO — [consumed, produced]
        6 => {
            let consumed = decoder.u64().ok().unwrap_or(0);
            let produced = decoder.u64().ok().unwrap_or(0);
            Some(format!(
                "ValueNotConservedUTxO: consumed {consumed} lovelace, produced {produced} lovelace"
            ))
        }
        // Tag 9: OutputTooSmallUTxO — list of txouts
        9 => {
            let _ = decoder.skip(); // skip txout list
            Some("OutputTooSmallUTxO: output(s) below minimum value".to_string())
        }
        // Tag 11: OutputTooBigUTxO — list of [actual_size, max_size, txout]
        11 => {
            let _ = decoder.skip();
            Some("OutputTooBigUTxO: output value(s) exceed CBOR size limit".to_string())
        }
        // Tag 12: InsufficientCollateral — [balance_delta, required_collateral]
        12 => {
            let delta = decoder.i64().ok().unwrap_or(0);
            let required = decoder.u64().ok().unwrap_or(0);
            Some(format!(
                "InsufficientCollateral: balance {delta}, required {required} lovelace"
            ))
        }
        // Tag 15: CollateralContainsNonADA — value
        15 => {
            let _ = decoder.skip();
            Some("CollateralContainsNonADA: collateral contains non-ADA tokens".to_string())
        }
        // Tag 18: TooManyCollateralInputs — [max, actual] (swapped)
        18 => {
            let expected = decoder.u64().ok().unwrap_or(0);
            let supplied = decoder.u64().ok().unwrap_or(0);
            Some(format!(
                "TooManyCollateralInputs: max {expected}, provided {supplied}"
            ))
        }
        // Tag 19: NoCollateralInputs
        19 => Some("NoCollateralInputs".to_string()),
        // Tag 20: IncorrectTotalCollateralField — [delta, declared]
        20 => {
            let delta = decoder.i64().ok().unwrap_or(0);
            let declared = decoder.u64().ok().unwrap_or(0);
            Some(format!(
                "IncorrectTotalCollateralField: delta {delta}, declared {declared} lovelace"
            ))
        }
        // Tag 0: UtxosFailure — wraps ConwayUtxosPredFailure
        //   ValidationTagMismatch(0) | CollectErrors(1)
        // We decode CollectErrors → BadTranslation → ConwayContextError tag 15
        // (`ReferenceInputsNotDisjointFromInputs`) explicitly; everything else
        // is summarised generically.
        0 => decode_conway_utxos_pred_failure(decoder),
        // Tag 22: BabbageNonDisjointRefInputs — set of overlapping TxIn
        22 => {
            let _ = decoder.skip();
            Some("BabbageNonDisjointRefInputs: reference inputs overlap regular inputs".to_string())
        }
        other => Some(format!("ConwayUtxoPredFailure(tag={other})")),
    }
}

/// Decode `ConwayUtxosPredFailure` = `[tag, ...]`:
///   tag 0 → `ValidationTagMismatch`
///   tag 1 → `CollectErrors NonEmpty(CollectError)`
///
/// `CollectError` = `[tag, payload]`:
///   tag 0 → `NoRedeemer`
///   tag 1 → `NoWitness`
///   tag 2 → `NoCostModel`
///   tag 3 → `BadTranslation ContextError`
///
/// For Conway, `ContextError` = `ConwayContextError = [tag, ...]` and tag 15
/// is `ReferenceInputsNotDisjointFromInputs (NonEmpty TxIn)` — introduced at
/// PV >= 11 by cardano-ledger PR #5011 to relocate the
/// `BabbageNonDisjointRefInputs` rule into PlutusV3 TxInfo translation.
fn decode_conway_utxos_pred_failure(decoder: &mut minicbor::Decoder<'_>) -> Option<String> {
    let _ = decoder.array().ok()?;
    let tag = decoder.u8().ok()?;
    match tag {
        // ValidationTagMismatch IsPhase2Valid TagMismatchDescription (#1053).
        //
        // `IsPhase2Valid` is a BARE bool (`encCBOR = encCBOR . isPhase2Valid`),
        // and `TagMismatchDescription` is `[0]` = PassedUnexpectedly or
        // `[1, NonEmpty FailureDescription]` = FailedUnexpectedly, where each
        // `FailureDescription` is `[1, text, bytes]` (Sum tag 1 — tag 0 belonged
        // to a removed `OnePhaseFailure`).
        //
        // The failure TEXT is the whole diagnostic value of this frame, so it is
        // surfaced rather than skipped.
        0 => {
            let declared_valid = decoder.bool().ok()?;
            let _ = decoder.array().ok()?;
            let descr = decoder.u8().ok()?;
            match descr {
                0 => Some(format!(
                    "ValidationTagMismatch: transaction declared is_valid = {declared_valid} \
                     but every script PASSED (PassedUnexpectedly)"
                )),
                1 => {
                    let n = decoder.array().ok().flatten().unwrap_or(0);
                    let mut msgs: Vec<String> = Vec::new();
                    for _ in 0..n {
                        // FailureDescription = [1, text, bytes]
                        if decoder.array().ok().is_none() {
                            break;
                        }
                        match decoder.u8() {
                            Ok(1) => {}
                            _ => {
                                let _ = decoder.skip();
                                continue;
                            }
                        }
                        let text = decoder.str().ok().map(str::to_string);
                        // The base64 `PlutusWithContext` blob: consumed, not
                        // rendered — it is diagnostic input for `plutus debug`,
                        // not a human-readable reason.
                        let _ = decoder.skip();
                        if let Some(t) = text {
                            msgs.push(t);
                        }
                    }
                    if msgs.is_empty() {
                        Some(format!(
                            "ValidationTagMismatch: transaction declared is_valid = \
                             {declared_valid} but scripts FAILED (FailedUnexpectedly)"
                        ))
                    } else {
                        Some(format!(
                            "ValidationTagMismatch: transaction declared is_valid = \
                             {declared_valid} but scripts FAILED: {}",
                            msgs.join("; ")
                        ))
                    }
                }
                other => Some(format!(
                    "ValidationTagMismatch: unknown TagMismatchDescription tag {other}"
                )),
            }
        }
        1 => {
            // CollectErrors NonEmpty(CollectError)
            let n = decoder.array().ok().flatten().unwrap_or(0);
            let mut parts: Vec<String> = Vec::new();
            for _ in 0..n {
                if let Some(s) = decode_collect_error(decoder) {
                    parts.push(s);
                } else {
                    let _ = decoder.skip();
                }
            }
            if parts.is_empty() {
                Some("CollectErrors: <unparsed>".to_string())
            } else {
                Some(format!("CollectErrors: [{}]", parts.join(", ")))
            }
        }
        other => Some(format!("ConwayUtxosPredFailure(tag={other})")),
    }
}

/// Decode `CollectError` and surface `BadTranslation` carrying
/// `ConwayContextError::ReferenceInputsNotDisjointFromInputs` (tag 15) with
/// the offending TxIn list.
fn decode_collect_error(decoder: &mut minicbor::Decoder<'_>) -> Option<String> {
    let _ = decoder.array().ok()?;
    let tag = decoder.u8().ok()?;
    match tag {
        0 => {
            let _ = decoder.skip();
            Some("NoRedeemer".to_string())
        }
        1 => {
            let _ = decoder.skip();
            Some("NoWitness".to_string())
        }
        2 => {
            let _ = decoder.skip();
            Some("NoCostModel".to_string())
        }
        3 => decode_conway_context_error(decoder),
        other => Some(format!("CollectError(tag={other})")),
    }
}

/// Decode `ConwayContextError` = `[tag, ...]`.
/// We surface tag 15 (`ReferenceInputsNotDisjointFromInputs`) explicitly;
/// everything else is summarised generically.
fn decode_conway_context_error(decoder: &mut minicbor::Decoder<'_>) -> Option<String> {
    let _ = decoder.array().ok()?;
    let tag = decoder.u8().ok()?;
    if tag == 15 {
        let n = decoder.array().ok().flatten().unwrap_or(0);
        let mut inputs: Vec<String> = Vec::new();
        for _ in 0..n {
            if let Some(s) = decode_txin(decoder) {
                inputs.push(s);
            } else {
                let _ = decoder.skip();
            }
        }
        Some(format!(
            "ReferenceInputsNotDisjointFromInputs: [{}]",
            inputs.join(", ")
        ))
    } else {
        let _ = decoder.skip();
        Some(format!("ConwayContextError(tag={tag})"))
    }
}

/// Decode a CBOR tag(258) set header and return the array length.
/// Consumes the tag and array header, leaving the decoder positioned at the first element.
fn decode_tagged_set_count(decoder: &mut minicbor::Decoder<'_>) -> Option<u64> {
    // Try to consume tag 258; if not present, just read the array directly
    let pos = decoder.position();
    if let Ok(tag) = decoder.tag() {
        if tag.as_u64() != 258 {
            decoder.set_position(pos);
        }
    } else {
        decoder.set_position(pos);
    }
    decoder.array().ok()?
}

/// Decode a single TxIn `[tx_hash_bytes, tx_index]` into a human-readable `"hex#index"` string.
fn decode_txin(decoder: &mut minicbor::Decoder<'_>) -> Option<String> {
    let _ = decoder.array().ok()?;
    let hash_bytes = decoder.bytes().ok()?;
    let index = decoder.u32().ok()?;
    let hex: String = hash_bytes.iter().map(|b| format!("{b:02x}")).collect();
    Some(format!("{hex}#{index}"))
}

#[cfg(test)]
mod tests {
    /// A node that accepts one connection, answers the handshake for `magic` and
    /// returns every LocalStateQuery message it got before the connection ended.
    async fn serve_until_closed(listener: tokio::net::UnixListener, magic: u64) -> Vec<Vec<u8>> {
        let (stream, _) = listener.accept().await.unwrap();
        let mut mux = crate::mux::Mux::new(UnixBearer::new(stream), false);
        let mut hs = mux.subscribe(0, crate::mux::Direction::ResponderDir, 65536);
        let mut sq = mux.subscribe(7, crate::mux::Direction::ResponderDir, 65536);
        let mux_task = tokio::spawn(mux.run());
        let version = crate::handshake::n2c::N2CVersionData::new(magic);
        let mut got = Vec::new();
        if crate::handshake::run_n2c_handshake_server(&mut hs, &version)
            .await
            .is_ok()
        {
            while let Ok(msg) = sq.recv().await {
                got.push(msg);
            }
        } else {
            // The refusal is queued: wait for the client to end the connection.
            while sq.recv().await.is_ok() {}
        }
        mux_task.abort();
        got
    }

    async fn ended(server: tokio::task::JoinHandle<Vec<Vec<u8>>>) -> Vec<Vec<u8>> {
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .expect("the server saw the connection end")
            .expect("the server task")
    }

    /// Dropping the client ends the connection, and what it sent just before is
    /// still delivered.
    #[tokio::test]
    async fn dropping_the_client_ends_the_connection() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("node.socket");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(serve_until_closed(listener, 2));
        let mut client = N2CClient::connect(&socket, 2).await.unwrap();
        client.release().await.unwrap();
        client.done().await.unwrap();
        drop(client);
        // `[5]` is MsgRelease, `[7]` MsgDone.
        assert_eq!(
            ended(server).await,
            vec![vec![0x81, 0x05], vec![0x81, 0x07]]
        );
    }

    /// A refused handshake leaves no connection behind.
    #[tokio::test]
    async fn a_refused_handshake_ends_the_connection() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("node.socket");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(serve_until_closed(listener, 2));
        assert!(N2CClient::connect(&socket, 1).await.is_err());
        assert!(ended(server).await.is_empty());
    }

    use super::*;

    #[test]
    fn a_wrong_era_refusal_names_both_eras() {
        let err = crate::TxValidationError::HardForkApplyTxErrWrongEra {
            tx_era_index: 1,
            tx_era_name: "Shelley".to_string(),
            ledger_era_index: 6,
            ledger_era_name: "Conway".to_string(),
        };
        let bytes = crate::protocol::local_tx_submission::encode::encode_apply_tx_err(&err, 6);
        assert_eq!(
            decode_reject_reason(&mut minicbor::Decoder::new(&bytes)).as_deref(),
            Some("the transaction is for the Shelley era, but the node is in the Conway era")
        );
    }

    /// A tx refused for its validity interval tells the user the bounds, not just the slot.
    #[test]
    fn a_validity_interval_refusal_shows_its_bounds() {
        use crate::protocol::local_tx_submission::encode::encode_apply_tx_err;
        use crate::TxValidationError;
        let text = |err: &TxValidationError| {
            let bytes = encode_apply_tx_err(err, 6);
            decode_reject_reason(&mut minicbor::Decoder::new(&bytes)).expect("decodes")
        };
        let shown = text(&TxValidationError::OutsideValidityInterval {
            invalid_before: Some(300),
            invalid_hereafter: Some(500),
            current_slot: 1000,
        });
        assert!(
            shown.contains("valid from slot 300, invalid from slot 500, current slot 1000"),
            "{shown}"
        );
        let open = text(&TxValidationError::OutsideValidityInterval {
            invalid_before: Some(500),
            invalid_hereafter: None,
            current_slot: 100,
        });
        assert!(
            open.contains("valid from slot 500, invalid from slot none, current slot 100"),
            "{open}"
        );
    }

    /// #1070: `dugite-cli query ledger-state` sent Shelley tag 4
    /// (`GetProposedPParamsUpdates`) and so returned `82 04 81 a0` — four
    /// bytes of the wrong record — from dugite's node and cardano-node alike.
    ///
    /// The two tags are pinned here as raw bytes because the defect was a call
    /// site choosing the wrong one: nothing about the *reply* is malformed, so
    /// only an assertion on what goes out on the wire can see it. Tag 4 is
    /// kept alongside deliberately — asserting 12 alone would still pass if
    /// the two constants were swapped.
    #[test]
    fn shelley_query_tags_are_pinned_to_their_wire_bytes() {
        // MsgQuery [3, [0, [0, [6, [tag]]]]]
        //   82 03  82 00  82 00  82 06  81 <tag>
        assert_eq!(
            encode_shelley_query(6, SHELLEY_TAG_DEBUG_NEW_EPOCH_STATE).unwrap(),
            vec![0x82, 0x03, 0x82, 0x00, 0x82, 0x00, 0x82, 0x06, 0x81, 0x0c],
            "DebugNewEpochState must go out as tag 12 — this is the query that \
             carries NewEpochState"
        );
        assert_eq!(
            encode_shelley_query(6, SHELLEY_TAG_PROPOSED_PPARAMS_UPDATES).unwrap(),
            vec![0x82, 0x03, 0x82, 0x00, 0x82, 0x00, 0x82, 0x06, 0x81, 0x04],
            "GetProposedPParamsUpdates must go out as tag 4"
        );
        assert_ne!(
            SHELLEY_TAG_DEBUG_NEW_EPOCH_STATE, SHELLEY_TAG_PROPOSED_PPARAMS_UPDATES,
            "the two tags #1070 confused must stay distinct"
        );
    }

    /// `ConwayWithdrawalsMissingAccounts` carries a `Withdrawals` map, which
    /// `encodeMap` writes indefinite above 23 entries.
    #[test]
    fn reject_reason_reads_withdrawal_maps_at_every_size() {
        for n in [1usize, 23, 24, 100] {
            // [ [ era, [ [8, Map account coin] ] ] ] as `decode_reject_reason` reads it
            let mut cbor = vec![0x81, 0x82, 0x06, 0x81, 0x82, 0x08];
            if n <= 23 {
                cbor.push(0xa0 | n as u8);
            } else {
                cbor.push(0xbf);
            }
            for i in 0..n {
                cbor.extend([0x58, 0x1d, 0xe0]);
                cbor.extend([i as u8; 28]);
                cbor.push(0x01);
            }
            if n > 23 {
                cbor.push(0xff);
            }
            let mut dec = minicbor::Decoder::new(&cbor);
            let text = decode_reject_reason(&mut dec).expect("decodes");
            assert_eq!(text.matches("=>1").count(), n, "{n} withdrawals: {text}");
        }
    }

    /// #1484: the era in a `QueryIfCurrent` is a parameter, not a constant. cardano-cli
    /// asks `GetCurrentEra` and names that era; naming Conway (6) against a Dijkstra (7)
    /// node is an era mismatch.
    #[test]
    fn query_if_current_names_the_era_it_is_given() {
        // MsgQuery [3, [0, [0, [era, [tag]]]]]
        //   82 03  82 00  82 00  82 <era>  81 <tag>
        for era in [1u8, 5, 6, 7] {
            assert_eq!(
                encode_shelley_query(era, 1).unwrap(),
                vec![0x82, 0x03, 0x82, 0x00, 0x82, 0x00, 0x82, era, 0x81, 0x01],
                "era {era}"
            );
        }
    }

    /// `Left (MismatchEraInfo ..)` is `array(2) [[query era, name], [ledger era, name]]`
    /// (`encodeEitherMismatch`), the success branch `array(1)`.
    #[test]
    fn an_era_mismatch_reply_is_an_error_and_a_success_is_not() {
        let mut mismatch = vec![0x82, 0x04, 0x82];
        mismatch.extend([0x82, 0x06, 0x66]);
        mismatch.extend(b"Conway");
        mismatch.extend([0x82, 0x07, 0x68]);
        mismatch.extend(b"Dijkstra");
        let err = era_mismatch_error(&mismatch).expect("a mismatch is an error");
        let text = err.to_string();
        assert!(
            text.contains("era 6 (Conway)") && text.contains("era 7 (Dijkstra)"),
            "{text}"
        );

        // `[4, [result]]` for a result that is itself an array(2): not a mismatch.
        assert!(era_mismatch_error(&[0x82, 0x04, 0x81, 0x82, 0x01, 0x02]).is_none());
        // An unwrapped `[4, [slot, hash]]` (QueryHardFork / chain point): not a mismatch.
        assert!(era_mismatch_error(&[0x82, 0x04, 0x82, 0x01, 0x02]).is_none());
        // `[4, 6]` (GetCurrentEra): not a mismatch.
        assert!(era_mismatch_error(&[0x82, 0x04, 0x06]).is_none());
    }

    /// #873: a declared CBOR length must be clamped to the bytes actually
    /// available, so a tiny crafted header cannot drive a billions-iteration
    /// loop. `bounded_cbor_len` clamps to `total_len - position`.
    #[test]
    fn bounded_cbor_len_clamps_to_remaining_input() {
        // A ~9-byte header declaring u64::MAX with only 3 bytes of body left.
        let payload = [0x00u8; 12];
        let mut dec = minicbor::Decoder::new(&payload);
        // Advance the decoder position to simulate 9 header bytes consumed.
        dec.set_position(9);
        let clamped = bounded_cbor_len(u64::MAX, payload.len(), &dec);
        assert_eq!(
            clamped, 3,
            "must clamp to remaining bytes, not the wire value"
        );

        // A small honest length passes through unchanged.
        let mut dec2 = minicbor::Decoder::new(&payload);
        dec2.set_position(2);
        assert_eq!(bounded_cbor_len(4, payload.len(), &dec2), 4);

        // Position at or past the end clamps to zero (no underflow).
        let mut dec3 = minicbor::Decoder::new(&payload);
        dec3.set_position(payload.len());
        assert_eq!(bounded_cbor_len(1000, payload.len(), &dec3), 0);
    }

    /// #873: a malicious `GetCurrentPParams` reply whose top-level array header
    /// declares a length far larger than the payload must not hang/OOM — the
    /// parser returns bounded output quickly.
    #[test]
    fn parse_protocol_params_rejects_oversized_array_header() {
        // MsgResult [4, <hfc [era, payload]>] where payload is an array header
        // 0x9b declaring 0xFFFFFFFFFFFFFFFF elements but with no elements.
        // strip_msg_result expects [4, inner]; strip_hfc_wrapper expects [era, x].
        let mut buf = Vec::new();
        // outer: array(2) [4, inner]
        buf.extend_from_slice(&[0x82, 0x04]);
        // inner hfc: array(2) [6 (era), payload]
        buf.extend_from_slice(&[0x82, 0x06]);
        // payload: array header 0x9b + u64::MAX, then EOF (no elements).
        buf.push(0x9b);
        buf.extend_from_slice(&u64::MAX.to_be_bytes());
        // Must return promptly (bounded loop), not hang. Result content is
        // best-effort; we only assert it terminates without panic.
        let _ = parse_protocol_params_cbor(&buf);
    }

    #[test]
    fn test_format_rational_decimal_basic() {
        assert_eq!(format_rational_decimal(3, 10), "0.3");
        assert_eq!(format_rational_decimal(3, 1000), "0.003");
        assert_eq!(format_rational_decimal(1, 20), "0.05");
        assert_eq!(format_rational_decimal(2, 10), "0.2");
    }

    /// Phase 4.3 (#462) parity: a synthetic `GetCurrentPParams` MsgResult
    /// CBOR payload whose PParams array starts with a single `uint`
    /// (`txFeePerByte` = 44) must render in JSON under the modern Haskell
    /// PParam name `txFeePerByte` — NOT the legacy `minFeeA`. The Dijkstra
    /// rename and `CoinPerByte` typing are upstream-deserialization-only;
    /// over the wire and in JSON the byte shape is unchanged.
    #[test]
    fn protocol_params_renders_tx_fee_per_byte_phase_4_3() {
        // Build minimal MsgResult: [4, [pparams_array_of_1]]
        //   0x82          array(2) — outer MsgResult [tag, payload]
        //   0x04          u8(4)    — MsgResult tag
        //   0x81          array(1) — HFC success wrapper
        //   0x81          array(1) — pparams positional array (len 1)
        //   0x18 0x2c     u8(44)   — txFeePerByte = 44
        let payload = vec![0x82, 0x04, 0x81, 0x81, 0x18, 0x2c];

        let json = parse_protocol_params_cbor(&payload).expect("parse should succeed");
        assert!(
            json.contains("\"txFeePerByte\": 44"),
            "expected modern Haskell PParam name `txFeePerByte` (Phase 4.3); \
             rendered output was: {json}"
        );
        assert!(
            !json.contains("\"minFeeA\""),
            "rendered JSON must NOT use the legacy `minFeeA` key — Dijkstra `txFeePerByte` \
             is the canonical N2C name; cardano-cli 10.x outputs `txFeePerByte`. \
             Rendered: {json}"
        );
    }

    /// A real cost model (166+ params) is always ABOVE the threshold-23 CBOR
    /// framing rule (#938's class), so cardano-node always encodes
    /// `costModels` (field 15) as an INDEFINITE-length map of INDEFINITE-
    /// length arrays — never the definite form. This must decode correctly
    /// AND leave the cursor positioned exactly where the next field
    /// (`executionUnitPrices`, field 16) begins, or every field after
    /// `costModels` reads garbage. Proven RED against the pre-fix code: the
    /// old `if let Ok(Some(map_len)) = decoder.map()` / `if let Ok(Some(cost_len))
    /// = decoder.array()` silently fell through to their `else` arms on this
    /// exact indefinite-length input, leaving `costModels` empty and
    /// desyncing `executionUnitPrices` to garbage — reproducing the bug found
    /// live against real preprod protocol-parameters data.
    #[test]
    fn protocol_params_decodes_indefinite_length_cost_models_without_desync() {
        // pparams array(17): fields 0-8 (u64, zeroed), 9-11 (tagged
        // rationals, zeroed), 12 (protocolVersion major=11 minor=0), 13-14
        // (u64, zeroed), 15 (costModels, INDEFINITE map of INDEFINITE
        // arrays — the real-world shape), 16 (executionUnitPrices, with
        // DISTINCTIVE non-zero values so the assertion can only pass if the
        // decoder actually reached this field correctly rather than by
        // accident).
        let mut pparams: Vec<u8> = vec![0x91]; // array(17)
        pparams.extend([0x00; 9]); // fields 0-8: plain u64 zero
        for _ in 0..3 {
            // fields 9-11: tag(30) + array(2)[0, 1]
            pparams.extend([0xd8, 0x1e, 0x82, 0x00, 0x01]);
        }
        pparams.extend([0x82, 0x0b, 0x00]); // field 12: protocolVersion [11, 0]
        pparams.extend([0x00, 0x00]); // fields 13-14: minPoolCost, utxoCostPerByte
                                      // field 15: costModels — indefinite map, one language (PlutusV1=0),
                                      // indefinite inner array [1, 2, 3].
        pparams.extend([0xbf, 0x00, 0x9f, 0x01, 0x02, 0x03, 0xff, 0xff]);
        // field 16: executionUnitPrices — priceMemory = 7/1, priceSteps = 11/1.
        pparams.extend([
            0x82, 0xd8, 0x1e, 0x82, 0x07, 0x01, 0xd8, 0x1e, 0x82, 0x0b, 0x01,
        ]);

        // MsgResult wrapper: [4, [<pparams>]] (matches the existing minimal
        // fixture's shape in `protocol_params_renders_tx_fee_per_byte_phase_4_3`).
        let mut payload = vec![0x82, 0x04, 0x81];
        payload.extend(pparams);

        let json = parse_protocol_params_cbor(&payload).expect("parse should succeed");
        assert!(
            json.contains("\"PlutusV1\": [1, 2, 3]"),
            "indefinite-length costModels must decode its actual values, not an \
             empty fallback. Rendered: {json}"
        );
        assert!(
            json.contains("\"priceMemory\": 7.0") && json.contains("\"priceSteps\": 11.0"),
            "executionUnitPrices (field 16) must decode correctly AFTER an \
             indefinite-length costModels — a cursor desync would make these \
             read as 0.0 (the `unwrap_or` defaults) instead. Rendered: {json}"
        );
    }

    #[test]
    fn test_format_rational_decimal_integers() {
        assert_eq!(format_rational_decimal(15, 1), "15.0");
        assert_eq!(format_rational_decimal(0, 1), "0.0");
    }

    #[test]
    fn test_format_rational_decimal_execution_unit_prices() {
        assert_eq!(format_rational_decimal(577, 10000), "0.0577");
        assert_eq!(format_rational_decimal(721, 10_000_000), "0.0000721");
    }

    #[test]
    fn test_format_rational_decimal_voting_thresholds() {
        assert_eq!(format_rational_decimal(51, 100), "0.51");
        assert_eq!(format_rational_decimal(67, 100), "0.67");
        assert_eq!(format_rational_decimal(60, 100), "0.6");
        assert_eq!(format_rational_decimal(75, 100), "0.75");
    }

    /// GetLedgerTip bare-Point golden vector (issue #407).
    ///
    /// Captured from cardano-node 10.6.2, 43-byte payload:
    /// ```text
    /// 82 04 81 82 1a 06884258 5820
    ///   344bc3f7b7b3686a181a3c73e4a4050122b888e1b596f2c3a398a6a7fc2c9602
    /// ```
    /// i.e. `[4, [[slot=109576792, hash]]]`.
    ///
    /// Prior to #407, `parse_tip_result` over-read the payload trying to decode
    /// a legacy `Tip` shape `[[slot, hash], block_no]` and returned an error or
    /// wrong data. The fix dispatches by query opcode: `GetLedgerTip` is parsed
    /// specifically as a bare Point with `block_no = None`.
    #[test]
    fn test_parse_ledger_tip_bare_point_golden() {
        let hash_hex = "344bc3f7b7b3686a181a3c73e4a4050122b888e1b596f2c3a398a6a7fc2c9602";
        let expected_hash: Vec<u8> = (0..32)
            .map(|i| u8::from_str_radix(&hash_hex[i * 2..i * 2 + 2], 16).unwrap())
            .collect();

        // Build the captured 43-byte payload byte-for-byte.
        let mut payload = vec![0x82, 0x04, 0x81, 0x82, 0x1a];
        payload.extend_from_slice(&109_576_792u32.to_be_bytes());
        payload.push(0x58);
        payload.push(0x20);
        payload.extend_from_slice(&expected_hash);
        assert_eq!(payload.len(), 43);

        let result = parse_ledger_tip_result(&payload).unwrap();
        assert_eq!(result.slot, 109_576_792);
        assert_eq!(result.hash, expected_hash);
        assert_eq!(
            result.block_no, None,
            "GetLedgerTip does not carry block_no (use GetChainBlockNo)"
        );
    }

    #[test]
    fn test_parse_ledger_tip_synthesised() {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u32(4).unwrap(); // MsgResult tag
        enc.array(1).unwrap(); // HFC success wrapper
        enc.array(2).unwrap(); // bare Point: [slot, hash]
        enc.u64(12345).unwrap();
        enc.bytes(&[0xab; 32]).unwrap();

        let result = parse_ledger_tip_result(&buf).unwrap();
        assert_eq!(result.slot, 12345);
        assert_eq!(result.hash, vec![0xab; 32]);
        assert_eq!(result.block_no, None);
    }

    /// `GetChainPoint` (top-level outer tag 3) is a Point without an HFC wrapper.
    #[test]
    fn test_parse_chain_point_specific() {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u32(4).unwrap(); // MsgResult tag
        enc.array(2).unwrap(); // bare Point: [slot, hash]
        enc.u64(999).unwrap();
        enc.bytes(&[0xcd; 32]).unwrap();

        let (slot, hash) = parse_chain_point_result(&buf).unwrap().unwrap();
        assert_eq!(slot, 999);
        assert_eq!(hash, vec![0xcd; 32]);
    }

    #[test]
    fn test_parse_chain_point_origin() {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u32(4).unwrap(); // MsgResult tag
        enc.array(0).unwrap(); // Point::Origin = []

        assert_eq!(parse_chain_point_result(&buf).unwrap(), None);
    }

    #[test]
    fn test_parse_epoch_result() {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u32(4).unwrap(); // MsgResult tag
        enc.array(1).unwrap(); // HFC success wrapper: array(1)[result]
        enc.u64(42).unwrap();

        let result = parse_epoch_result(&buf).unwrap();
        assert_eq!(result, 42);
    }

    #[test]
    fn test_utctime_to_iso8601() {
        let s = utctime_to_iso8601(2022, 298, 0);
        assert_eq!(s, "2022-10-25T00:00:00Z");
    }

    // ─── GetStakeSnapshots (tag 20) query encoding (issue #406) ──────────

    /// Single-pool `GetStakeSnapshots` query must encode as
    /// `[20, [tag(258) [<28-byte hash>]]]` exactly: `Just s` is `array(1) s`.
    ///
    /// Byte layout for a single-pool set containing 0xAA repeated 28 times:
    /// - `82`                  — array(2)
    /// - `14`                  — unsigned 20 (shelley tag)
    /// - `81`                  — array(1), `Just`
    /// - `d9 01 02`            — tag(258)
    /// - `81`                  — array(1)
    /// - `58 1c aa..aa` (x28)  — byte string, length 28
    #[test]
    fn test_encode_get_stake_snapshots_single_pool() {
        let pool = vec![0xAAu8; 28];
        let bytes = encode_get_stake_snapshots_query(&[pool]).unwrap();

        let mut expected: Vec<u8> = Vec::new();
        expected.push(0x82); // array(2)
        expected.push(0x14); // 20
        expected.push(0x81); // Just
        expected.extend_from_slice(&[0xd9, 0x01, 0x02]); // tag(258)
        expected.push(0x81); // array(1)
        expected.extend_from_slice(&[0x58, 0x1c]); // bstr(28)
        expected.extend_from_slice(&[0xAA; 28]);

        assert_eq!(
            hex::encode(&bytes),
            hex::encode(&expected),
            "single-pool GetStakeSnapshots wire mismatch"
        );
    }

    /// `GetStakeSnapshots` for all pools is `Nothing`: `[20, []]`.
    #[test]
    fn test_encode_get_stake_snapshots_all_pools_is_nothing() {
        let bytes = encode_get_stake_snapshots_query(&[]).unwrap();

        let expected: Vec<u8> = vec![0x82, 0x14, 0x80];
        assert_eq!(
            hex::encode(&bytes),
            hex::encode(&expected),
            "GetStakeSnapshots for all pools must be Nothing"
        );
    }

    /// A `Set` is written in ascending order without repeats, whatever order the ids come in:
    /// `decodeSetSkel` refuses anything else. cardano-cli writes these bytes for the same ids.
    #[test]
    fn test_encode_get_stake_snapshots_two_pools() {
        let pool_a = vec![0x11u8; 28];
        let pool_b = vec![0x22u8; 28];
        let bytes =
            encode_get_stake_snapshots_query(&[pool_b.clone(), pool_a.clone(), pool_b.clone()])
                .unwrap();

        // Decode back and verify structure.
        let mut dec = minicbor::Decoder::new(&bytes);
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u32().unwrap(), 20);
        assert_eq!(dec.array().unwrap(), Some(1));
        assert_eq!(dec.tag().unwrap().as_u64(), 258);
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.bytes().unwrap(), pool_a.as_slice());
        assert_eq!(dec.bytes().unwrap(), pool_b.as_slice());
    }
}
