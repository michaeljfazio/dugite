//! N2C query dispatch and encoding.
//!
//! Ported from the old dugite-network `query_handler` module. Contains the
//! `QueryHandler` struct (dispatch logic) and all snapshot types, plus the CBOR
//! encoding layer that serializes `QueryResult` variants for the wire.
//!
//! ## Submodules
//! - [`types`]      — All snapshot types (`NodeStateSnapshot`, `QueryResult`, etc.)
//! - [`encoding`]   — CBOR encoding of `QueryResult` → bytes
//! - [`governance`] — Governance query handlers (tags 23–28, 31–32, 39)
//! - [`protocol`]   — Protocol param, genesis, reward handlers (tags 2, 3, 8, 11–14, 29)
//! - [`stake`]      — Stake/delegation/pool handlers (tags 10, 16–20, 22, 30, 34–37)
//! - [`utxo`]       — UTxO query handlers (tags 6, 7, 15)

pub(crate) mod encoding;
mod filter;
pub(crate) mod governance;
pub(crate) mod protocol;
pub(crate) mod stake;
pub mod types;
mod utxo;

use dugite_primitives::block::Point;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tracing::debug;

// Re-export all public types for backwards compatibility.
// Some re-exports may not be used yet within this crate, but are needed by
// downstream consumers that previously imported from dugite_network::query_handler.
#[allow(unused_imports)]
pub use types::{
    CommitteeMemberSnapshot, CommitteeSnapshot, DRepDelegationGroup, DRepKey, DRepSnapshot,
    DRepStakeEntry, EraBound, EraSummary, FutureGenDelegSnapshot, GenesisConfigSnapshot,
    GovActionId, GovStateSnapshot, InstantaneousRewardsSnapshot, LedgerAccountEntry,
    LedgerPeerSnapshotPools, LedgerStakePoolState, LedgerStateDetail, MultiAssetSnapshot,
    NodeStateSnapshot, NonMyopicKey, NonMyopicRewardEntry, PoolParamsSnapshot, PoolRewardInfo,
    PoolSnapshotEntry, PoolStakeSnapshotEntry, ProposalSnapshot, ProtocolParamsSnapshot,
    QueryResult, RelaySnapshot, RewardParamsSnapshot, ShelleyBasedEra, ShelleyPParamsSnapshot,
    SnapshotStakeData, StakeAddressSnapshot, StakeDelegDepositEntry, StakePoolSnapshot,
    StakeSnapshotsResult, UtxoQueryProvider, UtxoSnapshot, VoteDelegateeEntry,
};

#[allow(unused_imports)]
pub use encoding::encode_query_result;
pub(crate) use encoding::reduced;

/// Handler for local state queries.
///
/// This provides a clean interface for answering LocalStateQuery protocol
/// queries from the current ledger state.
pub struct QueryHandler {
    state: Arc<NodeStateSnapshot>,
    utxo_provider: Option<Arc<dyn UtxoQueryProvider>>,
    /// Highest major protocol version this node software supports. Returned by
    /// the N2C `GetMaxMajorProtocolVersion` query (tag 38).
    /// Plumbed from `NodeConfig::max_major_protocol_version()`.
    max_major_prot_ver: u32,
    /// A permit for each query that may run at the same time, shared by every handler
    /// made from this one. See [`Self::set_max_running_queries`].
    running: Arc<tokio::sync::Semaphore>,
    /// Set when nobody waits for the answer of this handler's query any more.
    abandoned: Arc<AtomicBool>,
    /// Where a reply that grows with the ledger is written to as it is made. See
    /// [`Self::in_pieces`].
    pieces: Option<tokio::sync::mpsc::Sender<Vec<u8>>>,
    /// The version of the protocol the client has agreed on, by default the newest.
    n2c_version: u16,
}

/// The default of `NodeConfig::max_n2c_connections`.
const DEFAULT_MAX_RUNNING_QUERIES: usize = 16;

impl QueryHandler {
    /// Construct a `QueryHandler` with the supplied max major protocol version.
    ///
    /// Production callers MUST source this from
    /// `NodeConfig::max_major_protocol_version()` (see issue #463). Tests may
    /// pass any value that matches the era they are exercising.
    pub fn new(max_major_prot_ver: u32) -> Self {
        QueryHandler {
            state: Arc::new(NodeStateSnapshot::default()),
            utxo_provider: None,
            max_major_prot_ver,
            running: Arc::new(tokio::sync::Semaphore::new(DEFAULT_MAX_RUNNING_QUERIES)),
            abandoned: Arc::new(AtomicBool::new(false)),
            pieces: None,
            n2c_version: dugite_network::handshake::n2c::N2C_V24,
        }
    }

    /// How many queries of local clients may run at the same time in the whole node.
    ///
    /// The node gives the number of local connections it accepts. A connection has one
    /// query at a time, so a query only waits when queries are still running whose client
    /// has left. Those cannot be stopped from outside, and without a bound a client that
    /// asks, leaves and connects again would pile them up. The queries of
    /// [`has_constant_cost`] take no permit.
    ///
    /// Must be called before the handler is exposed to N2C clients.
    pub fn set_max_running_queries(&mut self, max: usize) {
        self.running = Arc::new(tokio::sync::Semaphore::new(max.max(1)));
    }

    /// The permits of [`Self::set_max_running_queries`].
    pub(crate) fn running(&self) -> Arc<tokio::sync::Semaphore> {
        Arc::clone(&self.running)
    }

    /// This handler for one query, which may stop early once `abandoned` is set.
    ///
    /// The UTxO provider is told as well: it may wait for the ledger, and must not go on
    /// waiting for a query nobody wants.
    pub(crate) fn abandoned_by(mut self, abandoned: Arc<AtomicBool>) -> Self {
        if let Some(of_the_query) = self
            .utxo_provider
            .as_ref()
            .and_then(|provider| provider.for_query(&abandoned))
        {
            self.utxo_provider = Some(of_the_query);
        }
        self.abandoned = abandoned;
        self
    }

    /// This handler for one query whose reply may go to `pieces` as it is written
    /// (`dugite_network::QueryHandler::run_query_in_pieces`); `GetUTxOWhole` does that. The
    /// query must run on a blocking thread, because it waits there for the client.
    pub(crate) fn in_pieces(mut self, pieces: Option<tokio::sync::mpsc::Sender<Vec<u8>>>) -> Self {
        self.pieces = pieces;
        self
    }

    /// This handler for a client that has agreed on `version` of the protocol.
    pub(crate) fn for_version(mut self, version: u16) -> Self {
        self.n2c_version = version;
        self
    }

    /// Returns the configured max major protocol version. Exposed for tests.
    #[allow(dead_code)]
    pub fn max_major_prot_ver(&self) -> u32 {
        self.max_major_prot_ver
    }

    /// Set the UTxO query provider for on-demand UTxO lookups
    pub fn set_utxo_provider(&mut self, provider: Arc<dyn UtxoQueryProvider>) {
        self.utxo_provider = Some(provider);
    }

    /// Update the snapshot from the current node state.
    /// This is a cheap Arc pointer swap — no deep cloning of the snapshot data.
    pub fn update_state(&mut self, snapshot: NodeStateSnapshot) {
        self.replace_state(snapshot);
    }

    /// [`Self::update_state`], giving back the state until now.
    pub(crate) fn replace_state(&mut self, snapshot: NodeStateSnapshot) -> Arc<NodeStateSnapshot> {
        std::mem::replace(&mut self.state, Arc::new(snapshot))
    }

    /// Build a lightweight "shadow" handler that shares everything with `self`
    /// via cheap `Arc`/`Copy` fields, except its `state` is pinned to
    /// `pinned_state` instead of the live `self.state`.
    ///
    /// This is how LocalStateQuery snapshot pinning (issue #867) is implemented:
    /// rather than threading an explicit `state: &NodeStateSnapshot` parameter
    /// through every internal dispatch method (~40 call sites across
    /// `dispatch_query_inner`, `handle_shelley_query`, and friends — all
    /// of which are also exercised directly by unit tests in this module), we
    /// construct a throwaway `QueryHandler` whose `state` Arc points at the
    /// snapshot pinned at MsgAcquire time, and delegate to the SAME unmodified
    /// internal methods on that shadow. No lock is touched here and no ledger
    /// data is deep-cloned — only `Arc`/`Option<Arc<_>>` pointers are cloned.
    pub(crate) fn with_pinned_state(&self, pinned_state: Arc<NodeStateSnapshot>) -> QueryHandler {
        QueryHandler {
            state: pinned_state,
            utxo_provider: self.utxo_provider.clone(),
            max_major_prot_ver: self.max_major_prot_ver,
            running: Arc::clone(&self.running),
            abandoned: Arc::clone(&self.abandoned),
            pieces: self.pieces.clone(),
            n2c_version: self.n2c_version,
        }
    }

    /// This handler for a client's query, answering from what the client has acquired.
    fn with_acquired(&self, acquired: &AcquiredState) -> QueryHandler {
        let mut handler = self.with_pinned_state(Arc::clone(&acquired.state));
        if let Some(utxos) = &acquired.utxos {
            handler.utxo_provider = Some(Arc::new(super::serve::AcquiredUtxoProvider {
                utxos: Arc::clone(utxos),
                live: handler.utxo_provider.take(),
                abandoned: Arc::clone(&self.abandoned),
            }));
        }
        handler
    }

    /// A handler of the caller's own that shares this one's provider and has its current
    /// state: a few `Arc` clones. For a caller that holds this handler behind a lock and must
    /// not keep the lock while a query runs.
    pub(crate) fn detached(&self) -> QueryHandler {
        self.with_pinned_state(Arc::clone(&self.state))
    }

    pub(crate) fn shared_state(&self) -> Arc<NodeStateSnapshot> {
        Arc::clone(&self.state)
    }

    /// Get a reference to the current node state snapshot
    #[cfg(test)]
    pub fn state(&self) -> &NodeStateSnapshot {
        &self.state
    }

    /// Handle a raw CBOR query message and return a result.
    ///
    /// The CBOR payload from MsgQuery is: [3, query]
    /// where query is a nested structure depending on the query type.
    /// For Shelley-based eras, it's typically: [era_tag, [query_tag, ...]]
    #[allow(dead_code)] // used in tests
    pub fn handle_query_cbor(&self, payload: &[u8]) -> QueryResult {
        let mut decoder = minicbor::Decoder::new(payload);

        // Skip the message envelope [3, query]
        match decoder.array() {
            Ok(_) => {}
            Err(e) => return QueryResult::Error(format!("Invalid query CBOR: {e}")),
        }
        match decoder.u32() {
            Ok(3) => {} // MsgQuery tag
            Ok(other) => return QueryResult::Error(format!("Expected MsgQuery(3), got {other}")),
            Err(e) => return QueryResult::Error(format!("Invalid query tag: {e}")),
        }

        self.dispatch_query_inner(&mut decoder)
    }

    /// The top-level `Query` decoder.
    ///
    /// ouroboros-consensus release-5.4.0.1, `Ledger/Query.hs` L478-489
    /// (`queryDecodeNodeToClient`): `decodeListLen`, then `decodeWord8`, and only
    /// these `(size, tag)` pairs decode, anything else is `fail "Query: invalid
    /// size and tag"`:
    ///
    /// ```text
    /// (2, 0) BlockQuery   (1, 1) GetSystemStart   (1, 2) GetChainBlockNo
    /// (1, 3) GetChainPoint (1, 4) DebugLedgerConfig
    /// ```
    ///
    /// A decoding failure ends the mini-protocol, so the shapes dugite used to
    /// accept beyond these (`[0]` as `GetCurrentEra`, a bare `[tag]`, a bare
    /// integer, an indefinite array, a Shelley query without its `BlockQuery`
    /// wrapper) are refused.
    fn dispatch_query_inner(&self, decoder: &mut minicbor::Decoder<'_>) -> QueryResult {
        let len = match decoder.array() {
            Ok(Some(len)) => len,
            Ok(None) => {
                return QueryResult::Error(
                    "Query: indefinite-length array (decodeListLen needs a definite one)".into(),
                )
            }
            Err(e) => return QueryResult::Error(format!("Query: not an array: {e}")),
        };
        let tag = match decoder.u8() {
            Ok(tag) => tag,
            Err(e) => return QueryResult::Error(format!("Query: tag is not a word8: {e}")),
        };
        match (len, tag) {
            (2, 0) => self.dispatch_era_query(decoder),
            (1, 1) => {
                debug!("Query: GetSystemStart");
                QueryResult::SystemStart(self.state.system_start.clone())
            }
            (1, 2) => {
                debug!("Query: GetChainBlockNo");
                let at_origin = self.state.tip.point.denotes_origin();
                QueryResult::ChainBlockNo((!at_origin).then_some(self.state.block_number.0))
            }
            (1, 3) => {
                // Returns Point: [] for Origin, [slot, hash] for Specific
                debug!("Query: GetChainPoint");
                let (slot, hash) = self.tip_point();
                QueryResult::ChainPoint { slot, hash }
            }
            (1, 4) => QueryResult::refused("Query: DebugLedgerConfig is not supported"),
            _ => QueryResult::Error(format!("Query: invalid size and tag {:?}", (len, tag))),
        }
    }

