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

/// How much a mini-protocol takes of what the node sends: `maximumMiniProtocolLimits`
/// (cardano-diffusion 1.4.1.0 `Cardano/Network/NodeToClient.hs` L193-200), as cardano-cli has.
///
/// The replies to state queries grow with the ledger, so no smaller limit stays right: mainnet's
/// `NewEpochState` outgrew 16 MiB. The node is the user's own, and only a reply that is that
/// long takes that much memory.
const MAX_REPLY_BYTES: usize = 0xffff_ffff;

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
        let state_query_channel = mux.subscribe(7, Direction::InitiatorDir, MAX_REPLY_BYTES);
        let tx_submission_channel = mux.subscribe(6, Direction::InitiatorDir, MAX_REPLY_BYTES);
        let tx_monitor_channel = mux.subscribe(9, Direction::InitiatorDir, MAX_REPLY_BYTES);
        let chain_sync_channel = mux.subscribe(5, Direction::InitiatorDir, MAX_REPLY_BYTES);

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
    ///
    /// The turn is ours after every message of the node, so more bytes than the
    /// message are an error, as in cardano-cli 11.7.0.0 (`UnexpectedIngress`).
    pub async fn recv_query(&mut self) -> Result<Vec<u8>, NetworkError> {
        let message = self
            .state_query_channel
            .recv()
            .await
            .map_err(NetworkError::Mux)?;
        if self.state_query_channel.has_unread() {
            return Err(protocol_err(
                "LocalStateQuery: the node sent more than its reply".into(),
            ));
        }
        Ok(message)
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
        self.acquire_tip(8).await // MsgAcquire VolatileTip
    }

    /// Acquire the ledger state at the last block that the node cannot roll back.
    pub async fn acquire_immutable_tip(&mut self) -> Result<(), NetworkError> {
        self.acquire_tip(10).await // MsgAcquire ImmutableTip
    }

    async fn acquire_tip(&mut self, message: u32) -> Result<(), NetworkError> {
        // `[tag]`: neither target has a payload.
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(1).map_err(cbor_err)?;
        enc.u32(message).map_err(cbor_err)?;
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
        parse_block_no_result(&result)
    }

    /// Query protocol parameters (`GetCurrentPParams` -- Shelley query tag 3).
    ///
    /// Returns the JSON that cardano-cli 11.7 prints. A reply that does not decode is an error.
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
        // A set is written in its order, each member once.
        let inputs: std::collections::BTreeSet<_> = inputs.iter().collect();
        // Inner: array(2)[15, tag(258) Set<TxIn>]
        let mut inner = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut inner);
        enc.array(2).map_err(cbor_err)?;
        enc.u32(15).map_err(cbor_err)?; // GetUTxOByTxIn
                                        // tag(258) Set<TxIn> where TxIn = [tx_hash, output_index]
        if self.sets_have_a_tag().await? {
            enc.tag(minicbor::data::Tag::new(258)).map_err(cbor_err)?;
        }
        enc.array(inputs.len() as u64).map_err(cbor_err)?;
        for (tx_hash, index) in inputs {
            enc.array(2).map_err(cbor_err)?;
            enc.bytes(tx_hash).map_err(cbor_err)?;
            enc.u32(*index).map_err(cbor_err)?;
        }
        self.block_query(&inner).await
    }

    /// Query the UTxOs at some addresses (`GetUTxOByAddress` -- Shelley query tag 6).
    ///
    /// `addresses` are raw address bytes (e.g. decoded from bech32).
    /// Returns raw MsgResult CBOR payload.
    pub async fn query_utxo_by_addresses(
        &mut self,
        addresses: &std::collections::BTreeSet<Vec<u8>>,
    ) -> Result<Vec<u8>, NetworkError> {
        // Inner: array(2)[6, tag(258) [address, ...]]: the argument is a `Set Addr`.
        let mut inner = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut inner);
        enc.array(2).map_err(cbor_err)?;
        enc.u32(6).map_err(cbor_err)?; // GetUTxOByAddress
        if self.sets_have_a_tag().await? {
            enc.tag(minicbor::data::Tag::new(258)).map_err(cbor_err)?;
        }
        enc.array(addresses.len() as u64).map_err(cbor_err)?;
        for address in addresses {
            enc.bytes(address).map_err(cbor_err)?;
        }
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
    /// `(2, 25)`: the argument is a `Set (Credential DRepRole)`, here `(0 key | 1 script, hash)`;
    /// an empty set means every DRep (`queryDRepState nes creds | null creds = <every DRep>`).
    pub async fn query_drep_state(
        &mut self,
        dreps: &[(u8, Vec<u8>)],
    ) -> Result<Vec<u8>, NetworkError> {
        let mut inner = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut inner);
        enc.array(2).map_err(cbor_err)?;
        enc.u32(25).map_err(cbor_err)?; // GetDRepState
        enc.tag(minicbor::data::Tag::new(258)).map_err(cbor_err)?;
        enc.array(dreps.len() as u64).map_err(cbor_err)?;
        for (kind, hash) in dreps {
            enc.array(2).map_err(cbor_err)?;
            enc.u8(*kind).map_err(cbor_err)?;
            enc.bytes(hash).map_err(cbor_err)?;
        }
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
        self.query_committee_members(&[], &[], &[]).await
    }

    /// [`query_committee_state`](Self::query_committee_state) of the members with one of the cold
    /// credentials, hot credentials and statuses; an empty set selects every member. A credential
    /// is `(whether it is a script, hash)`, a status 0 (active), 1 (expired) or 2 (unrecognized).
    pub async fn query_committee_members(
        &mut self,
        cold: &[(bool, [u8; 28])],
        hot: &[(bool, [u8; 28])],
        statuses: &[u8],
    ) -> Result<Vec<u8>, NetworkError> {
        let statuses: std::collections::BTreeSet<_> = statuses.iter().collect();
        let mut inner = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut inner);
        enc.array(4).map_err(cbor_err)?;
        enc.u32(27).map_err(cbor_err)?; // GetCommitteeMembersState
        encode_credentials(&mut enc, cold, true)?;
        encode_credentials(&mut enc, hot, true)?;
        enc.tag(minicbor::data::Tag::new(258)).map_err(cbor_err)?;
        enc.array(statuses.len() as u64).map_err(cbor_err)?;
        for status in statuses {
            enc.u8(*status).map_err(cbor_err)?;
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
        // Read with `fromEraCBOR @era`; tags 22 and 28 have the tag 258 in every era they exist in.
        let tagged = self.sets_have_a_tag().await?;
        let inner = encode_stake_credential_query(10, &[(is_script, *credential_hash)], tagged)?;
        self.block_query(&inner).await
    }

    /// Query the registration deposit of one stake credential (`GetStakeDelegDeposits`, tag 22).
    pub async fn query_stake_deleg_deposits(
        &mut self,
        is_script: bool,
        credential_hash: &[u8; 28],
    ) -> Result<Vec<u8>, NetworkError> {
        let inner = encode_stake_credential_query(22, &[(is_script, *credential_hash)], true)?;
        self.block_query(&inner).await
    }

    /// Query the DReps some stake credentials delegate to (`GetFilteredVoteDelegatees`, tag 28).
    /// A credential is `(whether it is a script, hash)`.
    pub async fn query_filtered_vote_delegatees(
        &mut self,
        credentials: &[(bool, [u8; 28])],
    ) -> Result<Vec<u8>, NetworkError> {
        let inner = encode_stake_credential_query(28, credentials, true)?;
        self.block_query(&inner).await
    }

    /// Query all governance proposals (`GetProposals`, tag 31, with the empty set of ids).
    pub async fn query_proposals(&mut self) -> Result<Vec<u8>, NetworkError> {
        self.query_proposals_by_id(None).await
    }

    /// Query one governance proposal, or all of them (`GetProposals`, tag 31).
    pub async fn query_proposals_by_id(
        &mut self,
        action: Option<(&[u8; 32], u16)>,
    ) -> Result<Vec<u8>, NetworkError> {
        let mut inner = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut inner);
        enc.array(2).map_err(cbor_err)?;
        enc.u32(31).map_err(cbor_err)?;
        enc.tag(minicbor::data::Tag::new(258)).map_err(cbor_err)?;
        enc.array(u64::from(action.is_some())).map_err(cbor_err)?;
        if let Some((tx_id, index)) = action {
            enc.array(2).map_err(cbor_err)?;
            enc.bytes(tx_id).map_err(cbor_err)?;
            enc.u16(index).map_err(cbor_err)?;
        }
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
    /// Returns the raw MsgResult CBOR payload: `CompactGenesis`, `array(15)`, and `array(16)` from
    /// NodeToClientV_24 on, with the `extraConfig`.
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

    /// Query the state of stake pools (`GetStakePoolState` -- Shelley query tag 40).
    ///
    /// `pool_ids` as for [`query_pool_state`](Self::query_pool_state). The delegators of a pool
    /// are in the reply only `with_delegators`. Nodes answer from version 12.0 on, which is what
    /// NodeToClientV_24 says. Returns raw MsgResult CBOR payload: a map from the pool to an
    /// `array(14)`.
    pub async fn query_stake_pool_state(
        &mut self,
        pool_ids: Option<&[Vec<u8>]>,
        with_delegators: bool,
    ) -> Result<Vec<u8>, NetworkError> {
        let mut inner = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut inner);
        enc.array(3).map_err(cbor_err)?;
        enc.u32(40).map_err(cbor_err)?; // GetStakePoolState
        encode_maybe_pool_set(&mut enc, pool_ids)?;
        enc.bool(with_delegators).map_err(cbor_err)?;
        self.block_query(&inner).await
    }

    /// Query the Leios committees (`GetLeiosCommittee` -- Shelley query tag 41), for which the same
    /// holds. Returns raw MsgResult CBOR payload: `array(2)[current, Maybe future]`.
    pub async fn query_leios_committee(&mut self) -> Result<Vec<u8>, NetworkError> {
        self.send_shelley_query(41).await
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
    /// the payload is then the `PParams` that `GetCurrentPParams` (tag 3) carries.
    pub async fn query_future_pparams(&mut self) -> Result<Option<String>, NetworkError> {
        let raw = self.send_shelley_query(33).await?;
        parse_future_pparams_result(&raw)
    }

    /// Query the ledger peer snapshot (`GetLedgerPeerSnapshot` -- Shelley
    /// query tag 34).
    ///
    /// `big_only` selects cardano-cli's `--all-ledger-peers` behaviour when it is
    /// `None` or `Some(false)` (peerKind 0 = All); `Some(true)` requests only the
    /// "big" pools cumulatively holding 90% of stake (peerKind 1).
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
    /// (`QueryStakePoolDefaultVote` -- Shelley query tag 35).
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

    /// Check if a transaction is in the mempool: `[7, [era, id]]`, a `OneEraGenTxId` of the
    /// node's current era. cardano-node cannot read an id without its era.
    pub async fn monitor_has_tx(&mut self, tx_hash: &[u8; 32]) -> Result<bool, NetworkError> {
        let era = self.current_era_of_any_state().await?;
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).map_err(cbor_err)?;
        enc.u32(7).map_err(cbor_err)?;
        enc.array(2).map_err(cbor_err)?;
        enc.u8(era).map_err(cbor_err)?;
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
        dec.bool()
            .map_err(|e| protocol_err_for("LocalTxMonitor", format!("bad monitor has_tx: {e}")))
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
                    // `<GenTx>` = `[era index, tag(24) bytes]`, as in `MsgSubmitTx`.
                    let bad = |e: minicbor::decode::Error| {
                        protocol_err_for("LocalTxMonitor", format!("bad GenTx: {e}"))
                    };
                    dec.array().map_err(bad)?;
                    let era = dec.u16().map_err(bad)?;
                    dec.tag().map_err(bad)?;
                    let tx_cbor = dec.bytes().map_err(bad)?.to_vec();
                    // The id is the hash of the body's own bytes, which the decoder computes.
                    let tx_hash = dugite_serialization::decode_transaction(era, &tx_cbor)
                        .map_err(|e| {
                            protocol_err_for("LocalTxMonitor", format!("bad transaction: {e}"))
                        })?
                        .hash
                        .as_bytes()
                        .to_vec();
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
        let era = self.current_era_of_any_state().await?;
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

    /// The era the block queries of this connection were asked and answered in. `None` before the
    /// first one.
    pub fn answered_era(&self) -> Option<u8> {
        self.block_query_era
    }

    /// Whether a `Set` in a query has the tag 258. Before Conway (protocol version 9) the ledger's
    /// decoder refuses it.
    async fn sets_have_a_tag(&mut self) -> Result<bool, NetworkError> {
        Ok(self.current_block_query_era().await? >= 6)
    }

    /// The node's current era for the other protocols. `GetCurrentEra` is a LocalStateQuery query,
    /// so it needs an acquired state: a connection that has none acquires one just for it.
    async fn current_era_of_any_state(&mut self) -> Result<u8, NetworkError> {
        if self.acquired || self.block_query_era.is_some() {
            return self.current_block_query_era().await;
        }
        self.acquire().await?;
        let era = self.current_block_query_era().await;
        self.release().await.ok();
        era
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
/// Gone from `decodeShelleyQuery`, so the client no longer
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

/// `[tag, Set (Credential Staking)]`.
fn encode_stake_credential_query(
    tag: u32,
    credentials: &[(bool, [u8; 28])],
    tagged: bool,
) -> Result<Vec<u8>, NetworkError> {
    let mut inner = Vec::new();
    let mut enc = minicbor::Encoder::new(&mut inner);
    enc.array(2).map_err(cbor_err)?;
    enc.u32(tag).map_err(cbor_err)?;
    encode_credentials(&mut enc, credentials, tagged)?;
    Ok(inner)
}

/// A `Set` of credentials, each `[0, key hash]` or `[1, script hash]`. In the order of the
/// ledger's `Credential`, scripts are first. `tagged`: with the tag 258.
fn encode_credentials(
    enc: &mut minicbor::Encoder<&mut Vec<u8>>,
    credentials: &[(bool, [u8; 28])],
    tagged: bool,
) -> Result<(), NetworkError> {
    let credentials: std::collections::BTreeSet<_> = credentials
        .iter()
        .map(|(is_script, hash)| (!is_script, hash))
        .collect();
    if tagged {
        enc.tag(minicbor::data::Tag::new(258)).map_err(cbor_err)?;
    }
    enc.array(credentials.len() as u64).map_err(cbor_err)?;
    for (is_key, hash) in credentials {
        enc.array(2).map_err(cbor_err)?;
        enc.u8(u8::from(!is_key)).map_err(cbor_err)?;
        enc.bytes(hash).map_err(cbor_err)?;
    }
    Ok(())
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
    match (decoder.array(), decoder.u32()) {
        (Ok(Some(2)), Ok(4)) => Ok(()),
        (len, tag) => Err(protocol_err(format!(
            "expected MsgResult [4, result], got {tag:?} in an array of {len:?}"
        ))),
    }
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
/// i.e. `MsgResult [4, [[slot, hash]]]`, and `[4, [[]]]` at the origin, which is slot 0 and an
/// empty hash here, as for [`N2CClient::query_chain_point`]:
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

    let (slot, hash) = parse_point(&mut dec)?.unwrap_or((0, Vec::new()));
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

    parse_point(&mut dec)
}

/// A `Point`: `[slot, hash]`, or `[]` for the origin, `None`.
fn parse_point(dec: &mut minicbor::Decoder<'_>) -> Result<Option<(u64, Vec<u8>)>, NetworkError> {
    let point_len = dec
        .array()
        .map_err(|e| protocol_err(format!("bad point array: {e}")))?;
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
            "Point must be array(0|2), got {other:?}"
        ))),
    }
}