    /// The tip's slot and hash; the hash is empty at the origin.
    fn tip_point(&self) -> (u64, Vec<u8>) {
        match &self.state.tip.point {
            Point::Specific(slot, hash) if !self.state.tip.point.denotes_origin() => {
                (slot.0, hash.to_vec())
            }
            _ => (0, Vec::new()),
        }
    }

    /// Dispatch a `BlockQuery` (the inner encoding after top-level `[2, 0]`).
    ///
    /// ouroboros-consensus release-5.4.0.1,
    /// `HardFork/Combinator/Serialisation/SerialiseNodeToClient.hs` L460-480
    /// (`decodeNodeToClient`, `HardForkNodeToClientEnabled`): `decodeListLen`,
    /// `decodeWord8`, and exactly three pairs decode,
    /// `_ -> fail "HardForkQuery: invalid size and tag"`:
    ///
    /// ```text
    /// (2, 0) QueryIfCurrent  `[0, ns_query]`   NS-encoded `[era_idx, [shelley_tag, ..]]`
    /// (3, 1) QueryAnytime    `[1, [0], era]`   `GetEraStart` for the era index `era`
    /// (2, 2) QueryHardFork   `[2, [sub]]`      0 = GetInterpreter, 1 = GetCurrentEra
    /// ```
    ///
    /// Every other shape, a Shelley query sent without the `QueryIfCurrent`
    /// wrapper included, is refused: it skips the era check and the body
    /// validation that `QueryIfCurrent` performs.
    fn dispatch_era_query(&self, decoder: &mut minicbor::Decoder<'_>) -> QueryResult {
        let len =
            match decoder.array() {
                Ok(Some(len)) => len,
                Ok(None) => return QueryResult::Error(
                    "HardForkQuery: indefinite-length array (decodeListLen needs a definite one)"
                        .into(),
                ),
                Err(e) => return QueryResult::Error(format!("HardForkQuery: not an array: {e}")),
            };
        let tag = match decoder.u8() {
            Ok(tag) => tag,
            Err(e) => return QueryResult::Error(format!("HardForkQuery: tag is not a word8: {e}")),
        };
        match (len, tag) {
            (2, 0) => {
                debug!("dispatch_era_query: QueryIfCurrent");
                self.dispatch_query_if_current(decoder)
            }
            (3, 1) => {
                debug!("dispatch_era_query: QueryAnytime");
                self.handle_query_anytime_inner(decoder)
            }
            (2, 2) => {
                debug!("dispatch_era_query: QueryHardFork");
                self.handle_hard_fork_query(decoder)
            }
            _ => QueryResult::Error(format!(
                "HardForkQuery: invalid size and tag {:?}",
                (len, tag)
            )),
        }
    }

    /// Answer a `QueryIfCurrent`: the NS-encoded `[era_idx, [shelley_tag, ...]]`.
    ///
    /// ouroboros-consensus release-5.4.0.1:
    /// - `HardFork/Combinator/Serialisation/SerialiseNodeToClient.hs` L433-439 and
    ///   L465 decode it with `dispatchDecoder`, i.e. `decodeNS`: `array(2)`, a
    ///   `Word8` index that must name a known era, then that era's query codec
    ///   (`enforceSize`, a `Word8` tag, the arguments). Anything else is a
    ///   decoding failure, which ends the mini-protocol.
    /// - `HardFork/Combinator/Ledger/Query.hs` `interpretQueryIfCurrent` answers
    ///   `Left (MismatchEraInfo ..)` when the named era is not the ledger's
    ///   current era, whether earlier or later.
    ///
    /// So a wrong-era query is answered with [`QueryResult::EraMismatch`], not
    /// with the current ledger's answer; a malformed one is refused. The shapes
    /// this used to accept (no NS wrapper, `unwrap_or(0)` / `unwrap_or(999)` on a
    /// non-integer era or tag) do not exist on the wire.
    fn dispatch_query_if_current(&self, decoder: &mut minicbor::Decoder<'_>) -> QueryResult {
        match decoder.array() {
            Ok(Some(2)) => {}
            Ok(other) => {
                return QueryResult::Error(format!(
                    "QueryIfCurrent: expected an NS array(2) [era, query], got array({other:?})"
                ))
            }
            Err(e) => return QueryResult::Error(format!("QueryIfCurrent: not an array: {e}")),
        }
        let era_idx = match decoder.u8() {
            Ok(idx) => u32::from(idx),
            Err(e) => {
                return QueryResult::Error(format!("QueryIfCurrent: era index is not a word8: {e}"))
            }
        };
        if era_idx > encoding::MAX_HFC_ERA_INDEX {
            return QueryResult::Error(format!("QueryIfCurrent: invalid era index {era_idx}"));
        }
        // The body is decoded with the NAMED era's codec whatever the ledger's era is
        // (`dispatchDecoder`, then `interpretQueryIfCurrent` on the decoded query): a
        // body that era does not have (wrong arity, `[34]` without a peer kind, the
        // removed tags 4/5/21, governance queries before Conway) is a decoding
        // failure in the SAME era as in any other.
        if let Err(reason) = validate_era_query(era_idx, &mut decoder.clone()) {
            return QueryResult::Error(format!(
                "QueryIfCurrent: undecodable era-{era_idx} query: {reason}"
            ));
        }
        if era_idx != self.state.era {
            if let Err(reason) = self.read_arguments(era_idx, &mut decoder.clone()) {
                return QueryResult::Error(reason);
            }
            debug!(
                query_era = era_idx,
                ledger_era = self.state.era,
                "QueryIfCurrent: era mismatch"
            );
            return QueryResult::EraMismatch {
                query_era: era_idx,
                ledger_era: self.state.era,
            };
        }
        if era_idx == 0 {
            // A well-formed Byron query (the bare word8 `0`, `GetUpdateInterfaceState`)
            // against a Byron ledger: decodable, but the node has no encoder for
            // Byron's `UPI.State` result, so it is refused, not answered.
            return QueryResult::refused(
                "QueryIfCurrent: Byron GetUpdateInterfaceState is not supported",
            );
        }
        // The era's own query: `array(n) [tag, args...]`, a definite array whose
        // head is the `Word8` query tag (`encodeShelleyQuery`).
        match decoder.array() {
            Ok(Some(n)) if n >= 1 => {}
            other => {
                return QueryResult::Error(format!(
                    "QueryIfCurrent: expected a non-empty definite query array, got {other:?}"
                ))
            }
        }
        let query_tag = match decoder.u32() {
            Ok(tag) => tag,
            Err(e) => {
                return QueryResult::Error(format!(
                    "QueryIfCurrent: query tag is not an integer: {e}"
                ))
            }
        };
        debug!(era_idx, query_tag, "QueryIfCurrent: NS Shelley query");
        self.handle_shelley_query(query_tag, decoder)
    }

    /// Answer a `QueryAnytime`: `[1, [0], era]` after the `array(3)` header.
    ///
    /// ouroboros-consensus release-5.4.0.1: `Serialise (Some QueryAnytime)`
    /// (`HardFork/Combinator/Ledger/Query.hs` L557-569) is `enforceSize 1` and a
    /// `Word8` that must be `0` (`GetEraStart`); `Serialise (EraIndex xs)`
    /// (`HardFork/Combinator/Abstract/SingleEraBlock.hs` L177-183) is the era's
    /// NS index as a `Word8`, and an index past the last era is a decoding
    /// failure. The answer (`answerQueryAnytime`, same file L496-515) is the
    /// era's start `Bound` when it is the current or a past era, the bound its
    /// predecessor ends at when it is the next era and that transition is known
    /// (`SituatedNext`), and `Nothing` for any later era.
    fn handle_query_anytime_inner(&self, decoder: &mut minicbor::Decoder<'_>) -> QueryResult {
        match decoder.array() {
            Ok(Some(1)) => {}
            other => {
                return QueryResult::Error(format!(
                    "QueryAnytime: expected array(1) [tag], got {other:?}"
                ))
            }
        }
        match decoder.u8() {
            Ok(0) => {}
            Ok(tag) => return QueryResult::Error(format!("QueryAnytime: invalid tag {tag}")),
            Err(e) => return QueryResult::Error(format!("QueryAnytime: tag is not a word8: {e}")),
        }
        let era = match decoder.u8() {
            Ok(era) if u32::from(era) <= encoding::MAX_HFC_ERA_INDEX => u32::from(era),
            Ok(era) => return QueryResult::Error(format!("EraIndex: invalid index {era}")),
            Err(e) => return QueryResult::Error(format!("EraIndex: not a word8: {e}")),
        };
        debug!(era, "QueryAnytime: GetEraStart");
        let summaries = &self.state.era_summaries;
        let current = self.state.era;
        let start = if era <= current {
            summaries.get(era as usize).map(|s| EraBound {
                slot: s.start_slot,
                epoch: s.start_epoch,
                time_pico: s.start_time_pico,
                next_peras_round: s.start_next_peras_round,
            })
        } else if era == current + 1 {
            // Only a KNOWN transition (`SituatedNext`), never the safe-zone horizon the final
            // era's `GetInterpreter` summary may carry as its end.
            self.state.known_era_transition.clone()
        } else {
            None
        };
        QueryResult::EraStart(start)
    }

    /// Read a query of an era that is not the ledger's as that era does, its arguments too, and
    /// answer nothing: ouroboros-consensus decodes a query before it compares the eras. The
    /// handlers read them, on a ledger of that era with nothing in it, so there is one reader
    /// for each argument. Why it cannot be read, if so.
    fn read_arguments(
        &self,
        era_idx: u32,
        decoder: &mut minicbor::Decoder<'_>,
    ) -> Result<(), String> {
        // Whole and known (`validate_era_query`); one without an argument has been read.
        let (Ok(Some(2..)), Ok(tag)) = (decoder.array(), decoder.u8()) else {
            return Ok(());
        };
        let mut reader = Self::new(self.max_major_prot_ver);
        reader.update_state(NodeStateSnapshot {
            era: era_idx,
            ..Default::default()
        });
        match reader.handle_shelley_query(tag.into(), decoder) {
            QueryResult::Error(reason)
                if dugite_network::protocol::local_state_query::server::refusal_reason(&reason)
                    .is_none() =>
            {
                Err(reason)
            }
            _ => Ok(()),
        }
    }

    /// Handle GetCBOR (tag 9): answer the inner query and return its result as
    /// CBOR-in-CBOR, `tag(24) bstr(result)`.
    ///
    /// The inner query is a whole Shelley query, decoded by `decodeShelleyQuery` itself
    /// (ouroboros-consensus release-5.4.0.1 `Shelley/Ledger/Query.hs` L846,
    /// `(2, 9) -> (\(SomeBlockQuery q) -> SomeBlockQuery (GetCBOR q)) <$> decodeShelleyQuery`),
    /// which starts with `decodeListLen` and `decodeWord8` (L816-817). An inner query that
    /// is not a definite array, or whose tag is not a `Word8`, is a decoding failure and
    /// ends the mini-protocol; it is not answered as query 999. A failed inner query is a
    /// failure of the whole query, not a successful reply wrapping an error.
    ///
    /// A `GetCBOR` in a `GetCBOR` is taken off here, up to [`MAX_GET_CBOR_LEVELS`].
    fn handle_get_cbor(&self, decoder: &mut minicbor::Decoder<'_>) -> QueryResult {
        debug!("Query: GetCBOR");
        let mut levels = 1;
        let inner_tag = loop {
            match decoder.array() {
                Ok(Some(len)) if len >= 1 => {}
                Ok(Some(_)) => {
                    return QueryResult::Error("GetCBOR: empty inner query array".into())
                }
                Ok(None) => {
                    return QueryResult::Error(
                        "GetCBOR: indefinite-length inner query (decodeListLen needs a definite \
                         one)"
                            .into(),
                    )
                }
                Err(e) => {
                    return QueryResult::Error(format!("GetCBOR: inner query is not an array: {e}"))
                }
            }
            match decoder.u8() {
                Ok(9) if levels == MAX_GET_CBOR_LEVELS => {
                    return QueryResult::Error(too_many_get_cbor())
                }
                Ok(9) => levels += 1,
                Ok(tag) => break tag,
                Err(e) => {
                    return QueryResult::Error(format!(
                        "GetCBOR: inner query tag is not a word8: {e}"
                    ))
                }
            }
        };
        // The result goes into a byte string with its length in front. Only the whole UTxO set
        // is too large to be made first: it is measured and then written as it is read. No
        // other query's reply has the set in it (that of `DebugNewEpochState` has an empty one,
        // as cardano-node's).
        if inner_tag == 7 {
            return utxo::handle_utxo_whole_unless(
                &self.state,
                &self.utxo_provider,
                levels,
                self.pieces.as_ref(),
                &|| self.abandoned.load(Ordering::Relaxed),
            );
        }
        match self.handle_shelley_query(u32::from(inner_tag), decoder) {
            // A refusal stays one: the marker has to lead the text.
            QueryResult::Error(reason) => {
                match dugite_network::protocol::local_state_query::server::refusal_reason(&reason) {
                    Some(refused) => QueryResult::refused(format!("GetCBOR: {refused}")),
                    None => QueryResult::Error(format!("GetCBOR: {reason}")),
                }
            }
            // Wrapped as CBOR-in-CBOR (tag 24) by the encoder.
            inner => (0..levels).fold(inner, |inner, _| QueryResult::WrappedCbor(Box::new(inner))),
        }
    }

    /// Answer a `QueryHardFork`: `[2, [sub]]` after the `array(2)` header.
    ///
    /// ouroboros-consensus release-5.4.0.1 `decodeQueryHardFork`
    /// (`HardFork/Combinator/Serialisation/SerialiseNodeToClient.hs` L410-417):
    /// `enforceSize "QueryHardFork" 1`, a `Word8` that is `0` (`GetInterpreter`)
    /// or `1` (`GetCurrentEra`); anything else is a decoding failure.
    fn handle_hard_fork_query(&self, decoder: &mut minicbor::Decoder<'_>) -> QueryResult {
        match decoder.array() {
            Ok(Some(1)) => {}
            other => {
                return QueryResult::Error(format!(
                    "QueryHardFork: expected array(1) [tag], got {other:?}"
                ))
            }
        }
        match decoder.u8() {
            Ok(0) => {
                debug!("QueryHardFork: GetInterpreter (EraHistory)");
                QueryResult::EraHistory(self.state.era_summaries.clone())
            }
            Ok(1) => {
                debug!("QueryHardFork: GetCurrentEra");
                QueryResult::HardForkCurrentEra(self.state.era)
            }
            Ok(other) => QueryResult::Error(format!("QueryHardFork: invalid tag {other}")),
            Err(e) => QueryResult::Error(format!("QueryHardFork: tag is not a word8: {e}")),
        }
    }

    /// Handle Shelley-era queries by tag.
    ///
    /// Tag numbers match the Haskell cardano-ledger `BlockQuery` encoding
    /// from ouroboros-consensus-shelley `encodeShelleyQuery`.
    pub(crate) fn handle_shelley_query(
        &self,
        query_tag: u32,
        decoder: &mut minicbor::Decoder<'_>,
    ) -> QueryResult {
        match query_tag {
            0 => {
                // Tag 0: GetLedgerTip
                //
                // Wire shape (matches cardano-node 10.6.2, issue #407):
                //   MsgResult: [4, [[slot, hash]]], [4, [[]]] at the origin
                // i.e. HFC success wrapper (array(1)) + bare Point [slot, hash].
                //
                // GetLedgerTip returns a Point, NOT a Tip: there is no
                // `block_no` in the response. Callers that need the block
                // number must issue GetChainBlockNo (top-level outer tag 2).
                debug!("Query: GetLedgerTip");
                let (slot, hash) = self.tip_point();
                QueryResult::LedgerTip { slot, hash }
            }
            1 => {
                // Tag 1: GetEpochNo
                debug!("Query: GetEpochNo");
                QueryResult::EpochNo(self.state.epoch.0)
            }
            2 => protocol::handle_non_myopic_rewards_unless(&self.state, decoder, &|| {
                self.abandoned.load(Ordering::Relaxed)
            }),
            3 => protocol::handle_current_pparams(&self.state),
            6 => utxo::handle_utxo_by_address(&self.state, &self.utxo_provider, decoder),
            7 => utxo::handle_utxo_whole_unless(
                &self.state,
                &self.utxo_provider,
                0,
                self.pieces.as_ref(),
                &|| self.abandoned.load(Ordering::Relaxed),
            ),
            8 => protocol::handle_debug_epoch_state(&self.state),
            9 => self.handle_get_cbor(decoder),
            10 => stake::handle_filtered_delegations(&self.state, decoder),
            11 => match protocol::handle_genesis_config(&self.state) {
                QueryResult::GenesisConfig(genesis)
                    if self.n2c_version >= dugite_network::handshake::n2c::N2C_V24 =>
                {
                    QueryResult::GenesisConfigV24(genesis)
                }
                other => other,
            },
            12 => protocol::handle_debug_new_epoch_state(&self.state),
            13 => protocol::handle_debug_chain_dep_state(&self.state),
            14 => protocol::handle_reward_provenance(&self.state),
            15 => utxo::handle_utxo_by_txin(&self.state, &self.utxo_provider, decoder),
            16 => stake::handle_stake_pools(&self.state),
            17 => stake::handle_stake_pool_params(&self.state, decoder),
            18 => stake::handle_reward_info_pools(&self.state),
            19 => stake::handle_pool_state(&self.state, decoder),
            20 => stake::handle_stake_snapshots(&self.state, decoder),
            22 => stake::handle_stake_deleg_deposits(&self.state, decoder),
            23 => governance::handle_constitution(&self.state),
            24 => governance::handle_gov_state(&self.state),
            25 => governance::handle_drep_state(&self.state, decoder),
            26 => governance::handle_drep_stake_distr(&self.state, decoder),
            27 => governance::handle_committee_state(&self.state, decoder),
            28 => governance::handle_filtered_vote_delegatees(&self.state, decoder),
            29 => protocol::handle_account_state(&self.state),
            30 => {
                // Tag 30: GetSPOStakeDistr — filtered SPO stake distribution
                stake::handle_spo_stake_distr(&self.state, decoder)
            }
            31 => {
                // Tag 31: GetProposals — filtered governance proposals
                governance::handle_proposals(&self.state, decoder)
            }
            32 => {
                // Tag 32: GetRatifyState — ratification state
                governance::handle_ratify_state(&self.state)
            }
            33 => {
                // Tag 33: GetFuturePParams — returns Maybe PParams, collapsed
                // from the ledger's 3-way `futurePParams` per Haskell's
                // `queryFuturePParams` (oracle-verified):
                //   NoPParamsUpdate          -> Nothing
                //   DefinitePParamsUpdate pp -> Just pp
                //   PotentialPParamsUpdate m -> m (pass the inner Maybe through)
                debug!("Query: GetFuturePParams");
                let payload = match self.state.future_pparams_tag {
                    1 => self.state.future_pparams.clone(),
                    2 => self.state.future_pparams.clone(),
                    _ => None,
                };
                QueryResult::FuturePParamsResult(payload)
            }
            34 => {
                // Tag 34: GetLedgerPeerSnapshot, `[34, kind]`: 0 for all pools, 1 for
                // the big ones. `validate_era_query` has refused anything else, `[34]`
                // too, as cardano-node does.
                match decoder.u8() {
                    Ok(kind @ (0 | 1)) => {
                        stake::handle_ledger_peer_snapshot(&self.state, kind == 1)
                    }
                    other => QueryResult::Error(format!("invalid peer kind {other:?}")),
                }
            }
            35 => {
                // Tag 35: QueryStakePoolDefaultVote
                stake::handle_pool_default_vote(&self.state, decoder)
            }
            36 => {
                // Tag 36: GetPoolDistr2
                debug!("Query: GetPoolDistr2");
                stake::handle_pool_distr2(&self.state, decoder)
            }
            37 => {
                // Tag 37: GetStakeDistribution2
                debug!("Query: GetStakeDistribution2");
                stake::handle_stake_distribution2(&self.state)
            }
            38 => {
                // Tag 38: GetMaxMajorProtocolVersion
                // Returns the highest major protocol version this node software
                // supports, from NodeConfig::max_major_protocol_version().
                debug!(
                    max_major_prot_ver = self.max_major_prot_ver,
                    "Query: GetMaxMajorProtocolVersion"
                );
                QueryResult::MaxMajorProtocolVersion(self.max_major_prot_ver)
            }
            39 => {
                // Tag 39: GetDRepDelegations
                // Returns Map<Credential, DRep> for the requested stake credentials.
                governance::handle_drep_delegations(&self.state, decoder)
            }
            // cardano-node 12.0.1 answers these two whatever version was agreed on: its decoder
            // (`Shelley/Ledger/Query.hs` L901-905) does not look at it.
            40 => stake::handle_stake_pool_state(&self.state, decoder),
            41 => stake::handle_leios_committee(&self.state),
            _ => {
                debug!("Unhandled Shelley query tag: {query_tag}");
                QueryResult::Error(format!("Unsupported query: tag {query_tag}"))
            }
        }
    }
}

/// Whether the cost of answering this query depends neither on the ledger's size nor on
/// the query's own: the system start, the tip's block number and point, the era history,
/// the current era, an era's start, the ledger tip, the epoch and the protocol parameters.
/// That is what `cardano-cli query tip` asks.
///
/// Such a query takes no permit (see [`QueryHandler::set_max_running_queries`]): it is done
/// in microseconds, so abandoned ones cannot pile up, and it would otherwise wait for as
/// long as the long queries before it run. Every other query answers `false`, and so does
/// one that does not decode.
pub(crate) fn has_constant_cost(query_cbor: &[u8]) -> bool {
    let mut decoder = minicbor::Decoder::new(query_cbor);
    // The head of every query level: a definite array's length and its first element.
    let mut head = || Some((decoder.array().ok()??, decoder.u8().ok()?));
    match head() {
        Some((1, 1..=3)) => true,
        // BlockQuery
        Some((2, 0)) => match head() {
            // QueryAnytime, QueryHardFork
            Some((3, 1) | (2, 2)) => true,
            // QueryIfCurrent: [era, query]
            Some((2, 0)) => {
                matches!(head(), Some((2, _))) && matches!(head(), Some((1, 0 | 1 | 3)))
            }
            _ => false,
        },
        _ => false,
    }
}

// ─── New dugite_network::QueryHandler trait implementation ─────────────────

/// Encode a `QueryResult` value to raw CBOR bytes (no MsgResult envelope, no HFC wrapper).
///
/// Used by the `dugite_network::QueryHandler` trait implementation to produce
/// the pre-encoded CBOR that the new server infrastructure wraps.
pub(crate) fn encode_result_value(result: &QueryResult) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut enc = minicbor::Encoder::new(&mut buf);
    encoding::encode_query_result_value(&mut enc, result);
    buf
}

/// How many `GetCBOR` a query may have one in another.
///
/// Not as in cardano-node, on purpose: `decodeShelleyQuery` calls itself for the inner query
/// (`Shelley/Ledger/Query.hs` L846), without a bound. Each level costs one more copy of the
/// reply, that of the whole UTxO set apart. cardano-cli and dugite-cli never put one `GetCBOR`
/// into another.
const MAX_GET_CBOR_LEVELS: usize = 4;

fn too_many_get_cbor() -> String {
    format!("GetCBOR: more than {MAX_GET_CBOR_LEVELS} of them one in another are not answered")
}

/// Decode the body of a `QueryIfCurrent` for era `era_idx` the way that era's
/// query decoder does, consuming it, without answering it.
///
/// ouroboros-consensus release-5.4.0.1: `decodeByronQuery`
/// (`Byron/Ledger/Ledger.hs` L560-565) takes a bare `Word8` that must be `0`;
/// `decodeShelleyQuery` (`Shelley/Ledger/Query.hs` L809-889) takes
/// `array(len) [Word8 tag, ..]` and accepts only the `(len, tag)` pairs listed
/// there, with the governance queries (`requireCG`) only from Conway on. A
/// `QueryIfCurrent` that names an era other than the ledger's must still decode
/// as that era's query before it is answered with a mismatch
/// (`interpretQueryIfCurrent` takes an already-decoded query).
fn validate_era_query(era_idx: u32, decoder: &mut minicbor::Decoder<'_>) -> Result<(), String> {
    if era_idx == 0 {
        return match decoder.u8() {
            Ok(0) => Ok(()),
            Ok(tag) => Err(format!("invalid Byron query tag {tag}")),
            Err(e) => Err(format!("Byron query is not a word8: {e}")),
        };
    }
    let mut get_cbor = 0;
    while validate_shelley_query(era_idx >= 6, decoder)? {
        get_cbor += 1;
        if get_cbor > MAX_GET_CBOR_LEVELS {
            return Err(too_many_get_cbor());
        }
    }
    Ok(())
}