/// Parse a `GetChainBlockNo` MsgResult: `WithOrigin BlockNo`, `[0]` for the origin, which is
/// block 0 here, or `[1, block number]`.
fn parse_block_no_result(payload: &[u8]) -> Result<u64, NetworkError> {
    let bad = |e: minicbor::decode::Error| protocol_err(format!("bad block number: {e}"));
    let mut dec = minicbor::Decoder::new(payload);
    strip_msg_result(&mut dec)?;
    match (dec.array().map_err(bad)?, dec.u8().map_err(bad)?) {
        (Some(1), 0) => Ok(0),
        (Some(2), 1) => dec.u64().map_err(bad),
        other => Err(protocol_err(format!("not a block number: {other:?}"))),
    }
}

/// Parse a `GetFuturePParams` MsgResult: `Maybe PParams`, an array of none or one.
fn parse_future_pparams_result(payload: &[u8]) -> Result<Option<String>, NetworkError> {
    let bad = |e: minicbor::decode::Error| protocol_err(format!("bad future parameters: {e}"));
    let mut dec = minicbor::Decoder::new(payload);
    strip_msg_result(&mut dec)?;
    strip_hfc_wrapper(&mut dec)?;
    match dec.array().map_err(bad)? {
        Some(0) => Ok(None),
        Some(1) => crate::pparams_json::last_pparams_json(&mut dec)
            .map(Some)
            .map_err(bad),
        other => Err(protocol_err(format!(
            "bad future parameters: a Maybe of {other:?}"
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

/// The parameters of a `GetCurrentPParams` MsgResult as the JSON cardano-cli prints.
fn parse_protocol_params_cbor(payload: &[u8]) -> Result<String, NetworkError> {
    let mut decoder = minicbor::Decoder::new(payload);
    strip_msg_result(&mut decoder)?;
    strip_hfc_wrapper(&mut decoder)?;
    crate::pparams_json::last_pparams_json(&mut decoder).map_err(|e| protocol_err(e.to_string()))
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
    let era_idx = decoder.u8().ok()?;
    let reasons = read_list_entries(decoder, |decoder| {
        let reason = if era_idx > crate::CONWAY_ERA_INDEX as u8 {
            decode_dijkstra_mempool_failure(decoder)
        } else {
            decode_conway_pred_failure(decoder)
        };
        Some(reason.unwrap_or_else(|| "(undecodable error)".to_string()))
    })?;
    if reasons.is_empty() {
        return Some("no errors in ApplyTxError".to_string());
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

/// Read every entry of a CBOR list or set, definite or indefinite: `encodeList` and
/// `encodeSet` go indefinite above 23 entries, and a set has the tag 258
/// (cardano-ledger-binary `Encoding/Encoder.hs` L464-508, rev 8af7a3a915).
///
/// `entry` gives the text of one entry. One that it cannot read is shown as `?`, and the next
/// is read after its end. `None` if this is no list, or a list without its end.
fn read_list_entries<'b>(
    decoder: &mut minicbor::Decoder<'b>,
    mut entry: impl FnMut(&mut minicbor::Decoder<'b>) -> Option<String>,
) -> Option<Vec<String>> {
    let start = decoder.position();
    if !matches!(decoder.tag(), Ok(tag) if tag.as_u64() == 258) {
        decoder.set_position(start);
    }
    let len = decoder.array().ok()?;
    let mut out = Vec::new();
    loop {
        match len {
            Some(len) if out.len() as u64 == len => break,
            None if decoder.datatype().ok()? == minicbor::data::Type::Break => {
                decoder.skip().ok()?;
                break;
            }
            _ => {}
        }
        let start = decoder.position();
        let text = entry(decoder);
        decoder.set_position(start);
        decoder.skip().ok()?;
        out.push(text.unwrap_or_else(|| "?".to_string()));
    }
    Some(out)
}

/// `DijkstraMempoolPredFailure` (cardano-ledger 12.0.1 `Dijkstra/Rules/Mempool.hs`).
fn decode_dijkstra_mempool_failure(decoder: &mut minicbor::Decoder<'_>) -> Option<String> {
    decoder.array().ok()?;
    match decoder.u8().ok()? {
        2 => Some(decoder.str().ok()?.to_string()),
        3 => Some(crate::ALL_INPUTS_SPENT_TEXT.to_string()),
        1 => decode_dijkstra_ledger_failure(decoder),
        tag => Some(format!("DijkstraMempoolPredFailure(tag={tag})")),
    }
}

/// The failures of one rule of Dijkstra by their tags: a name, or the rule that fails.
struct RuleFailures {
    names: &'static [(u8, &'static str)],
    rules: &'static [(u8, &'static RuleFailures)],
}

/// From cardano-ledger 12.0.1, `Dijkstra/Rules/` `Ledger.hs` L255-262, `Utxow.hs` L394-414,
/// `Utxo.hs` L517-540, `Gov.hs` L161-197, `Entities.hs` L156-169, `Pool.hs` L92-108 and
/// `GovCert.hs` L79-84, and `Conway/Rules/` `Cert.hs` L279-281 and `Deleg.hs` L132-146, which
/// Dijkstra keeps.
mod dijkstra_rules {
    use super::RuleFailures;

    pub(super) static LEDGER: RuleFailures = RuleFailures {
        names: &[
            (4, "DijkstraTreasuryValueMismatch"),
            (5, "DijkstraTxRefScriptsSizeTooBig"),
            (6, "DijkstraSubLedgersFailure"),
        ],
        rules: &[(1, &UTXOW), (2, &ENTITIES), (3, &GOV)],
    };
    static UTXOW: RuleFailures = RuleFailures {
        names: &[
            (1, "InvalidWitnessesUTXOW"),
            (2, "MissingVKeyWitnessesUTXOW"),
            (3, "MissingScriptWitnessesUTXOW"),
            (4, "ScriptWitnessNotValidatingUTXOW"),
            (5, "MissingTxBodyMetadataHash"),
            (6, "MissingTxMetadata"),
            (7, "ConflictingMetadataHash"),
            (8, "InvalidMetadata"),
            (9, "ExtraneousScriptWitnessesUTXOW"),
            (10, "MissingRedeemers"),
            (11, "MissingRequiredDatums"),
            (12, "NotAllowedSupplementalDatums"),
            (13, "PPViewHashesDontMatch"),
            (14, "UnspendableUTxONoDatumHash"),
            (15, "ExtraRedeemers"),
            (16, "MalformedScriptWitnesses"),
            (17, "MalformedReferenceScripts"),
            (18, "ScriptIntegrityHashMismatch"),
            (19, "MissingRequiredGuards"),
            (20, "MalformedGuardDatums"),
        ],
        rules: &[(0, &UTXO)],
    };
    static UTXO: RuleFailures = RuleFailures {
        names: &[
            (1, "BadInputsUTxO"),
            (2, "OutsideValidityIntervalUTxO"),
            (3, "MaxTxSizeUTxO"),
            (4, "InputSetEmptyUTxO"),
            (5, "FeeTooSmallUTxO"),
            (6, "ValueNotConservedUTxO"),
            (7, "WrongNetwork"),
            (9, "OutputBootAddrAttrsTooBig"),
            (10, "OutputTooBigUTxO"),
            (11, "InsufficientCollateral"),
            (12, "ScriptsNotPaidUTxO"),
            (13, "ExUnitsTooBigUTxO"),
            (14, "CollateralContainsNonADA"),
            (15, "WrongNetworkInTxBody"),
            (16, "OutsideForecast"),
            (17, "TooManyCollateralInputs"),
            (18, "NoCollateralInputs"),
            (19, "IncorrectTotalCollateralField"),
            (20, "BabbageOutputTooSmallUTxO"),
            (21, "BabbageNonDisjointRefInputs"),
            (22, "PtrPresentInCollateralReturn"),
            (23, "ValueNotConservedInLegacyMode"),
        ],
        rules: &[(0, &UTXOS)],
    };
    static UTXOS: RuleFailures = RuleFailures {
        names: &[(0, "ValidationTagMismatch"), (1, "CollectErrors")],
        rules: &[],
    };
    static GOV: RuleFailures = RuleFailures {
        names: &[
            (0, "GovActionsDoNotExist"),
            (1, "MalformedProposal"),
            (2, "ProposalProcedureNetworkIdMismatch"),
            (3, "TreasuryWithdrawalsNetworkIdMismatch"),
            (4, "ProposalDepositIncorrect"),
            (5, "DisallowedVoters"),
            (6, "ConflictingCommitteeUpdate"),
            (7, "ExpirationEpochTooSmall"),
            (8, "InvalidPrevGovActionId"),
            (9, "VotingOnExpiredGovAction"),
            (10, "ProposalCantFollow"),
            (11, "InvalidGuardrailsScriptHash"),
            (12, "DisallowedProposalDuringBootstrap"),
            (13, "DisallowedVotesDuringBootstrap"),
            (14, "VotersDoNotExist"),
            (15, "ZeroTreasuryWithdrawals"),
            (16, "ProposalReturnAccountDoesNotExist"),
            (17, "TreasuryWithdrawalReturnAccountsDoNotExist"),
            (18, "UnelectedCommitteeVoters"),
        ],
        rules: &[],
    };
    static ENTITIES: RuleFailures = RuleFailures {
        names: &[
            (1, "WithdrawalAddressesWithWrongNetwork"),
            (2, "WithdrawalAccountsMissing"),
            (3, "WithdrawalAccountsMissingFromOriginal"),
            (4, "WithdrawalPositiveNonDrainingAmountsInLegacyMode"),
            (5, "WithdrawalAmountsExceedingOriginalBalance"),
            (6, "DirectDepositAddressesWithWrongNetwork"),
            (7, "DirectDepositAccountsMissing"),
            (8, "WrongNetworkInAccountBalanceIntervals"),
            (9, "MissingAccountsInAccountBalanceIntervals"),
            (10, "BalancesOutsideAccountBalanceIntervals"),
            (11, "WrongNetworkInStartingAccountBalanceIntervals"),
            (12, "MissingAccountsInStartingAccountBalanceIntervals"),
            (13, "BalancesOutsideStartingAccountBalanceIntervals"),
        ],
        rules: &[(0, &CERTS)],
    };
    static CERTS: RuleFailures = RuleFailures {
        names: &[],
        rules: &[(1, &CERT)],
    };
    static CERT: RuleFailures = RuleFailures {
        names: &[],
        rules: &[(1, &DELEG), (2, &POOL), (3, &GOVCERT)],
    };
    static DELEG: RuleFailures = RuleFailures {
        names: &[
            (1, "IncorrectDepositDELEG"),
            (2, "DelegAccountAlreadyRegistered"),
            (3, "StakeKeyNotRegisteredDELEG"),
            (4, "StakeKeyHasNonZeroAccountBalanceDELEG"),
            (5, "DelegateeDRepNotRegisteredDELEG"),
            (6, "DelegateeStakePoolNotRegisteredDELEG"),
            (7, "DepositIncorrectDELEG"),
            (8, "RefundIncorrectDELEG"),
        ],
        rules: &[],
    };
    static POOL: RuleFailures = RuleFailures {
        names: &[
            (0, "StakePoolNotRegisteredOnKeyPOOL"),
            (1, "StakePoolRetirementWrongEpochPOOL"),
            (4, "WrongNetworkPOOL"),
            (5, "PoolMedataHashTooBig"),
            (6, "VRFKeyHashAlreadyRegistered"),
            (7, "BlsKeyInvalidProofOfPossession"),
            (8, "BlsKeyAlreadyRegistered"),
        ],
        rules: &[],
    };
    static GOVCERT: RuleFailures = RuleFailures {
        names: &[
            (0, "DijkstraDRepAlreadyRegistered"),
            (1, "DijkstraDRepNotRegistered"),
            (2, "DijkstraDRepIncorrectDeposit"),
            (3, "DijkstraCommitteeHasPreviouslyResigned"),
            (4, "DijkstraDRepIncorrectRefund"),
            (5, "DijkstraCommitteeIsUnknown"),
        ],
        rules: &[],
    };
}

/// `DijkstraLedgerPredFailure`: the name of the failure, and its fields as they are encoded. The
/// failure of a script says what the script did.
fn decode_dijkstra_ledger_failure(decoder: &mut minicbor::Decoder<'_>) -> Option<String> {
    let mut rule = &dijkstra_rules::LEDGER;
    let mut tags = Vec::new();
    loop {
        let start = decoder.position();
        let fields = decoder.array().ok()??.checked_sub(1)?;
        let tag = decoder.u8().ok()?;
        tags.push(tag);
        if let Some((_, inner)) = rule.rules.iter().find(|(of, _)| *of == tag) {
            rule = inner;
            continue;
        }
        let name = rule.names.iter().find(|(of, _)| *of == tag);
        let Some((_, name)) = name else {
            return Some(format!("DijkstraLedgerPredFailure(tags={tags:?})"));
        };
        if *name == "ValidationTagMismatch" {
            decoder.set_position(start);
            return decode_conway_utxos_pred_failure(decoder);
        }
        let start = decoder.position();
        for _ in 0..fields {
            decoder.skip().ok()?;
        }
        let fields = decoder.input().get(start..decoder.position())?;
        return Some(match fields {
            [] => name.to_string(),
            _ => format!("{name} (CBOR {})", hex::encode(fields)),
        });
    }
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
            let ids = read_list_entries(decoder, decode_gov_action_id)?;
            Some(format!("GovActionsDoNotExist({})", ids.join(",")))
        }
        // Tag 5: DisallowedVoters — [(Voter, GovActionId), ...]
        5 => {
            let parts = read_list_entries(decoder, decode_vote_str)?;
            Some(format!("DisallowedVoters({})", parts.join(",")))
        }
        // Tag 9: VotingOnExpiredGovAction — [(Voter, GovActionId), ...]
        9 => {
            let parts = read_list_entries(decoder, decode_vote_str)?;
            Some(format!("VotingOnExpiredGovAction({})", parts.join(",")))
        }
        // Tag 14: VotersDoNotExist — [Voter, ...]
        14 => {
            let voters = read_list_entries(decoder, decode_voter_str)?;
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
            let creds = read_list_entries(decoder, |decoder| {
                decoder.array().ok()?;
                let disc = decoder.u8().ok()?;
                Some(format!("{disc}:{}", hex::encode(decoder.bytes().ok()?)))
            })?;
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

/// Decode a `(Voter, GovActionId)` into `voter@action`.
fn decode_vote_str(decoder: &mut minicbor::Decoder<'_>) -> Option<String> {
    decoder.array().ok()?;
    let voter = decode_voter_str(decoder)?;
    Some(format!("{voter}@{}", decode_gov_action_id(decoder)?))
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
            let keys = read_list_entries(decoder, |_| Some(String::new()))?;
            let n = keys.len();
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
            let inputs = read_list_entries(decoder, decode_txin)?;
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
        // Tag 12: InsufficientCollateral — [balance, required_collateral]
        12 => {
            let balance = decoder.i64().ok().unwrap_or(0);
            let required = decoder.u64().ok().unwrap_or(0);
            Some(format!(
                "InsufficientCollateral: balance {balance}, required {required} lovelace"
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
        // Tag 20: IncorrectTotalCollateralField — [balance, declared]
        20 => {
            let balance = decoder.i64().ok().unwrap_or(0);
            let declared = decoder.u64().ok().unwrap_or(0);
            Some(format!(
                "IncorrectTotalCollateralField: balance {balance}, declared {declared} lovelace"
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
                    let msgs = read_list_entries(decoder, |decoder| {
                        // FailureDescription = [1, text, bytes]. The bytes are the base64
                        // `PlutusWithContext` blob: input for `plutus debug`, not shown.
                        decoder.array().ok()?;
                        if decoder.u8().ok()? != 1 {
                            return None;
                        }
                        Some(decoder.str().ok()?.to_string())
                    })?;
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
            let parts = read_list_entries(decoder, decode_collect_error)?;
            Some(format!("CollectErrors: [{}]", parts.join(", ")))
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
        let inputs = read_list_entries(decoder, decode_txin)?;
        Some(format!(
            "ReferenceInputsNotDisjointFromInputs: [{}]",
            inputs.join(", ")
        ))
    } else {
        let _ = decoder.skip();
        Some(format!("ConwayContextError(tag={tag})"))
    }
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

    /// The first number of `IncorrectTotalCollateralField` is the collateral's balance, not its
    /// distance from the declared total, and the text says so.
    #[test]
    fn a_wrong_total_collateral_refusal_shows_the_balance() {
        let err = crate::TxValidationError::CollateralMismatch {
            declared: 5_000_000,
            computed: -3,
        };
        let bytes = crate::protocol::local_tx_submission::encode::encode_apply_tx_err(&err, 6);
        let shown = decode_reject_reason(&mut minicbor::Decoder::new(&bytes)).expect("decodes");
        assert!(
            shown.contains("IncorrectTotalCollateralField: balance -3, declared 5000000 lovelace"),
            "{shown}"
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

    /// `ApplyTxError` with the Conway failures `failures`, as `decode_reject_reason` reads it.
    fn rejection(failures: Vec<u8>) -> Vec<u8> {
        [&[0x81, 0x82, 0x06][..], &failures].concat()
    }

    /// A list of `entries`: definite up to 23, indefinite above.
    fn list(entries: &[Vec<u8>]) -> Vec<u8> {
        let all = entries.concat();
        if entries.len() <= 23 {
            [&[0x80 | entries.len() as u8][..], &all].concat()
        } else {
            [&[0x9f][..], &all, &[0xff]].concat()
        }
    }

    /// The 28 or 32 bytes of a hash, with their head.
    fn hash<const N: usize>(i: usize) -> Vec<u8> {
        [&[0x58, N as u8][..], &[i as u8; N]].concat()
    }

    fn shown(bytes: &[u8]) -> Option<String> {
        decode_reject_reason(&mut minicbor::Decoder::new(bytes))
    }

    /// The two failures that are MEMPOOL's own in Dijkstra: the first as cardano-node 12.0.1 sent
    /// it, the second `Sum MempoolFailure 2 !> To text` (`Dijkstra/Rules/Mempool.hs`).
    #[test]
    fn a_rejection_of_dijkstras_mempool_rule_is_shown() {
        assert_eq!(
            shown(&[0x81, 0x82, 0x07, 0x81, 0x81, 0x03]).unwrap(),
            "All inputs are spent. Transaction has probably already been included"
        );
        assert_eq!(
            shown(&[0x81, 0x82, 0x07, 0x81, 0x82, 0x02, 0x62, b'n', b'o']).unwrap(),
            "no"
        );
    }

    /// A failure of a Dijkstra rule has the name that its rule gives its number, which is not the
    /// one of Conway: three replies of cardano-node 12.0.1, and one failure of each other depth.
    #[test]
    fn a_rejection_of_a_dijkstra_rule_has_the_name_of_its_failure() {
        let key = "78a1276e1f676519ee0e3301f246cecb742a922fdd0c3aca901f9e65";
        for (reply, text) in [
            (
                format!("8201820282008201820182028200581c{key}"),
                format!("DelegAccountAlreadyRegistered (CBOR 8200581c{key})"),
            ),
            (
                "820182028200820182018207821a001e84811a001e8480".into(),
                "DepositIncorrectDELEG (CBOR 821a001e84811a001e8480)".into(),
            ),
            (
                format!("820182028200820182028200581c{key}"),
                format!("StakePoolNotRegisteredOnKeyPOOL (CBOR 581c{key})"),
            ),
            (
                "82018202820380".into(),
                "WithdrawalAccountsMissingFromOriginal (CBOR 80)".into(),
            ),
            ("820182018108".into(), "InvalidMetadata".into()),
            (
                "820182018200820b820102".into(),
                "InsufficientCollateral (CBOR 820102)".into(),
            ),
            ("82018203820580".into(), "DisallowedVoters (CBOR 80)".into()),
            (
                "82018201820082008300f58100".into(),
                "ValidationTagMismatch: transaction declared is_valid = true but every script \
                 PASSED (PassedUnexpectedly)"
                    .into(),
            ),
            (
                "820182018200820880".into(),
                "DijkstraLedgerPredFailure(tags=[1, 0, 8])".into(),
            ),
        ] {
            let reply = hex::decode(format!("81820781{reply}")).unwrap();
            assert_eq!(shown(&reply), Some(text));
        }
    }

    /// Every refusal with a list or a set names all of its entries, however many there are.
    #[test]
    fn a_rejection_names_every_entry_of_a_list_of_any_length() {
        const SET: &[u8] = &[0xd9, 0x01, 0x02];
        let tx_in = |i| [vec![0x82], hash::<32>(i), vec![5]].concat();
        let voter = |i| [vec![0x82, 2], hash::<28>(i)].concat();
        let vote = |i| [vec![0x82], voter(i), tx_in(i)].concat();
        let description = |i: usize| {
            let text = format!("script {i:03}");
            [vec![0x83, 1, 0x6a], text.into_bytes(), vec![0x41, 0]].concat()
        };
        // CollectError `NoRedeemer`, with any payload.
        let collect_error = |i: usize| vec![0x82, 0, i as u8 % 24];

        type Entry<'a> = &'a dyn Fn(usize) -> Vec<u8>;
        // What comes before the list, one entry, and the text that each entry has once.
        let cases: [(&str, Vec<u8>, Entry, &str); 11] = [
            ("GovActionsDoNotExist", vec![0x82, 3, 0x82, 0], &tx_in, "#5"),
            (
                "DisallowedVoters",
                vec![0x82, 3, 0x82, 5],
                &vote,
                "DRep-key:",
            ),
            (
                "VotingOnExpiredGovAction",
                vec![0x82, 3, 0x82, 9],
                &vote,
                "DRep-key:",
            ),
            (
                "VotersDoNotExist",
                vec![0x82, 3, 0x82, 14],
                &voter,
                "DRep-key:",
            ),
            (
                "UnelectedCommitteeVoters",
                vec![0x82, 3, 0x82, 18],
                &voter,
                "2:",
            ),
            (
                "BadInputsUTxO",
                [&[0x82, 1, 0x82, 0, 0x82, 1][..], SET].concat(),
                &tx_in,
                "#5",
            ),
            (
                // Without the tag, as before protocol version 9.
                "BadInputsUTxO",
                vec![0x82, 1, 0x82, 0, 0x82, 1],
                &tx_in,
                "#5",
            ),
            (
                "ReferenceInputsNotDisjointFromInputs",
                vec![0x82, 1, 0x82, 0, 0x82, 0, 0x82, 1, 0x81, 0x82, 3, 0x82, 15],
                &tx_in,
                "#5",
            ),
            (
                "ValidationTagMismatch",
                vec![0x82, 1, 0x82, 0, 0x82, 0, 0x83, 0, 0xf5, 0x82, 1],
                &description,
                "script ",
            ),
            (
                "CollectErrors",
                vec![0x82, 1, 0x82, 0, 0x82, 0, 0x82, 1],
                &collect_error,
                "NoRedeemer",
            ),
            // The failures themselves.
            (
                "missing key",
                vec![],
                &|_| vec![0x82, 1, 0x82, 2, 0x80],
                "missing key",
            ),
        ];
        for n in [1, 23, 24, 100] {
            for (name, before, entry, each) in &cases {
                let entries: Vec<_> = (0..n).map(entry).collect();
                let failures = if before.is_empty() {
                    list(&entries)
                } else {
                    [&[0x81][..], before, &list(&entries)].concat()
                };
                let text = shown(&rejection(failures)).expect("decodes");
                assert!(text.contains(name), "{name}: {text}");
                assert_eq!(text.matches(each).count(), n, "{name}: {text}");
            }

            let keys: Vec<_> = (0..n).map(hash::<28>).collect();
            let missing = [&[0x81, 0x82, 1, 0x82, 2][..], SET, &list(&keys)].concat();
            assert_eq!(
                shown(&rejection(missing)).unwrap(),
                format!("MissingVKeyWitnessesUTXOW: {n} missing key witness(es)")
            );
        }
    }

    /// An entry of an unknown shape does not hide the ones after it, neither in the list of
    /// failures nor in one failure's own list.
    #[test]
    fn what_follows_an_unreadable_entry_is_still_shown() {
        let tx_in = |i| [vec![0x82], hash::<32>(i), vec![5]].concat();
        let inputs = list(&[tx_in(1), vec![0x82, 0x9f, 0xff, 0x00], tx_in(2)]);
        let failures = list(&[
            vec![0x82, 1, 0x60],                         // no UTXOW failure
            vec![0x82, 1, 0x82, 0, 0x83, 7, 0, 0x81, 0], // UTXO tag 7, not read
            [&[0x82, 1, 0x82, 0, 0x82, 1][..], &inputs].concat(),
        ]);
        let (one, two) = (hex::encode([1; 32]), hex::encode([2; 32]));
        assert_eq!(
            shown(&rejection(failures)).unwrap(),
            format!(
                "(undecodable error); ConwayUtxoPredFailure(tag=7); \
                 BadInputsUTxO: [{one}#5, ?, {two}#5]"
            )
        );
        assert_eq!(
            shown(&rejection(vec![0x80])).unwrap(),
            "no errors in ApplyTxError"
        );
    }

    /// A list that claims more than the message has is not read to its end.
    #[test]
    fn a_rejection_cut_short_ends() {
        let huge = [&[0x9bu8][..], &[0xff; 8]].concat();
        assert_eq!(shown(&rejection(huge)), None);
        assert_eq!(shown(&rejection(vec![0x9f, 0x82, 7, 0x61, b'x'])), None);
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

    /// The `PParams` that cardano-cli 11.7.0.0 decoded and printed as `conway.json`.
    fn conway_pparams_reply() -> Vec<u8> {
        let text = include_str!("../../dugite-cli/tests/fixtures/n2c_pparams_replies/conway.hex");
        hex::decode(text.trim()).unwrap()
    }

    /// #873: a `GetCurrentPParams` reply whose array header declares far more fields than the
    /// reply holds is refused at once, without a loop or an allocation of that size.
    #[test]
    fn parse_protocol_params_rejects_oversized_array_header() {
        // `[4, [<array header 0x9b with u64::MAX>]]`, and nothing after it.
        let mut buf = vec![0x82, 0x04, 0x81, 0x9b];
        buf.extend_from_slice(&u64::MAX.to_be_bytes());
        assert!(parse_protocol_params_cbor(&buf).is_err());
    }

    /// #462: the fee per byte is `txFeePerByte`, not the older `minFeeA`.
    #[test]
    fn protocol_params_renders_tx_fee_per_byte_phase_4_3() {
        let json = parse_protocol_params_cbor(&conway_pparams_reply()).unwrap();
        assert!(json.contains("\"txFeePerByte\": 44"), "{json}");
        assert!(!json.contains("\"minFeeA\""), "{json}");
    }

    /// cardano-node writes a cost model as an indefinite list. The fields after it must be
    /// read from where it ends.
    #[test]
    fn protocol_params_decodes_indefinite_length_cost_models_without_desync() {
        let reply = conway_pparams_reply();
        // The PlutusV1 model of the fixture: language 0, then 1, 2, 3, ..
        assert!(reply
            .windows(5)
            .any(|w| w == [0x00, 0x9f, 0x01, 0x02, 0x03]));
        let json = parse_protocol_params_cbor(&reply).unwrap();
        let compact: String = json.split_whitespace().collect();
        assert!(compact.contains("\"PlutusV1\":[1,2,3,"), "{json}");
        assert!(
            compact.contains("\"priceMemory\":5.77e-2,\"priceSteps\":7.21e-5"),
            "{json}"
        );
    }

    /// Any reply that ends early, and any field of another type, is an error: never a 0.
    #[test]
    fn protocol_params_that_do_not_decode_are_an_error() {
        let reply = conway_pparams_reply();
        for len in 0..reply.len() {
            assert!(
                parse_protocol_params_cbor(&reply[..len]).is_err(),
                "accepted the first {len} of {} bytes",
                reply.len()
            );
        }
        let mut trailing = reply.clone();
        trailing.push(0x00);
        assert!(parse_protocol_params_cbor(&trailing).is_err());
        // `82 04 81 98 1f` is followed by the fee per byte, `18 2c`.
        assert_eq!(reply[5..7], [0x18, 0x2c]);
        let mut a_text = reply;
        a_text[5] = 0x61;
        assert!(parse_protocol_params_cbor(&a_text).is_err());
    }

    /// The forms cardano-cli 11.7.0.0 reads and refuses for the same bytes.
    #[test]
    fn a_block_number_that_does_not_decode_is_not_block_0() {
        assert_eq!(parse_block_no_result(&[0x82, 4, 0x81, 0]).unwrap(), 0);
        assert_eq!(parse_block_no_result(&[0x82, 4, 0x82, 1, 7]).unwrap(), 7);
        for bad in [
            &[0x82, 4, 0][..],
            &[0x82, 4, 0x81, 7],
            &[0x82, 4, 0x82, 0, 7],
            &[0x82, 4, 0x82, 1],
            &[0x82, 4, 0x61, 0x78],
            &[0x82, 3, 0x81, 0],
        ] {
            assert!(parse_block_no_result(bad).is_err(), "{bad:02x?}");
        }
    }

    #[test]
    fn future_parameters_are_none_only_for_an_empty_maybe() {
        let none = [0x82, 4, 0x81, 0x80];
        assert_eq!(parse_future_pparams_result(&none).unwrap(), None);
        let current = conway_pparams_reply();
        let mut reply = vec![0x82, 4, 0x81, 0x81];
        reply.extend_from_slice(&current[3..]);
        assert_eq!(
            parse_future_pparams_result(&reply).unwrap(),
            Some(parse_protocol_params_cbor(&current).unwrap())
        );
        for bad in [
            &reply[..reply.len() - 1],
            &[0x82, 4, 0x81, 0x82, 0, 0],
            &[0x82, 4, 0x81, 0x9f, 0xff],
            &[0x82, 4, 0x81, 0x61, 0x78],
        ] {
            assert!(parse_future_pparams_result(bad).is_err());
        }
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

    #[test]
    fn the_ledger_tip_at_the_origin_is_no_error() {
        let tip = parse_ledger_tip_result(&[0x82, 0x04, 0x81, 0x80]).unwrap();
        assert_eq!((tip.slot, tip.hash), (0, vec![]));
        for bad in [[0x82, 0x04, 0x81, 0x00], [0x82, 0x04, 0x81, 0x81]] {
            assert!(parse_ledger_tip_result(&bad).is_err(), "{bad:02x?}");
        }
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

    #[test]
    fn a_set_of_credentials_has_the_tag_only_where_it_is_asked_for() {
        let query = |tagged| encode_stake_credential_query(10, &[(false, [7; 28])], tagged);
        let set = [&[0x81, 0x82, 0x00, 0x58, 0x1c][..], &[7; 28]].concat();
        let tagged = [&[0x82, 0x0a, 0xd9, 0x01, 0x02][..], &set].concat();
        assert_eq!(query(true).unwrap(), tagged);
        assert_eq!(query(false).unwrap(), [&[0x82, 0x0a][..], &set].concat());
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