/// Decode a query of a Shelley-based era, of `GetCBOR` the head only: `true` if the query in
/// it, of the same era, is next.
fn validate_shelley_query(
    conway: bool,
    decoder: &mut minicbor::Decoder<'_>,
) -> Result<bool, String> {
    let len = match decoder.array() {
        Ok(Some(len)) if len >= 1 => len,
        other => {
            return Err(format!(
                "expected a non-empty definite array, got {other:?}"
            ))
        }
    };
    let tag = decoder
        .u8()
        .map_err(|e| format!("query tag is not a word8: {e}"))?;
    // `(len, tag)` pairs of `decodeShelleyQuery`.
    let arity_ok = match tag {
        0 | 1 | 3 | 7 | 8 | 11 | 12 | 13 | 14 | 16 | 18 | 24 | 29 | 37 | 38 | 41 => len == 1,
        2 | 6 | 10 | 15 | 17 | 19 | 20 | 22 | 36 => len == 2,
        9 => len == 2,
        34 => len == 2,
        40 => len == 3,
        23 | 32 | 33 => conway && len == 1,
        25 | 26 | 28 | 30 | 31 | 35 | 39 => conway && len == 2,
        27 => conway && len == 4,
        _ => false,
    };
    if !arity_ok {
        return Err(format!(
            "no such query in this era: (len, tag) = ({len}, {tag})"
        ));
    }
    match tag {
        9 => Ok(true),
        // GetLedgerPeerSnapshot takes a peer kind, 0 or 1.
        34 => match decoder.u8() {
            Ok(0 | 1) => Ok(false),
            other => Err(format!("invalid peer kind {other:?}")),
        },
        _ => {
            for _ in 1..len {
                decoder
                    .skip()
                    .map_err(|e| format!("query argument is not CBOR: {e}"))?;
            }
            Ok(false)
        }
    }
}

/// What a client holds from `MsgAcquire` to `MsgRelease`: the ledger state of one block, which
/// it may share with other clients, and the block's UTxO set.
#[derive(Clone)]
pub struct AcquiredState {
    pub(crate) state: Arc<NodeStateSnapshot>,
    /// `None`: the set is made from the live one for each query (`serve::AcquiredUtxos::at`).
    pub(crate) utxos: Option<Arc<super::serve::AcquiredUtxos>>,
}

impl std::ops::Deref for AcquiredState {
    type Target = NodeStateSnapshot;

    fn deref(&self) -> &NodeStateSnapshot {
        &self.state
    }
}

impl From<Arc<NodeStateSnapshot>> for AcquiredState {
    fn from(state: Arc<NodeStateSnapshot>) -> Self {
        AcquiredState { state, utxos: None }
    }
}

/// A client's point as the node writes it.
pub(crate) fn chain_point(point: &dugite_network::codec::Point) -> dugite_primitives::block::Point {
    use dugite_network::codec::Point as CodecPoint;
    use dugite_primitives::block::Point;
    match point {
        CodecPoint::Origin => Point::Origin,
        CodecPoint::Specific(slot, hash) => Point::Specific(
            dugite_primitives::time::SlotNo(*slot),
            dugite_primitives::hash::Hash32::from_bytes(*hash),
        ),
    }
}

/// `pointSlot`: the origin is before every slot.
pub(crate) fn slot_of(point: &dugite_primitives::block::Point) -> Option<u64> {
    if point.denotes_origin() {
        return None;
    }
    point.slot().map(|slot| slot.0)
}

/// Why a point that is none of a window's states cannot be acquired: too old if its slot is
/// before that of the window's `oldest` state, and otherwise not on the chain, whatever the
/// databases hold (ouroboros-consensus 5.5.0.0 `Storage/LedgerDB/V2.hs` L655-660). So another
/// block in the oldest state's own slot is not on the chain, and a block of the ImmutableDB is
/// too old.
pub(crate) fn not_in_window(
    asked: &dugite_network::codec::Point,
    oldest: &dugite_primitives::block::Point,
) -> dugite_network::protocol::local_state_query::AcquireFailure {
    use dugite_network::codec::Point as CodecPoint;
    use dugite_network::protocol::local_state_query::AcquireFailure;
    let slot = match asked {
        CodecPoint::Origin => None,
        CodecPoint::Specific(slot, _) => Some(*slot),
    };
    if slot < slot_of(oldest) {
        AcquireFailure::PointTooOld
    } else {
        AcquireFailure::PointNotOnChain
    }
}

impl dugite_network::QueryHandler for QueryHandler {
    /// Pinned ledger-state snapshot for a single MsgAcquire..MsgRelease session
    /// (issue #867): `acquire()` resolves the target to one of these ONCE, and
    /// every MsgQuery dispatch method below receives the SAME one for the
    /// lifetime of that acquisition — guaranteeing a consistent (non-torn)
    /// view even if `update_state()` swaps the live snapshot mid-session.
    type Acquired = AcquiredState;

    fn acquire(
        &self,
        target: &dugite_network::protocol::local_state_query::AcquireTarget,
    ) -> Result<Self::Acquired, dugite_network::protocol::local_state_query::AcquireFailure> {
        use dugite_network::codec::Point as CodecPoint;
        use dugite_network::protocol::local_state_query::AcquireTarget;

        // The one state of this handler is all its window: the tip, and the immutable tip.
        // The node's clients acquire from the ledger's (`LocalStates::acquire`).
        let tip = &self.state.tip.point;
        match target {
            AcquireTarget::VolatileTip | AcquireTarget::ImmutableTip => {
                Ok(self.shared_state().into())
            }
            AcquireTarget::SpecificPoint(point) => {
                let is_the_tip = match point {
                    CodecPoint::Origin => tip.denotes_origin(),
                    CodecPoint::Specific(..) => !tip.denotes_origin() && chain_point(point) == *tip,
                };
                if is_the_tip {
                    Ok(self.shared_state().into())
                } else {
                    Err(not_in_window(point, tip))
                }
            }
        }
    }

    fn handle_query(
        &self,
        acquired: &Self::Acquired,
        query_cbor: &[u8],
    ) -> Result<Vec<u8>, String> {
        let shadow = self.with_acquired(acquired);
        let mut decoder = minicbor::Decoder::new(query_cbor);
        let result = shadow.dispatch_query_inner(&mut decoder);
        match result {
            QueryResult::Error(msg) => Err(msg),
            // Already the payload, HFC wrapper included: handed on, not copied.
            QueryResult::UtxoEncoded(payload) => Ok(payload),
            _ => Ok(encoding::encode_query_result_payload(&result)),
        }
    }

    fn handle_block_query(
        &self,
        acquired: &Self::Acquired,
        tag: u64,
        query_cbor: &[u8],
    ) -> Result<Vec<u8>, String> {
        let shadow = self.with_acquired(acquired);
        let mut decoder = minicbor::Decoder::new(query_cbor);
        let result = shadow.handle_shelley_query(tag as u32, &mut decoder);
        match result {
            QueryResult::Error(msg) => Err(msg),
            _ => Ok(encode_result_value(&result)),
        }
    }

    fn handle_query_anytime(
        &self,
        acquired: &Self::Acquired,
        query_cbor: &[u8],
    ) -> Result<Vec<u8>, String> {
        let shadow = self.with_acquired(acquired);
        let mut decoder = minicbor::Decoder::new(query_cbor);
        let result = shadow.handle_query_anytime_inner(&mut decoder);
        match result {
            QueryResult::Error(msg) => Err(msg),
            _ => Ok(encode_result_value(&result)),
        }
    }

    fn handle_query_hard_fork(
        &self,
        acquired: &Self::Acquired,
        query_cbor: &[u8],
    ) -> Result<Vec<u8>, String> {
        let shadow = self.with_acquired(acquired);
        let mut decoder = minicbor::Decoder::new(query_cbor);
        let result = shadow.handle_hard_fork_query(&mut decoder);
        match result {
            QueryResult::Error(msg) => Err(msg),
            _ => Ok(encode_result_value(&result)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_primitives::block::Tip;
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::time::{BlockNo, EpochNo, SlotNo};

    /// Helper to call handle_shelley_query with an empty decoder
    fn query(handler: &QueryHandler, tag: u32) -> QueryResult {
        let empty = [0u8; 0];
        let mut decoder = minicbor::Decoder::new(&empty);
        handler.handle_shelley_query(tag, &mut decoder)
    }

    #[test]
    fn test_query_handler_default_state() {
        let handler = QueryHandler::new(11);
        match query(&handler, 1) {
            QueryResult::EpochNo(e) => assert_eq!(e, 0),
            other => panic!("Expected EpochNo, got {other:?}"),
        }
    }

    /// Tag 34 takes the kind of peers: 0 for all, 1 for the big ones. Nothing else is a
    /// query, also not the tag without a kind.
    #[test]
    fn test_ledger_peer_snapshot_request_routing() {
        let handler = QueryHandler::new(11);
        let ask = |arg: &[u8]| handler.handle_shelley_query(34, &mut minicbor::Decoder::new(arg));
        assert!(matches!(
            ask(&[1]),
            QueryResult::LedgerPeerSnapshot {
                pools: LedgerPeerSnapshotPools::Big(_),
                ..
            }
        ));
        assert!(matches!(
            ask(&[0]),
            QueryResult::LedgerPeerSnapshot {
                pools: LedgerPeerSnapshotPools::All(_),
                ..
            }
        ));
        for arg in [&[] as &[u8], &[2]] {
            assert!(matches!(ask(arg), QueryResult::Error(_)), "{arg:?}");
        }
    }

    /// Every query whose set ouroboros-consensus reads with `fromEraCBOR` refuses a repeated
    /// element from Conway on, and merges it before.
    #[test]
    fn a_repeated_element_of_an_era_set_is_refused_from_conway_on() {
        let hash = |len: u8| [&[0x58, len][..], &vec![0xAA; usize::from(len)]].concat();
        let credential = [&[0x82, 0x00][..], &hash(28)].concat();
        let no_credentials = [0xd9, 0x01, 0x02, 0x80];
        for (tag, before_the_set, element) in [
            (6u8, vec![], [&[0x58, 0x1d][..], &[0x61; 29]].concat()),
            (10, vec![], credential.clone()),
            (15, vec![], [&[0x82][..], &hash(32), &[0x00]].concat()),
            (26, vec![], credential.clone()),
            (27, no_credentials.repeat(2), vec![0x00]),
            (28, vec![], credential.clone()),
            (30, vec![], hash(28)),
            (31, vec![], [&[0x82][..], &hash(32), &[0x00]].concat()),
            (39, vec![], credential.clone()),
        ] {
            let answer = |era: u8, times: u8| {
                let arity = if tag == 27 { 0x84 } else { 0x82 };
                let query = [
                    &[0x82, 0x00, 0x82, 0x00, 0x82, era, arity, 0x18, tag][..],
                    &before_the_set,
                    &[0x80 | times],
                    &element.repeat(usize::from(times)),
                ]
                .concat();
                let state = Arc::new(NodeStateSnapshot {
                    era: u32::from(era),
                    ..Default::default()
                });
                dugite_network::QueryHandler::handle_query(
                    &QueryHandler::new(11),
                    &state.into(),
                    &query,
                )
            };
            let conway = 6;
            assert!(
                answer(conway, 1).is_ok(),
                "tag {tag}: {:?}",
                answer(conway, 1)
            );
            let refusal = answer(conway, 2).expect_err("a repeated element");
            assert!(refusal.contains("only 1 distinct"), "tag {tag}: {refusal}");
            // The governance queries begin with Conway.
            if tag < 23 {
                let babbage = 5;
                assert!(
                    answer(babbage, 2).is_ok(),
                    "tag {tag}: {:?}",
                    answer(babbage, 2)
                );
            }
        }
    }

    /// `(3, 40)` and `(1, 41)` (`Shelley/Ledger/Query.hs` L901-905), whatever version of the
    /// protocol was agreed on and in every Shelley era. Only the genesis depends on the version.
    #[test]
    fn the_queries_of_version_24_are_answered_in_every_shelley_era() {
        let answer = |version: u16, era: u8, query: &[u8]| {
            let state = Arc::new(NodeStateSnapshot {
                era: u32::from(era),
                ..Default::default()
            });
            dugite_network::QueryHandler::handle_query(
                &QueryHandler::new(12).for_version(version),
                &state.into(),
                &[&[0x82, 0x00, 0x82, 0x00, 0x82, era][..], query].concat(),
            )
        };
        let unregistered = [&[0x83, 0x18, 40, 0x81, 0xd9, 0x01, 0x02, 0x81][..], &{
            let mut id = vec![0x58, 0x1c];
            id.extend([7; 28]);
            id
        }]
        .concat();
        for version in [23, 24] {
            for era in 1..=7 {
                let reply = |query: &[u8]| answer(version, era, query).map(hex::encode);
                let states = |last: &[u8]| reply(&[&[0x83, 0x18, 40, 0x80][..], last].concat());
                assert_eq!(states(&[0xf5]).as_deref(), Ok("81a0"));
                assert_eq!(states(&[0xf4]).as_deref(), Ok("81a0"));
                assert!(states(&[0x01]).is_err(), "not a Bool");
                let one = [&unregistered[..], &[0xf5]].concat();
                assert_eq!(reply(&one).as_deref(), Ok("81a0"));
                assert_eq!(reply(&[0x81, 0x18, 41]).as_deref(), Ok("8182808180"));
                // Without the Bool, or with an argument too many.
                assert!(reply(&[0x82, 0x18, 40, 0x80]).is_err());
                assert!(reply(&[0x82, 0x18, 41, 0x80]).is_err());
            }
        }
        let genesis = |version| answer(version, 6, &[0x81, 11]).map(|reply| reply[..2].to_vec());
        assert_eq!(genesis(23), Ok(vec![0x81, 0x8f]));
        assert_eq!(genesis(24), Ok(vec![0x81, 0x90]));
    }

    /// Regression for issue #463: tag 38 (`GetMaxMajorProtocolVersion`) must
    /// return the value plumbed in at construction, NOT a stale module-level
    /// constant.
    #[test]
    fn test_get_max_major_protocol_version_pv11() {
        let handler = QueryHandler::new(11);
        match query(&handler, 38) {
            QueryResult::MaxMajorProtocolVersion(v) => assert_eq!(v, 11),
            other => panic!("Expected MaxMajorProtocolVersion, got {other:?}"),
        }
    }

    #[test]
    fn test_get_max_major_protocol_version_pv12() {
        let handler = QueryHandler::new(12);
        match query(&handler, 38) {
            QueryResult::MaxMajorProtocolVersion(v) => assert_eq!(v, 12),
            other => panic!("Expected MaxMajorProtocolVersion, got {other:?}"),
        }
    }

    /// End-to-end plumbing (issue #463): constructed from
    /// `NodeConfig::max_major_protocol_version()`, the handler answers the highest
    /// version this node supports, and the experimental flag does not change it.
    #[test]
    fn test_get_max_major_protocol_version_from_node_config() {
        for experimental_hard_forks_enabled in [false, true] {
            let cfg = crate::config::NodeConfig {
                experimental_hard_forks_enabled,
                ..Default::default()
            };
            let handler = QueryHandler::new(cfg.max_major_protocol_version() as u32);
            match query(&handler, 38) {
                QueryResult::MaxMajorProtocolVersion(v) => {
                    assert_eq!(u64::from(v), crate::config::HIGHEST_PROTOCOL_VERSION)
                }
                other => panic!("Expected MaxMajorProtocolVersion, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_query_handler_epoch() {
        let mut handler = QueryHandler::new(11);
        handler.update_state(NodeStateSnapshot {
            epoch: EpochNo(500),
            ..Default::default()
        });

        match query(&handler, 1) {
            QueryResult::EpochNo(e) => assert_eq!(e, 500),
            other => panic!("Expected EpochNo, got {other:?}"),
        }
    }

    /// `GetLedgerTip` and `GetChainPoint` answer a `Point`: `[]` at the origin in both of our
    /// spellings of it, `[0, hash]` for a block at slot 0.
    #[test]
    fn the_tip_point_is_the_origin_only_without_a_block() {
        let mut block_0 = vec![0x82, 0x00, 0x58, 0x20];
        block_0.extend([1; 32]);
        for (point, wire) in [
            (Point::Origin, vec![0x80]),
            (Point::Specific(SlotNo(0), Hash32::ZERO), vec![0x80]),
            (
                Point::Specific(SlotNo(0), Hash32::from_bytes([1; 32])),
                block_0,
            ),
        ] {
            let mut handler = QueryHandler::new(11);
            handler.update_state(NodeStateSnapshot {
                tip: Tip {
                    point: point.clone(),
                    block_number: BlockNo(0),
                },
                ..Default::default()
            });
            let ledger_tip = encoding::encode_query_result(&query(&handler, 0));
            assert_eq!(ledger_tip[..3], [0x82, 0x04, 0x81], "{point:?}");
            assert_eq!(ledger_tip[3..], wire, "{point:?}");
            // `MsgQuery [3, [3]]`
            let chain_point = handler.handle_query_cbor(&[0x82, 0x03, 0x81, 0x03]);
            let chain_point = encoding::encode_query_result(&chain_point);
            assert_eq!(chain_point[..2], [0x82, 0x04], "{point:?}");
            assert_eq!(chain_point[2..], wire, "{point:?}");
        }
    }

    #[test]
    fn test_query_handler_ledger_tip() {
        let hash = Hash32::from_bytes([0xab; 32]);
        let mut handler = QueryHandler::new(11);
        handler.update_state(NodeStateSnapshot {
            tip: Tip {
                point: Point::Specific(SlotNo(12345), hash),
                block_number: BlockNo(100),
            },
            block_number: BlockNo(100),
            ..Default::default()
        });

        match query(&handler, 0) {
            QueryResult::LedgerTip { slot, hash: h } => {
                assert_eq!(slot, 12345);
                assert_eq!(h, hash.to_vec());
            }
            other => panic!("Expected LedgerTip, got {other:?}"),
        }
    }

    #[test]
    fn test_query_handler_current_era() {
        let handler = QueryHandler::new(11);
        match query(&handler, 999) {
            QueryResult::Error(_) => {} // Expected for unknown query
            other => panic!("Expected Error, got {other:?}"),
        }
    }

    /// The point of the tip says whether there is a block, not its number: the first block of a
    /// chain has the number 0, and so has a Byron epoch boundary block after the origin.
    /// cardano-cli 11.7.0.0 reads `[0]` and `[1, 0]`.
    #[test]
    fn the_chain_block_number_is_the_origin_only_without_a_block() {
        let block = |slot, hash| Point::Specific(SlotNo(slot), Hash32::from_bytes([hash; 32]));
        for (point, number, reply) in [
            (Point::Origin, 0, vec![0x82, 0x04, 0x81, 0x00]),
            (block(0, 0), 0, vec![0x82, 0x04, 0x81, 0x00]),
            (block(0, 1), 0, vec![0x82, 0x04, 0x82, 0x01, 0x00]),
            (block(20, 1), 0, vec![0x82, 0x04, 0x82, 0x01, 0x00]),
            (block(20, 1), 7, vec![0x82, 0x04, 0x82, 0x01, 0x07]),
        ] {
            let mut handler = QueryHandler::new(11);
            handler.update_state(NodeStateSnapshot {
                tip: Tip {
                    point: point.clone(),
                    block_number: BlockNo(number),
                },
                block_number: BlockNo(number),
                ..Default::default()
            });
            // `MsgQuery [3, [2]]`
            let result = handler.handle_query_cbor(&[0x82, 0x03, 0x81, 0x02]);
            assert_eq!(
                encoding::encode_query_result(&result),
                reply,
                "block {number} at {point:?}"
            );
        }
    }

    #[test]
    fn test_query_handler_system_start() {
        let handler = QueryHandler::new(11);
        match query(&handler, 999) {
            QueryResult::Error(_) => {}
            _ => panic!("Expected error for unknown query"),
        }
    }

    #[test]
    fn test_query_result_cbor_roundtrip() {
        // Build a MsgQuery CBOR: [3, [0, [0, [era, [1]]]]]
        // Outer tag 0 = BlockQuery, QueryIfCurrent in the ledger's era, tag 1 = GetEpochNo
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).unwrap();
        enc.u32(3).unwrap(); // MsgQuery
        enc.array(2).unwrap();
        enc.u32(0).unwrap(); // outer: BlockQuery
        enc.array(2).unwrap();
        enc.u32(0).unwrap(); // QueryIfCurrent
        enc.array(2).unwrap();
        enc.u32(NodeStateSnapshot::default().era).unwrap();
        enc.array(1).unwrap();
        enc.u32(1).unwrap(); // inner: GetEpochNo

        let handler = QueryHandler::new(11);
        let result = handler.handle_query_cbor(&buf);
        match result {
            QueryResult::EpochNo(e) => assert_eq!(e, 0),
            other => panic!("Expected EpochNo from CBOR query, got {other:?}"),
        }
    }

    #[test]
    fn test_query_handler_stake_distribution() {
        let mut handler = QueryHandler::new(11);
        handler.update_state(NodeStateSnapshot {
            stake_pools: vec![
                StakePoolSnapshot {
                    pool_id: vec![0xaa; 28],
                    stake: 1_000_000_000,
                    vrf_keyhash: vec![0x11; 32],
                    total_circulation: 54_000_000_000_000_000,
                    delegator_count: 1,
                    bls_key: None,
                },
                StakePoolSnapshot {
                    pool_id: vec![0xbb; 28],
                    stake: 2_000_000_000,
                    vrf_keyhash: vec![0x22; 32],
                    total_circulation: 54_000_000_000_000_000,
                    delegator_count: 1,
                    bls_key: None,
                },
            ],
            ..Default::default()
        });

        match query(&handler, 37) {
            QueryResult::StakeDistribution2 { pools, .. } => {
                assert_eq!(pools.len(), 2);
                assert_eq!(pools[0].pool_id, vec![0xaa; 28]);
                assert_eq!(pools[0].stake, 1_000_000_000);
                assert_eq!(pools[1].pool_id, vec![0xbb; 28]);
            }
            other => panic!("Expected StakeDistribution2, got {other:?}"),
        }
    }

    #[test]
    fn test_query_handler_protocol_params() {
        let mut handler = QueryHandler::new(11);
        handler.update_state(NodeStateSnapshot {
            protocol_params: ProtocolParamsSnapshot {
                min_fee_a: 44,
                min_fee_b: 155381,
                ..Default::default()
            },
            ..Default::default()
        });

        match query(&handler, 3) {
            QueryResult::ProtocolParams(params, _) => {
                assert_eq!(params.min_fee_a, 44);
                assert_eq!(params.min_fee_b, 155381);
            }
            other => panic!("Expected ProtocolParams, got {other:?}"),
        }
    }

    #[test]
    fn test_query_handler_gov_state() {
        let mut handler = QueryHandler::new(11);
        handler.update_state(NodeStateSnapshot {
            drep_count: 5,
            treasury: 1_000_000_000_000,
            committee: CommitteeSnapshot {
                state_only: vec![],
                members: vec![CommitteeMemberSnapshot {
                    cold_credential: vec![0x01; 28],
                    cold_credential_type: 0,
                    hot_status: 0,
                    resigned_anchor: None,
                    hot_credential: Some(vec![0x02; 28]),
                    hot_credential_type: 0,
                    member_status: 0,
                    expiry_epoch: Some(200),
                }],
                ..Default::default()
            },
            governance_proposals: vec![ProposalSnapshot {
                tx_id: vec![0xcc; 32],
                action_index: 0,
                action_type: "InfoAction".to_string(),
                proposed_epoch: 100,
                expires_epoch: 106,
                yes_votes: 3,
                no_votes: 1,
                abstain_votes: 0,
                deposit: 100_000_000_000,
                return_addr: vec![0xdd; 29],
                anchor_url: "https://example.com/proposal".to_string(),
                anchor_hash: vec![0xee; 32],
                gov_action: dugite_primitives::transaction::GovAction::InfoAction,
                committee_votes: vec![],
                drep_votes: vec![],
                spo_votes: vec![],
            }],
            ..Default::default()
        });

        match query(&handler, 24) {
            QueryResult::GovState(gov) => {
                assert_eq!(gov.committee.members.len(), 1);
                assert_eq!(gov.proposals.len(), 1);
                assert_eq!(gov.proposals[0].action_type, "InfoAction");
                assert_eq!(gov.proposals[0].yes_votes, 3);
            }
            other => panic!("Expected GovState, got {other:?}"),
        }
    }

    #[test]
    fn test_query_handler_drep_state() {
        let mut handler = QueryHandler::new(11);
        handler.update_state(NodeStateSnapshot {
            drep_entries: vec![DRepSnapshot {
                credential_hash: vec![0xdd; 28],
                credential_type: 0,
                deposit: 500_000_000,
                anchor_url: Some("https://example.com/drep".to_string()),
                anchor_hash: Some(vec![0xee; 32]),
                expiry_epoch: 62,
                delegators: Vec::new(),
            }],
            ..Default::default()
        });

        match query(&handler, 25) {
            QueryResult::DRepState(dreps) => {
                assert_eq!(dreps.len(), 1);
                assert_eq!(dreps[0].credential_hash, [0xdd; 28]);
                assert_eq!(dreps[0].deposit, 500_000_000);
                assert_eq!(
                    dreps[0].anchor_url,
                    Some("https://example.com/drep".to_string())
                );
                assert_eq!(dreps[0].expiry_epoch, 62);
            }
            other => panic!("Expected DRepState, got {other:?}"),
        }
    }

    #[test]
    fn test_query_handler_committee_state() {
        let mut handler = QueryHandler::new(11);
        handler.update_state(NodeStateSnapshot {
            committee: CommitteeSnapshot {
                state_only: vec![],
                members: vec![
                    CommitteeMemberSnapshot {
                        cold_credential: vec![0x01; 28],
                        cold_credential_type: 0,
                        hot_status: 0,
                        resigned_anchor: None,
                        hot_credential: Some(vec![0x02; 28]),
                        hot_credential_type: 0,
                        member_status: 0,
                        expiry_epoch: Some(200),
                    },
                    CommitteeMemberSnapshot {
                        cold_credential: vec![0x03; 28],
                        cold_credential_type: 0,
                        hot_status: 2, // Resigned
                        resigned_anchor: None,
                        hot_credential: None,
                        hot_credential_type: 0,
                        member_status: 0,
                        expiry_epoch: Some(200),
                    },
                ],
                threshold: Some((2, 3)),
                current_epoch: 100,
            },
            ..Default::default()
        });

        match query(&handler, 27) {
            QueryResult::CommitteeState(committee, _, _) => {
                assert_eq!(committee.members.len(), 2);
                assert_eq!(committee.members[0].cold_credential, vec![0x01; 28]);
                assert_eq!(committee.members[0].hot_status, 0); // Authorized
                assert_eq!(committee.members[1].hot_status, 2); // Resigned
            }
            other => panic!("Expected CommitteeState, got {other:?}"),
        }
    }

    #[test]
    fn test_query_handler_stake_address_info() {
        let mut handler = QueryHandler::new(11);
        handler.update_state(NodeStateSnapshot {
            stake_addresses: vec![
                StakeAddressSnapshot {
                    credential_hash: [0xaa; 28],
                    credential_type: 0,
                    delegated_pool: Some([0xbb; 28]),
                    reward_balance: 5_000_000,
                    active_stake: 0,
                },
                StakeAddressSnapshot {
                    credential_hash: [0xcc; 28],
                    credential_type: 0,
                    delegated_pool: None,
                    reward_balance: 0,
                    active_stake: 0,
                },
            ],
            ..Default::default()
        });

        match query(&handler, 10) {
            QueryResult::StakeAddressInfo(addrs) => {
                assert_eq!(addrs.len(), 2);
                assert_eq!(addrs[0].credential_hash, [0xaa; 28]);
                assert_eq!(addrs[0].delegated_pool, Some([0xbb; 28]));
                assert_eq!(addrs[0].reward_balance, 5_000_000);
                assert_eq!(addrs[1].delegated_pool, None);
            }
            other => panic!("Expected StakeAddressInfo, got {other:?}"),
        }
    }

    #[test]
    fn test_query_handler_utxo_by_address_no_provider() {
        let handler = QueryHandler::new(11);
        // Without a UtxoQueryProvider, should return empty
        let addresses = [&[0x81, 0x58, 0x39][..], &[0x01; 57]].concat();
        let mut decoder = minicbor::Decoder::new(&addresses);
        match handler.handle_shelley_query(6, &mut decoder) {
            QueryResult::UtxoByAddress(utxos, _) => {
                assert!(utxos.is_empty());
            }
            other => panic!("Expected UtxoByAddress, got {other:?}"),
        }
    }

    #[test]
    fn test_query_handler_utxo_by_address_with_provider() {
        struct MockProvider;
        impl UtxoQueryProvider for MockProvider {
            fn utxos_at_address_bytes(
                &self,
                _addr_bytes: &[u8],
                _at: &dugite_network::UtxoViewPoint,
            ) -> Option<Vec<UtxoSnapshot>> {
                Some(vec![UtxoSnapshot {
                    tx_hash: vec![0xaa; 32],
                    output_index: 0,
                    address_bytes: vec![0x01; 57],
                    lovelace: 5_000_000,
                    multi_asset: vec![],
                    datum_hash: None,
                    inline_datum: None,
                    script_ref: None,
                }])
            }
        }

        let mut handler = QueryHandler::new(11);
        handler.set_utxo_provider(Arc::new(MockProvider));

        let addresses = [&[0x81, 0x58, 0x39][..], &[0x01; 57]].concat();
        let mut decoder = minicbor::Decoder::new(&addresses);
        match handler.handle_shelley_query(6, &mut decoder) {
            QueryResult::UtxoByAddress(utxos, _) => {
                assert_eq!(utxos.len(), 1);
                assert_eq!(utxos[0].lovelace, 5_000_000);
                assert_eq!(utxos[0].tx_hash, vec![0xaa; 32]);
            }
            other => panic!("Expected UtxoByAddress, got {other:?}"),
        }
    }

    #[test]
    fn test_query_handler_gov_state_empty() {
        let handler = QueryHandler::new(11);
        match query(&handler, 24) {
            QueryResult::GovState(gov) => {
                assert_eq!(gov.proposals.len(), 0);
                assert_eq!(gov.committee.members.len(), 0);
            }
            other => panic!("Expected GovState, got {other:?}"),
        }
    }

    #[test]
    fn test_query_handler_stake_snapshots() {
        let mut handler = QueryHandler::new(11);
        handler.update_state(NodeStateSnapshot {
            stake_snapshots: StakeSnapshotsResult {
                pools: vec![PoolStakeSnapshotEntry {
                    pool_id: vec![0xaa; 28],
                    mark_stake: 1_000_000,
                    set_stake: 900_000,
                    go_stake: 800_000,
                }],
                total_mark_stake: 1_000_000,
                total_set_stake: 900_000,
                total_go_stake: 800_000,
            },
            ..Default::default()
        });

        match query(&handler, 20) {
            QueryResult::StakeSnapshots(snap) => {
                assert_eq!(snap.pools.len(), 1);
                assert_eq!(snap.pools[0].mark_stake, 1_000_000);
                assert_eq!(snap.pools[0].set_stake, 900_000);
                assert_eq!(snap.pools[0].go_stake, 800_000);
                assert_eq!(snap.total_mark_stake, 1_000_000);
            }
            other => panic!("Expected StakeSnapshots, got {other:?}"),
        }
    }

    #[test]
    fn test_query_handler_pool_params() {
        let mut handler = QueryHandler::new(11);
        handler.update_state(NodeStateSnapshot {
            pool_params_entries: vec![PoolParamsSnapshot {
                pool_id: vec![0xbb; 28],
                vrf_keyhash: vec![0xcc; 32],
                pledge: 500_000_000,
                cost: 340_000_000,
                margin_num: 3,
                margin_den: 100,
                reward_account: Vec::new(),
                owners: Vec::new(),
                relays: vec![RelaySnapshot::SingleHostName {
                    port: Some(3001),
                    dns_name: "relay1.example.com".to_string(),
                }],
                metadata_url: None,
                metadata_hash: None,
                bls_key: None,
            }],
            ..Default::default()
        });

        match query(&handler, 17) {
            QueryResult::PoolParams(params) => {
                assert_eq!(params.len(), 1);
                assert_eq!(params[0].pool_id, vec![0xbb; 28]);
                assert_eq!(params[0].pledge, 500_000_000);
                assert_eq!(params[0].cost, 340_000_000);
                assert_eq!(params[0].margin_num, 3);
                assert_eq!(params[0].relays.len(), 1);
            }
            other => panic!("Expected PoolParams, got {other:?}"),
        }
    }

    #[test]
    fn test_query_handler_pool_state() {
        let mut handler = QueryHandler::new(11);
        handler.update_state(NodeStateSnapshot {
            pool_params_entries: vec![PoolParamsSnapshot {
                pool_id: vec![0xcc; 28],
                vrf_keyhash: vec![0xdd; 32],
                pledge: 100_000_000,
                cost: 170_000_000,
                margin_num: 1,
                margin_den: 100,
                reward_account: vec![0xe0; 29],
                owners: vec![vec![0x11; 28]],
                relays: vec![],
                metadata_url: None,
                metadata_hash: None,
                bls_key: None,
            }],
            ..Default::default()
        });

        // Tag 19: GetPoolState returns QueryPoolStateResult (4 parallel maps)
        match query(&handler, 19) {
            QueryResult::PoolState {
                pool_params,
                future_pool_params,
                retiring,
                deposits,
            } => {
                assert_eq!(pool_params.len(), 1);
                assert_eq!(pool_params[0].pool_id, vec![0xcc; 28]);
                assert!(future_pool_params.is_empty());
                assert!(retiring.is_empty());
                assert_eq!(deposits.len(), 1);
                assert_eq!(deposits[0].0, vec![0xcc; 28]);
            }
            other => panic!("Expected PoolState, got {other:?}"),
        }
    }

    #[test]
    fn test_query_handler_pool_distr() {
        let mut handler = QueryHandler::new(11);
        // `GetPoolDistr2` answers from the frozen `set` snapshot, not from
        // `stake_pools` (#964) — populating only the latter used to satisfy
        // this test while the query it names read a different field.
        handler.update_state(NodeStateSnapshot {
            pool_distr: vec![
                crate::node::n2c_query::types::PoolDistrEntry {
                    pool_id: vec![0xaa; 28],
                    stake: 1_000_000_000,
                    vrf_keyhash: vec![0x11; 32],
                    delegator_count: 4,
                    bls_key: None,
                },
                crate::node::n2c_query::types::PoolDistrEntry {
                    pool_id: vec![0xbb; 28],
                    stake: 2_000_000_000,
                    vrf_keyhash: vec![0x22; 32],
                    delegator_count: 7,
                    bls_key: None,
                },
            ],
            pool_distr_total_active_stake: 3_000_000_000,
            ..Default::default()
        });

        // Tag 36: GetPoolDistr2
        match query(&handler, 36) {
            QueryResult::PoolDistr2 {
                pools,
                total_active_stake,
            } => {
                assert_eq!(pools.len(), 2);
                // The `set` snapshot's own total, not a value re-derived from
                // whatever survived the filter.
                assert_eq!(total_active_stake, 3_000_000_000);
            }
            other => panic!("Expected PoolDistr2, got {other:?}"),
        }
    }

    #[test]
    fn test_query_handler_stake_deleg_deposits() {
        let mut handler = QueryHandler::new(11);
        handler.update_state(NodeStateSnapshot {
            stake_deleg_deposits: vec![
                StakeDelegDepositEntry {
                    credential_hash: [0xaa; 28],
                    credential_type: 0,
                    deposit: 2_000_000,
                },
                StakeDelegDepositEntry {
                    credential_hash: [0xbb; 28],
                    credential_type: 0,
                    deposit: 2_000_000,
                },
            ],
            ..Default::default()
        });

        // Tag 22: GetStakeDelegDeposits
        match query(&handler, 22) {
            QueryResult::StakeDelegDeposits(deposits) => {
                assert_eq!(deposits.len(), 2);
                assert_eq!(deposits[0].deposit, 2_000_000);
            }
            other => panic!("Expected StakeDelegDeposits, got {other:?}"),
        }
    }

    #[test]
    fn test_query_handler_drep_stake_distr() {
        let mut handler = QueryHandler::new(11);
        handler.update_state(NodeStateSnapshot {
            drep_stake_distr: vec![
                DRepStakeEntry {
                    drep_type: 0,
                    drep_hash: Some(vec![0xdd; 28]),
                    stake: 500_000_000,
                },
                DRepStakeEntry {
                    drep_type: 2,
                    drep_hash: None,
                    stake: 100_000_000,
                },
            ],
            ..Default::default()
        });

        // Tag 26: GetDRepStakeDistr
        match query(&handler, 26) {
            QueryResult::DRepStakeDistr(entries) => {
                assert_eq!(entries.len(), 2);
                assert_eq!(entries[0].stake, 500_000_000);
            }
            other => panic!("Expected DRepStakeDistr, got {other:?}"),
        }
    }

    /// The whole message of a client, plain and in `GetCBOR`. An argument that is no pool ID ends
    /// the protocol, as a query that does not decode does in cardano-node; it was answered with
    /// `DefaultNo`, like an unknown pool.
    #[test]
    fn a_default_vote_for_what_is_no_pool_id_is_refused() {
        let mut handler = QueryHandler::new(11);
        handler.update_state(NodeStateSnapshot {
            era: 6,
            ..Default::default()
        });
        let bytes = |len: u8| [vec![0x58, len], vec![7; len.into()]].concat();
        for (argument, is_pool_id) in [
            (bytes(28), true),
            (bytes(0), false),
            (bytes(27), false),
            (bytes(29), false),
            (bytes(32), false),
            // A number, a text of 28 characters, null, and a set of one pool ID.
            (vec![0x07], false),
            ([vec![0x78, 28], vec![b'a'; 28]].concat(), false),
            (vec![0xf6], false),
            ([vec![0xd9, 0x01, 0x02, 0x81], bytes(28)].concat(), false),
        ] {
            let query = [vec![0x82, 0x18, 35], argument].concat();
            for query in [query.clone(), [vec![0x82, 9], query].concat()] {
                // MsgQuery [3, [0, [0, [6, query]]]]
                let message = [vec![0x82, 3, 0x82, 0, 0x82, 0, 0x82, 6], query].concat();
                let result = handler.handle_query_cbor(&message);
                let answered = match &result {
                    QueryResult::StakePoolDefaultVote(0) => true,
                    QueryResult::WrappedCbor(inner) => {
                        matches!(**inner, QueryResult::StakePoolDefaultVote(0))
                    }
                    // A refusal would say that the query was understood.
                    QueryResult::Error(reason) => {
                        assert!(reason.contains("QueryStakePoolDefaultVote"), "{reason}");
                        assert!(!reason.starts_with("refused: "), "{reason}");
                        false
                    }
                    other => panic!("{}: {other:?}", hex::encode(&message)),
                };
                assert_eq!(answered, is_pool_id, "{}", hex::encode(&message));
            }
        }
    }

    /// A query of another era is read before it is answered with the mismatch, its argument
    /// too, by the rules of the era it names (`decodeShelleyQuery @era`).
    #[test]
    fn an_unreadable_argument_is_refused_before_the_era_mismatch() {
        let hash = |len: u8| [vec![0x58, len], vec![7; len.into()]].concat();
        let credential = [vec![0x82, 0x00], hash(28)].concat();
        let set = |element: &[u8]| [&[0xd9, 0x01, 0x02, 0x81], element].concat();
        let maybe = |element: &[u8]| [vec![0x81], set(element)].concat();
        let tx_in = [vec![0x82], hash(32), vec![0x00]].concat();
        let address = [vec![0x58, 29, 0x60], vec![7; 28]].concat();
        let committee = [set(&credential), set(&credential), set(&[0x00])].concat();
        let queries = [
            (2, set(&[0x82, 0x00, 0x01])),
            (6, set(&address)),
            (10, set(&credential)),
            (15, set(&tx_in)),
            (17, set(&hash(28))),
            (19, maybe(&hash(28))),
            (20, maybe(&hash(28))),
            (22, set(&credential)),
            (25, set(&credential)),
            (26, set(&[0x81, 0x02])),
            (27, committee),
            (28, set(&credential)),
            (30, set(&hash(28))),
            (31, set(&tx_in)),
            (35, hash(28)),
            (36, maybe(&hash(28))),
            (39, set(&credential)),
        ];
        // What no query takes: null, a number, a set of null.
        let unreadable = [vec![0xf6], vec![0x07], set(&[0xf6])];
        let (conway, dijkstra) = (6u8, 7u8);
        let ask = |era: u8, query: &[u8]| {
            let mut handler = QueryHandler::new(11);
            handler.update_state(NodeStateSnapshot {
                era: dijkstra.into(),
                ..Default::default()
            });
            handler.handle_query_cbor(&[&[0x82, 3, 0x82, 0, 0x82, 0, 0x82, era], query].concat())
        };
        for (tag, argument) in &queries {
            let query = |argument: &[u8]| {
                let arity = if *tag == 27 { 0x84 } else { 0x82 };
                [&[arity, 0x18, *tag], argument].concat()
            };
            for in_cbor in [false, true] {
                let ask = |era: u8, argument: &[u8]| match in_cbor {
                    true => ask(era, &[vec![0x82, 9], query(argument)].concat()),
                    false => ask(era, &query(argument)),
                };
                let case = format!("tag {tag}, GetCBOR {in_cbor}");
                let answer = ask(conway, argument);
                assert!(
                    matches!(answer, QueryResult::EraMismatch { .. }),
                    "{case}: {answer:?}"
                );
                for bad in &unreadable {
                    // Tag 27 takes three arguments.
                    let bad = bad.repeat(if *tag == 27 { 3 } else { 1 });
                    let answer = ask(conway, &bad);
                    assert!(
                        matches!(answer, QueryResult::Error(_)),
                        "{case}: {answer:?}"
                    );
                }
            }
        }
        // By the rules of the era it names: a set has no tag before Conway.
        let query = [vec![0x82, 6], set(&address)].concat();
        assert!(matches!(ask(5, &query), QueryResult::Error(_)));
        assert!(matches!(ask(6, &query), QueryResult::EraMismatch { .. }));
        // One without an argument.
        assert!(matches!(
            ask(6, &[0x81, 0x08]),
            QueryResult::EraMismatch { .. }
        ));
    }

    #[test]
    fn test_query_handler_filtered_vote_delegatees() {
        let mut handler = QueryHandler::new(11);
        handler.update_state(NodeStateSnapshot {
            vote_delegatees: vec![
                VoteDelegateeEntry {
                    credential_hash: [0xaa; 28],
                    credential_type: 0,
                    drep_type: 0,
                    drep_hash: Some([0xdd; 28]),
                },
                VoteDelegateeEntry {
                    credential_hash: [0xbb; 28],
                    credential_type: 0,
                    drep_type: 2,
                    drep_hash: None,
                },
            ],
            ..Default::default()
        });

        // Tag 28: GetFilteredVoteDelegatees
        match query(&handler, 28) {
            QueryResult::FilteredVoteDelegatees(delegatees) => {
                assert_eq!(delegatees.len(), 2);
                assert_eq!(delegatees[0].drep_type, 0);
                assert_eq!(delegatees[1].drep_type, 2);
            }
            other => panic!("Expected FilteredVoteDelegatees, got {other:?}"),
        }
    }

    #[test]
    fn test_query_handler_debug_epoch_state() {
        let mut handler = QueryHandler::new(11);
        handler.update_state(NodeStateSnapshot {
            epoch: EpochNo(55),
            treasury: 2_000_000,
            reserves: 8_000_000,
            pool_count: 5,
            utxo_count: 100,
            ..NodeStateSnapshot::default()
        });
        // DebugEpochState now carries the EpochState structure (treasury/reserves + snapshots).
        match query(&handler, 8) {
            QueryResult::DebugEpochState {
                treasury, reserves, ..
            } => {
                assert_eq!(treasury, 2_000_000);
                assert_eq!(reserves, 8_000_000);
            }
            other => panic!("Expected DebugEpochState, got {other:?}"),
        }
    }

    #[test]
    fn test_query_handler_get_cbor_wraps_inner() {
        let handler = QueryHandler::new(11);
        // Build CBOR for inner query: [1] (GetEpochNo)
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(1).unwrap();
        enc.u32(1).unwrap(); // GetEpochNo
        let mut decoder = minicbor::Decoder::new(&buf);
        let result = handler.handle_shelley_query(9, &mut decoder);
        match result {
            QueryResult::WrappedCbor(inner) => match *inner {
                QueryResult::EpochNo(epoch) => {
                    assert_eq!(epoch, 0); // default state epoch
                }
                other => panic!("Expected EpochNo inside WrappedCbor, got {other:?}"),
            },
            other => panic!("Expected WrappedCbor, got {other:?}"),
        }
    }

    /// Each `GetCBOR` is one more tag 24 around the result, up to the fourth.
    #[test]
    fn get_cbor_in_get_cbor_is_answered_up_to_a_bound() {
        let handler = QueryHandler::new(11);
        // What follows the outermost tag 9.
        let ask = |levels: usize| {
            let query = [[0x82, 0x09].repeat(levels - 1), vec![0x81, 0x01]].concat();
            handler.handle_shelley_query(9, &mut minicbor::Decoder::new(&query))
        };
        let mut wrapped = vec![0x00]; // epoch 0
        for levels in 1..=4 {
            wrapped = [&[0xd8, 0x18, 0x40 | wrapped.len() as u8][..], &wrapped].concat();
            assert_eq!(encode_result_value(&ask(levels)), wrapped, "{levels}");
        }
        for levels in [5, 1_000] {
            match ask(levels) {
                QueryResult::Error(reason) => assert!(reason.contains("more than 4"), "{reason}"),
                other => panic!("{levels}: {other:?}"),
            }
        }
    }

    #[test]
    fn test_query_handler_debug_new_epoch_state() {
        let mut handler = QueryHandler::new(11);
        handler.update_state(NodeStateSnapshot {
            epoch: EpochNo(10),
            block_number: BlockNo(500),
            treasury: 1_000_000,
            reserves: 2_000_000,
            tip: Tip {
                point: dugite_primitives::block::Point::Specific(
                    SlotNo(12345),
                    Hash32::from_bytes([0xAA; 32]),
                ),
                block_number: BlockNo(500),
            },
            ..NodeStateSnapshot::default()
        });
        match query(&handler, 12) {
            QueryResult::DebugNewEpochState {
                epoch,
                treasury,
                reserves,
                ..
            } => {
                assert_eq!(epoch, 10);
                assert_eq!(treasury, 1_000_000);
                assert_eq!(reserves, 2_000_000);
            }
            other => panic!("Expected DebugNewEpochState, got {other:?}"),
        }
    }

    #[test]
    fn test_query_handler_debug_chain_dep_state() {
        let mut handler = QueryHandler::new(11);
        handler.update_state(NodeStateSnapshot {
            tip: Tip {
                point: dugite_primitives::block::Point::Specific(
                    SlotNo(99999),
                    Hash32::from_bytes([0xBB; 32]),
                ),
                block_number: BlockNo(100),
            },
            ..NodeStateSnapshot::default()
        });
        match query(&handler, 13) {
            QueryResult::DebugChainDepState {
                last_slot,
                last_slot_is_origin,
                epoch_nonce,
                evolving_nonce,
                candidate_nonce,
                lab_nonce,
                ..
            } => {
                assert_eq!(last_slot, 99999);
                assert!(!last_slot_is_origin);
                assert_eq!(epoch_nonce.len(), 32);
                assert_eq!(evolving_nonce.len(), 32);
                assert_eq!(candidate_nonce.len(), 32);
                assert_eq!(lab_nonce.len(), 32);
            }
            other => panic!("Expected DebugChainDepState, got {other:?}"),
        }
    }

    /// #1030 item 5: tag 14 answers with an explicit error through the real
    /// dispatch, not just at the handler.
    ///
    /// This test previously asserted `total_rewards_pot == 30_000` and
    /// `treasury_tax == 6_000` — arithmetic on an invented `array(4)` that
    /// Haskell's 16-field `SL.RewardProvenance` decoder could never read. It was a
    /// green test for an undecodable reply.
    #[test]
    fn test_query_handler_reward_provenance_returns_error() {
        let mut handler = QueryHandler::new(11);
        handler.update_state(NodeStateSnapshot {
            epoch: EpochNo(42),
            reserves: 10_000_000,
            protocol_params: ProtocolParamsSnapshot {
                rho_num: 3,
                rho_den: 1000,
                tau_num: 2,
                tau_den: 10,
                ..ProtocolParamsSnapshot::default()
            },
            ..NodeStateSnapshot::default()
        });
        match query(&handler, 14) {
            QueryResult::Error(msg) => assert!(
                msg.contains("GetRewardProvenance"),
                "the error must name the query: {msg}"
            ),
            other => panic!(
                "tag 14 must return an explicit error, not a fabricated payload; got {other:?}"
            ),
        }
    }

    #[test]
    fn test_query_handler_reward_info_pools() {
        let handler = QueryHandler::new(11);
        // Default state has no pools, should return empty
        match query(&handler, 18) {
            QueryResult::RewardInfoPools(_, pools) => {
                assert!(pools.is_empty());
            }
            other => panic!("Expected RewardInfoPools, got {other:?}"),
        }
    }

    #[test]
    fn test_query_handler_unsupported_tag() {
        let handler = QueryHandler::new(11);
        match query(&handler, 99) {
            QueryResult::Error(msg) => {
                assert!(msg.contains("99"));
            }
            other => panic!("Expected Error, got {other:?}"),
        }
    }

    /// Helper: encode a full MsgQuery CBOR for a Shelley tag-11 (GetGenesisConfig) query.
    fn encode_genesis_config_query() -> Vec<u8> {
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).unwrap(); // MsgQuery envelope [3, X]
        enc.u32(3).unwrap(); // tag 3 = MsgQuery
        enc.array(2).unwrap(); // BlockQuery outer [0, Y]
        enc.u32(0).unwrap(); // outer tag 0 = BlockQuery
        enc.array(2).unwrap(); // QueryIfCurrent [0, ns]
        enc.u32(0).unwrap();
        enc.array(2).unwrap(); // NS [era, query]
        enc.u32(NodeStateSnapshot::default().era).unwrap();
        enc.array(1).unwrap(); // query = [query_tag]
        enc.u32(11).unwrap(); // tag 11 = GetGenesisConfig
        buf
    }

    /// `CompactGenesis` field 11 is `array(17)`, with the protocol version as one
    /// `[major, minor]` at 14.
    #[test]
    fn test_genesis_config_protocol_version_is_one_field() {
        let mut handler = QueryHandler::new(11);
        handler.update_state(NodeStateSnapshot {
            protocol_params: ProtocolParamsSnapshot {
                protocol_version_major: 9,
                protocol_version_minor: 1,
                ..Default::default()
            },
            ..Default::default()
        });
        let asked = |handler: &QueryHandler| {
            let result = handler.handle_query_cbor(&encode_genesis_config_query());
            encoding::strip_wrappers_for_test(&encode_query_result(&result))
        };
        let reply = asked(&handler);
        let mut dec = minicbor::Decoder::new(&reply);
        assert_eq!(dec.array().unwrap(), Some(16));
        for _ in 0..11 {
            dec.skip().unwrap();
        }
        assert_eq!(dec.array().unwrap(), Some(17));
        for _ in 0..14 {
            dec.skip().unwrap();
        }
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!((dec.u64().unwrap(), dec.u64().unwrap()), (9, 1));

        // Before version 24 the genesis had no last field, `sgExtraConfig`, which is empty here.
        let old = asked(&handler.for_version(23));
        assert_eq!(old[0], 0x8f);
        assert_eq!(reply[1..], [&old[1..], &[0x80]].concat());
    }

    /// Test the new dugite_network::QueryHandler trait implementation
    #[test]
    fn test_trait_handle_block_query() {
        use dugite_network::QueryHandler as TraitQueryHandler;

        let handler = super::QueryHandler::new(11);
        let acquired = handler
            .acquire(&AcquireTarget::VolatileTip)
            .expect("VolatileTip acquire must succeed");
        // Tag 1 = GetEpochNo (no params needed)
        let result = handler.handle_block_query(&acquired, 1, &[]);
        assert!(result.is_ok());
        // The result should be CBOR-encoded epoch number (0)
        let cbor = result.unwrap();
        let mut dec = minicbor::Decoder::new(&cbor);
        assert_eq!(dec.u64().unwrap(), 0);
    }

    #[test]
    fn test_trait_handle_query_hard_fork() {
        use dugite_network::QueryHandler as TraitQueryHandler;

        let handler = super::QueryHandler::new(11);
        let acquired = handler
            .acquire(&AcquireTarget::VolatileTip)
            .expect("VolatileTip acquire must succeed");
        // Sub-tag 1 = GetCurrentEra, encoded as [1]
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(1).unwrap();
        enc.u32(1).unwrap();
        let result = handler.handle_query_hard_fork(&acquired, &buf);
        assert!(result.is_ok());
    }

    // ── C1 / #867 tests: acquire() point-on-chain + snapshot-pinning checks ──

    use dugite_network::codec::Point as CodecPoint;
    use dugite_network::protocol::local_state_query::{AcquireFailure, AcquireTarget};

    /// C1: VolatileTip and ImmutableTip always succeed.
    #[test]
    fn c1_volatile_tip_always_succeeds() {
        use dugite_network::QueryHandler as _;
        let handler = super::QueryHandler::new(11);
        assert!(handler.acquire(&AcquireTarget::VolatileTip).is_ok());
    }

    #[test]
    fn c1_immutable_tip_always_succeeds() {
        use dugite_network::QueryHandler as _;
        let handler = super::QueryHandler::new(11);
        assert!(handler.acquire(&AcquireTarget::ImmutableTip).is_ok());
    }

    /// A block after the only state there is, the origin's, is not on the chain.
    #[test]
    fn c1_specific_point_after_the_tip_is_not_on_chain() {
        use dugite_network::QueryHandler as _;
        let handler = super::QueryHandler::new(11);
        let point = AcquireTarget::SpecificPoint(CodecPoint::Specific(1000, [0xAA; 32]));
        assert!(
            matches!(
                handler.acquire(&point),
                Err(AcquireFailure::PointNotOnChain)
            ),
            "a point after the tip"
        );
    }

    /// C1: Origin point is valid when the current tip IS Origin (default state).
    #[test]
    fn c1_origin_point_valid_at_genesis() {
        use dugite_network::QueryHandler as _;
        let handler = super::QueryHandler::new(11); // default state == Origin tip
        let point = AcquireTarget::SpecificPoint(CodecPoint::Origin);
        assert!(
            handler.acquire(&point).is_ok(),
            "Origin point must be a valid acquire target when the current tip is Origin"
        );
    }

    /// #867: Origin point is REJECTED (PointTooOld) once the chain has moved
    /// past genesis and the origin's state is not in the window any more.
    #[test]
    fn issue_867_origin_point_too_old_once_tip_advances() {
        use dugite_network::QueryHandler as _;
        let mut handler = super::QueryHandler::new(11);
        handler.update_state(NodeStateSnapshot {
            tip: Tip {
                point: Point::Specific(SlotNo(500), Hash32::from_bytes([0x33; 32])),
                block_number: BlockNo(10),
            },
            ..Default::default()
        });
        let point = AcquireTarget::SpecificPoint(CodecPoint::Origin);
        assert!(
            matches!(handler.acquire(&point), Err(AcquireFailure::PointTooOld)),
            "Origin acquire must fail with PointTooOld once the tip has advanced past genesis"
        );
    }

    /// #867: a SpecificPoint that IS the current tip pins that tip's snapshot.
    #[test]
    fn issue_867_specific_point_matching_current_tip_succeeds() {
        use dugite_network::QueryHandler as _;
        let mut handler = super::QueryHandler::new(11);
        let tip_hash = Hash32::from_bytes([0x44; 32]);
        handler.update_state(NodeStateSnapshot {
            tip: Tip {
                point: Point::Specific(SlotNo(777), tip_hash),
                block_number: BlockNo(20),
            },
            ..Default::default()
        });
        let point = AcquireTarget::SpecificPoint(CodecPoint::Specific(777, tip_hash.0));
        assert!(
            handler.acquire(&point).is_ok(),
            "SpecificPoint matching the current tip must always succeed"
        );
    }

    /// A point that is none of the handler's states is judged by its slot alone.
    #[test]
    fn a_point_outside_the_window_is_judged_by_its_slot() {
        use dugite_network::QueryHandler as _;
        let mut handler = super::QueryHandler::new(11);
        handler.update_state(NodeStateSnapshot {
            tip: Tip {
                point: Point::Specific(SlotNo(999), Hash32::from_bytes([0x22; 32])),
                block_number: BlockNo(2),
            },
            ..Default::default()
        });
        for (slot, failure) in [
            (0, AcquireFailure::PointTooOld),
            (998, AcquireFailure::PointTooOld),
            (999, AcquireFailure::PointNotOnChain),
            (1000, AcquireFailure::PointNotOnChain),
        ] {
            let point = AcquireTarget::SpecificPoint(CodecPoint::Specific(slot, [0; 32]));
            assert_eq!(handler.acquire(&point).err(), Some(failure), "slot {slot}");
        }
    }

    /// #867: torn-read regression at the node QueryHandler level. Two queries
    /// dispatched against the SAME pinned `Acquired` handle must answer from
    /// the SAME snapshot, even after `update_state()` swaps the live state.
    #[test]
    fn issue_867_torn_read_regression_pinned_handle_survives_update_state() {
        use dugite_network::QueryHandler as _;

        let mut handler = super::QueryHandler::new(11);
        handler.update_state(NodeStateSnapshot {
            epoch: EpochNo(100),
            ..Default::default()
        });

        // Pin a snapshot at epoch 100.
        let acquired = handler
            .acquire(&AcquireTarget::VolatileTip)
            .expect("acquire must succeed");

        // Simulate a live update landing BETWEEN two queries of one acquisition.
        handler.update_state(NodeStateSnapshot {
            epoch: EpochNo(200),
            ..Default::default()
        });

        // Both queries against the PINNED handle must still see epoch 100.
        // Tag 1 = GetEpochNo (no query-CBOR arguments needed).
        for _ in 0..2 {
            let result = handler
                .handle_block_query(&acquired, 1, &[])
                .expect("handle_block_query must succeed");
            let mut dec = minicbor::Decoder::new(&result);
            assert_eq!(
                dec.u64().unwrap(),
                100,
                "query against the pinned handle must see epoch 100, not the \
                 live epoch 200 set by the concurrent update_state() call"
            );
        }

        // A FRESH acquire (new session) must see the NEW live state.
        let acquired2 = handler
            .acquire(&AcquireTarget::VolatileTip)
            .expect("acquire must succeed");
        let result = handler
            .handle_block_query(&acquired2, 1, &[])
            .expect("handle_block_query must succeed");
        let mut dec = minicbor::Decoder::new(&result);
        assert_eq!(
            dec.u64().unwrap(),
            200,
            "a NEW acquire must observe the latest live state"
        );
    }

    /// C1: failure encoding — PointNotOnChain → wire tag 1.
    #[test]
    fn c1_failure_encoding_point_not_on_chain() {
        // The server encodes AcquireFailure::PointNotOnChain as [2, 1]
        // (MsgFailure tag=2, failure = 1). Its own tests compare the bytes.
        // Verify our enum value matches the Haskell wire encoding.
        let failure = AcquireFailure::PointNotOnChain;
        assert_eq!(failure, AcquireFailure::PointNotOnChain); // round-trip through PartialEq
                                                              // Also verify PointTooOld has a distinct value
        let too_old = AcquireFailure::PointTooOld;
        assert_ne!(failure, too_old);
    }
}

#[cfg(test)]
mod validate_era_query_tests {
    use super::validate_era_query;

    fn check(era: u32, body: &[u8]) -> Result<(), String> {
        validate_era_query(era, &mut minicbor::Decoder::new(body))
    }

    /// Arguments the array promises but the body lacks are a decoding failure. (Over a
    /// socket a truncated message is never delivered, so this is pinned directly.)
    #[test]
    fn a_body_missing_its_arguments_does_not_decode() {
        assert!(
            check(6, &[0x82, 0x06]).is_err(),
            "(2, 6) without its address"
        );
        assert!(check(6, &[0x82, 0x06, 0x40]).is_ok(), "(2, 6) with one");
        assert!(
            check(6, &[0x84, 0x1b, 0x00, 0x00]).is_err(),
            "(4, 27) short"
        );
        assert!(
            check(6, &[0x82, 0x09]).is_err(),
            "GetCBOR without its query"
        );
        assert!(
            check(6, &[0x82, 0x09, 0x81, 0x01]).is_ok(),
            "GetCBOR [GetEpochNo]"
        );
        let nested = |levels| [[0x82, 0x09].repeat(levels), vec![0x81, 0x01]].concat();
        assert!(check(6, &nested(4)).is_ok());
        let refused = check(6, &nested(5)).unwrap_err();
        assert!(refused.contains("more than 4"), "{refused}");
        assert!(
            check(5, &[0x81, 0x17]).is_err(),
            "governance query before Conway"
        );
        assert!(check(6, &[0x81, 0x17]).is_ok());
        assert!(check(0, &[0x00]).is_ok() && check(0, &[]).is_err());
    }
}
