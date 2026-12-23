//! UTxO-related query handlers (tags 6, 7, 15).

use std::sync::Arc;
use tracing::debug;

use super::types::{
    NodeStateSnapshot, QueryResult, ShelleyBasedEra, UtxoQueryProvider, UtxoSnapshot,
};
use dugite_network::UtxoViewPoint;

/// Handle GetUTxOByAddress (tag 6).
///
/// Argument: tag(258) Set<Address> or single address bytes
pub(crate) fn handle_utxo_by_address(
    state: &NodeStateSnapshot,
    utxo_provider: &Option<Arc<dyn UtxoQueryProvider>>,
    decoder: &mut minicbor::Decoder<'_>,
) -> QueryResult {
    debug!("Query: GetUTxOByAddress");
    let mut addresses: Vec<Vec<u8>> = Vec::new();
    let pos = decoder.position();
    // Try single bare address bytes first (most common case)
    if let Ok(bytes) = decoder.bytes() {
        addresses.push(bytes.to_vec());
    } else {
        // Try tag(258) Set<Address>
        decoder.set_position(pos);
        let _ = decoder.tag(); // consume tag(258)
        if let Ok(Some(n)) = decoder.array() {
            for _ in 0..n {
                if let Ok(bytes) = decoder.bytes() {
                    addresses.push(bytes.to_vec());
                }
            }
        }
    }
    // Fallback: use remaining decoder bytes as raw address
    if addresses.is_empty() {
        decoder.set_position(pos);
        let remaining = &decoder.input()[pos..];
        if !remaining.is_empty() {
            addresses.push(remaining.to_vec());
        }
    }
    // The argument is a `Set Addr` (`GetUTxOByAddress :: Set Addr -> ..`): a repeated address
    // is one element, not a request to return its UTxOs again. Without this a client could
    // name one busy address 8,000 times and be handed 8,000 copies of its UTxO set.
    {
        let mut seen = std::collections::HashSet::new();
        addresses.retain(|a| seen.insert(a.clone()));
    }
    if let Some(provider) = utxo_provider {
        let at = acquired_point(state);
        // One warning per query, not one per address: an address that does not decode
        // selects nothing (as in Haskell, where no output carries it).
        let undecodable = addresses
            .iter()
            .filter(|a| dugite_primitives::address::Address::from_bytes(a).is_err())
            .count();
        if undecodable > 0 {
            tracing::warn!(
                undecodable,
                total = addresses.len(),
                "GetUTxOByAddress: some addresses do not decode and select nothing"
            );
        }
        // One call for the whole set: the provider takes its lock and builds its undo plan
        // once, and stops gathering once the reply would exceed the bound. (A single
        // address's UTxOs are still materialised whole before the check; the bound is
        // checked between addresses and on the total.)
        let Some(all_utxos) =
            provider.utxos_at_addresses_bytes(&addresses, &at, MAX_UTXO_QUERY_ENTRIES)
        else {
            return unpinnable("GetUTxOByAddress", &at);
        };
        // The same bound as `GetUTxOWhole`. This is a known divergence from Haskell, which
        // has none. Hitting it yields `QueryResult::Error`, which the LocalStateQuery server
        // turns into a protocol error: the client sees the connection torn down, not an
        // error reply it can read.
        if all_utxos.len() > MAX_UTXO_QUERY_ENTRIES {
            return QueryResult::Error(format!(
                "GetUTxOByAddress: result too large (more than {MAX_UTXO_QUERY_ENTRIES} \
                 entries); narrow the set of addresses"
            ));
        }
        utxo_reply(state, all_utxos, "GetUTxOByAddress")
    } else {
        utxo_reply(state, vec![], "GetUTxOByAddress")
    }
}

/// A UTxO reply, `UTxO era`, in the era of the ledger that answers it.
///
/// Each output is written as that era's `TxOut` (see `encoding::encode_utxo_output`), so an
/// output carrying something its era's `TxOut` has no field for cannot be written at all.
/// Such an output can only come from a corrupt or mis-tagged ledger; it is refused, neither
/// written without the field nor written in a later era's shape.
fn utxo_reply(state: &NodeStateSnapshot, utxos: Vec<UtxoSnapshot>, query: &str) -> QueryResult {
    let Some(era) = ShelleyBasedEra::from_hfc_index(state.era) else {
        return QueryResult::Error(format!("{query}: no Shelley-based era {}", state.era));
    };
    for utxo in &utxos {
        if let Some(field) = field_outside_era(era, utxo) {
            return QueryResult::Error(format!(
                "{query}: output {}#{} carries {field}, which a {era:?} TxOut cannot hold",
                hex::encode(&utxo.tx_hash),
                utxo.output_index
            ));
        }
    }
    QueryResult::UtxoByAddress(utxos, era)
}

/// The first field of `utxo` that `era`'s `TxOut` does not have, if any.
///
/// cardano-ledger rev 95b369053fd3: `ShelleyTxOut` (Shelley, Allegra, Mary) is
/// `TxOutCompact addr value` (`Shelley/TxOut.hs` L153-157), and Shelley's and Allegra's
/// `Value` is `Coin`; `AlonzoTxOut` adds only a datum hash (`Alonzo/TxOut.hs` L378-388);
/// the inline datum and the reference script arrive with `BabbageTxOut`
/// (`Babbage/TxOut.hs` L514-519).
pub(crate) fn field_outside_era(era: ShelleyBasedEra, utxo: &UtxoSnapshot) -> Option<&'static str> {
    use ShelleyBasedEra::*;
    let coin_only = matches!(era, Shelley | Allegra);
    let no_datum_hash = matches!(era, Shelley | Allegra | Mary);
    let pre_babbage = matches!(era, Shelley | Allegra | Mary | Alonzo);
    if coin_only && !utxo.multi_asset.is_empty() {
        Some("a multi-asset value")
    } else if no_datum_hash && utxo.datum_hash.is_some() {
        Some("a datum hash")
    } else if pre_babbage && utxo.inline_datum.is_some() {
        Some("an inline datum")
    } else if pre_babbage && utxo.script_ref.is_some() {
        Some("a reference script")
    } else {
        None
    }
}

/// The chain point this acquisition pinned.
///
/// Taken from the ACQUIRED snapshot, which `handle_query` supplies as the
/// shadow handler's `state` — not from the live ledger. That is the whole
/// point of #1068: every query in one `MsgAcquire..MsgRelease` session must
/// answer from the same ledger point.
pub(crate) fn acquired_point(state: &NodeStateSnapshot) -> UtxoViewPoint {
    match &state.tip.point {
        dugite_primitives::block::Point::Origin => UtxoViewPoint::Origin,
        dugite_primitives::block::Point::Specific(slot, hash) => UtxoViewPoint::Specific {
            slot: slot.0,
            hash: *hash.as_bytes(),
        },
    }
}

/// The acquired point is no longer reconstructible.
///
/// Upstream cannot reach this state — its `LedgerDB` retains the acquired
/// state for the acquisition's life — and neither can dugite in practice,
/// since `acquire` only pins the current tip and the volatile window is `k`
/// blocks. Answering from the live set instead would be precisely the silent
/// torn read #1068 removes, so this refuses rather than guesses.
fn unpinnable(query: &str, at: &UtxoViewPoint) -> QueryResult {
    tracing::warn!(
        query,
        ?at,
        "UTxO query: the acquired chain point has fallen out of the volatile \
         window; refusing to answer from a different ledger point"
    );
    QueryResult::Error(format!(
        "{query}: the acquired chain point is no longer available; \
         re-acquire and retry"
    ))
}

/// Hard cap on the number of UTxO entries returned by `GetUTxOWhole` (C2 fix).
///
/// `GetUTxOWhole` materializes the entire UTxO set under a blocking read lock.
/// At mainnet scale (~10M entries × ~100 bytes) this can allocate ~1 GB per
/// call and hold the ledger `RwLock` for seconds, stalling block validation and
/// forging. The cap rejects queries that would exceed this limit, matching the
/// defensive behaviour of Haskell cardano-node which gates access by permissions.
///
/// cardano-node has no such limit and answers the whole set, so this is a deliberate
/// difference. LocalStateQuery has no message for a refusal: the error below ends the
/// query server, the local connection closes, and the client (cardano-cli) reports only
/// `BearerClosed`. The node logs the reason as a warning when it closes the connection.
/// The count is known only after the whole set has been collected, so a refusal takes
/// as long as the collection (seconds on a set of millions).
///
/// 500,000 entries × ~200 bytes CBOR ≈ 100 MB — large but bounded.
/// Operators running indexers that need the full UTxO should use a dedicated
/// db-sync instance or the Mithril snapshot protocol instead.
pub const MAX_UTXO_QUERY_ENTRIES: usize = 500_000;

/// Handle GetUTxOWhole (tag 7).
///
/// Returns the entire UTxO set as a CBOR map. Used by chain indexers
/// (db-sync, Ogmios, Oura) to bootstrap their UTxO state.
///
/// C2: enforces `MAX_UTXO_QUERY_ENTRIES` to prevent a single N2C client from
/// holding the ledger read lock for multiple seconds at mainnet scale.
pub(crate) fn handle_utxo_whole(
    state: &NodeStateSnapshot,
    utxo_provider: &Option<Arc<dyn UtxoQueryProvider>>,
) -> QueryResult {
    debug!("Query: GetUTxOWhole");
    if let Some(provider) = utxo_provider {
        let at = acquired_point(state);
        let Some(entries) = provider.utxos_all(&at) else {
            return unpinnable("GetUTxOWhole", &at);
        };
        if entries.len() > MAX_UTXO_QUERY_ENTRIES {
            // Return an error result rather than materializing gigabytes of data.
            // Clients that genuinely need the full UTxO set should use a dedicated
            // indexer (db-sync, Mithril) rather than the N2C query protocol.
            return QueryResult::Error(format!(
                "GetUTxOWhole: UTxO set too large ({} entries, max {}); \
                 use a dedicated indexer for full UTxO access",
                entries.len(),
                MAX_UTXO_QUERY_ENTRIES,
            ));
        }
        utxo_reply(state, entries, "GetUTxOWhole")
    } else {
        utxo_reply(state, vec![], "GetUTxOWhole")
    }
}

/// Handle GetUTxOByTxIn (tag 15).
///
/// Argument: Set<TxIn> where TxIn = [tx_hash, output_index]
pub(crate) fn handle_utxo_by_txin(
    state: &NodeStateSnapshot,
    utxo_provider: &Option<Arc<dyn UtxoQueryProvider>>,
    decoder: &mut minicbor::Decoder<'_>,
) -> QueryResult {
    debug!("Query: GetUTxOByTxIn");
    let mut inputs = Vec::new();
    // Try tag(258) Set wrapper first, fall back to bare array
    let pos = decoder.position();
    if decoder.tag().is_err() {
        decoder.set_position(pos);
    }
    if let Ok(Some(n)) = decoder.array() {
        for _ in 0..n {
            if let Ok(Some(_)) = decoder.array() {
                if let (Ok(tx_hash), Ok(idx)) = (decoder.bytes(), decoder.u32()) {
                    inputs.push((tx_hash.to_vec(), idx));
                } else {
                    debug!("Skipping malformed TxIn entry in GetUTxOByTxIn");
                }
            }
        }
    }
    // `GetUTxOByTxIn :: Set TxIn`: a repeated input is one element, not a duplicate map key.
    {
        let mut seen = std::collections::HashSet::new();
        inputs.retain(|i: &(Vec<u8>, u32)| seen.insert(i.clone()));
    }
    if let Some(provider) = utxo_provider {
        let at = acquired_point(state);
        match provider.utxos_by_tx_inputs(&inputs, &at) {
            Some(found) => utxo_reply(state, found, "GetUTxOByTxIn"),
            None => unpinnable("GetUTxOByTxIn", &at),
        }
    } else {
        utxo_reply(state, vec![], "GetUTxOByTxIn")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A provider that actually honours the acquired point.
    ///
    /// The previous mock took `_at` and ignored it, answering `Some(..)` for
    /// every point. That contradicts the trait's own contract — "returns `None`
    /// when it cannot honour" the point — and, more importantly, made every
    /// test in this module structurally unable to observe a UTxO query served
    /// from the WRONG ledger point. A whole defect family was invisible here by
    /// construction, which is the "check that measures nothing" shape rather
    /// than a missing test.
    ///
    /// The real provider reconstructs a view by undoing LedgerSeq deltas newer
    /// than the acquired point, and can only do so while that point is still
    /// inside the volatile window. This models exactly that: a point present in
    /// `views` is reconstructible, a point absent from it is not.
    struct MockUtxoProvider {
        views: Vec<(UtxoViewPoint, Vec<super::super::types::UtxoSnapshot>)>,
    }

    impl MockUtxoProvider {
        fn view(&self, at: &UtxoViewPoint) -> Option<&[super::super::types::UtxoSnapshot]> {
            self.views
                .iter()
                .find(|(p, _)| p == at)
                .map(|(_, u)| u.as_slice())
        }
    }

    impl UtxoQueryProvider for MockUtxoProvider {
        fn utxos_at_address_bytes(
            &self,
            addr_bytes: &[u8],
            at: &UtxoViewPoint,
        ) -> Option<Vec<super::super::types::UtxoSnapshot>> {
            Some(
                self.view(at)?
                    .iter()
                    .filter(|u| u.address_bytes == addr_bytes)
                    .cloned()
                    .collect(),
            )
        }

        fn utxos_by_tx_inputs(
            &self,
            inputs: &[(Vec<u8>, u32)],
            at: &UtxoViewPoint,
        ) -> Option<Vec<super::super::types::UtxoSnapshot>> {
            Some(
                self.view(at)?
                    .iter()
                    .filter(|u| {
                        inputs
                            .iter()
                            .any(|(h, i)| h == &u.tx_hash && *i == u.output_index)
                    })
                    .cloned()
                    .collect(),
            )
        }

        fn utxos_all(&self, at: &UtxoViewPoint) -> Option<Vec<super::super::types::UtxoSnapshot>> {
            Some(self.view(at)?.to_vec())
        }
    }

    fn make_utxo(
        tx_hash: Vec<u8>,
        index: u32,
        addr: Vec<u8>,
        lovelace: u64,
    ) -> super::super::types::UtxoSnapshot {
        super::super::types::UtxoSnapshot {
            tx_hash,
            output_index: index,
            address_bytes: addr,
            lovelace,
            multi_asset: vec![],
            datum_hash: None,
            inline_datum: None,
            script_ref: None,
        }
    }

    /// Register `utxos` at the point a `NodeStateSnapshot::default()` acquires,
    /// so the existing tests keep exercising the happy path unchanged.
    fn make_provider(
        utxos: Vec<super::super::types::UtxoSnapshot>,
    ) -> Option<Arc<dyn UtxoQueryProvider>> {
        make_provider_at(vec![(
            acquired_point(&super::super::types::NodeStateSnapshot::default()),
            utxos,
        )])
    }

    /// Register a distinct UTxO set per point. Any point NOT listed models one
    /// that has fallen out of the volatile window.
    fn make_provider_at(
        views: Vec<(UtxoViewPoint, Vec<super::super::types::UtxoSnapshot>)>,
    ) -> Option<Arc<dyn UtxoQueryProvider>> {
        Some(Arc::new(MockUtxoProvider { views }))
    }

    /// A snapshot whose acquired point is a specific block, for tests that need
    /// the pinned point to differ from the default.
    fn snapshot_at(slot: u64, hash_byte: u8) -> super::super::types::NodeStateSnapshot {
        let mut s = super::super::types::NodeStateSnapshot::default();
        s.tip.point = dugite_primitives::block::Point::Specific(
            dugite_primitives::time::SlotNo(slot),
            dugite_primitives::hash::Hash32::from_bytes([hash_byte; 32]),
        );
        s
    }

    /// The answer must follow the ACQUIRED point, not the newest state the
    /// provider happens to hold.
    ///
    /// This is the property the old mock could not express: it filtered one
    /// flat `utxos` vector regardless of `at`, so a handler that pinned the
    /// wrong point produced the identical answer and no test could tell.
    #[test]
    fn utxo_by_address_answers_from_the_acquired_point_not_the_newest() {
        let addr = vec![0x61; 29];
        let old = snapshot_at(100, 0xaa);
        let new = snapshot_at(200, 0xbb);
        // At the older point the output exists; by the newer point it is spent.
        let provider = make_provider_at(vec![
            (
                acquired_point(&old),
                vec![make_utxo(vec![1u8; 32], 0, addr.clone(), 5_000_000)],
            ),
            (acquired_point(&new), vec![]),
        ]);

        let encoded = {
            let mut buf = Vec::new();
            minicbor::Encoder::new(&mut buf).bytes(&addr).ok();
            buf
        };

        let mut dec = minicbor::Decoder::new(&encoded);
        match handle_utxo_by_address(&old, &provider, &mut dec) {
            QueryResult::UtxoByAddress(u, _) => {
                assert_eq!(u.len(), 1, "unspent at the older point")
            }
            other => panic!("expected UtxoByAddress, got {other:?}"),
        }

        let mut dec = minicbor::Decoder::new(&encoded);
        match handle_utxo_by_address(&new, &provider, &mut dec) {
            QueryResult::UtxoByAddress(u, _) => assert!(u.is_empty(), "spent by the newer point"),
            other => panic!("expected UtxoByAddress, got {other:?}"),
        }
    }

    /// A point the provider cannot reconstruct must be REFUSED, not answered
    /// from whatever view is available. Answering anyway is precisely the
    /// silent torn read #1068 removed.
    #[test]
    fn utxo_by_address_refuses_an_unreconstructible_point() {
        let addr = vec![0x61; 29];
        let known = snapshot_at(100, 0xaa);
        let fallen_out = snapshot_at(999, 0xcc);
        let provider = make_provider_at(vec![(
            acquired_point(&known),
            vec![make_utxo(vec![1u8; 32], 0, addr.clone(), 5_000_000)],
        )]);

        let mut buf = Vec::new();
        minicbor::Encoder::new(&mut buf).bytes(&addr).ok();
        let mut dec = minicbor::Decoder::new(&buf);

        match handle_utxo_by_address(&fallen_out, &provider, &mut dec) {
            QueryResult::Error(msg) => {
                assert!(
                    msg.contains("no longer available"),
                    "error should name the unreconstructible point, got: {msg}"
                );
            }
            other => panic!("expected a refusal for an unreconstructible point, got {other:?}"),
        }
    }

    #[test]
    fn test_utxo_by_address_single() {
        let addr = vec![0x61; 29]; // enterprise address
        let provider = make_provider(vec![
            make_utxo(vec![1u8; 32], 0, addr.clone(), 5_000_000),
            make_utxo(vec![2u8; 32], 1, vec![0x62; 29], 3_000_000),
        ]);
        // Encode single address bytes
        let mut buf = Vec::new();
        minicbor::Encoder::new(&mut buf).bytes(&addr).ok();
        let mut dec = minicbor::Decoder::new(&buf);

        let state = super::super::types::NodeStateSnapshot::default();
        let result = handle_utxo_by_address(&state, &provider, &mut dec);
        match result {
            QueryResult::UtxoByAddress(utxos, _) => {
                assert_eq!(utxos.len(), 1);
                assert_eq!(utxos[0].lovelace, 5_000_000);
            }
            _ => panic!("Expected UtxoByAddress"),
        }
    }

    /// `GetUTxOByAddress` takes a `Set Addr`: naming one address 8,000 times is one
    /// element, not 8,000 copies of its UTxO set.
    #[test]
    fn a_repeated_address_is_one_element_of_the_set() {
        let addr = vec![0x61; 29];
        let provider = make_provider(vec![
            make_utxo(vec![1u8; 32], 0, addr.clone(), 5_000_000),
            make_utxo(vec![2u8; 32], 1, addr.clone(), 6_000_000),
        ]);
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.tag(minicbor::data::Tag::new(258)).ok();
        enc.array(8_000).ok();
        for _ in 0..8_000 {
            enc.bytes(&addr).ok();
        }
        let state = super::super::types::NodeStateSnapshot::default();
        let result = handle_utxo_by_address(&state, &provider, &mut minicbor::Decoder::new(&buf));
        match result {
            QueryResult::UtxoByAddress(utxos, _) => assert_eq!(utxos.len(), 2),
            _ => panic!("Expected UtxoByAddress"),
        }
    }

    /// A provider that records what it was asked and answers a fixed UTxO list.
    struct RecordingProvider {
        asked_inputs: std::sync::Mutex<Vec<(Vec<u8>, u32)>>,
        per_address: usize,
    }

    impl UtxoQueryProvider for RecordingProvider {
        fn utxos_at_address_bytes(
            &self,
            addr_bytes: &[u8],
            _at: &UtxoViewPoint,
        ) -> Option<Vec<super::super::types::UtxoSnapshot>> {
            Some(
                (0..self.per_address)
                    .map(|i| {
                        let mut h = vec![0u8; 32];
                        h[..8].copy_from_slice(&(i as u64).to_le_bytes());
                        make_utxo(h, 0, addr_bytes.to_vec(), 1)
                    })
                    .collect(),
            )
        }

        fn utxos_by_tx_inputs(
            &self,
            inputs: &[(Vec<u8>, u32)],
            _at: &UtxoViewPoint,
        ) -> Option<Vec<super::super::types::UtxoSnapshot>> {
            *self.asked_inputs.lock().unwrap() = inputs.to_vec();
            Some(vec![])
        }
    }

    /// `GetUTxOByTxIn :: Set TxIn`: 6,000 copies of one input reach the provider as one
    /// (otherwise the reply carries duplicate map keys).
    #[test]
    fn a_repeated_tx_in_is_one_element_of_the_set() {
        let provider = Arc::new(RecordingProvider {
            asked_inputs: Default::default(),
            per_address: 0,
        });
        let as_dyn: Option<Arc<dyn UtxoQueryProvider>> = Some(provider.clone());
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.tag(minicbor::data::Tag::new(258)).ok();
        enc.array(6_001).ok();
        for _ in 0..6_000 {
            enc.array(2).ok();
            enc.bytes(&[7u8; 32]).ok();
            enc.u32(3).ok();
        }
        enc.array(2).ok();
        enc.bytes(&[8u8; 32]).ok();
        enc.u32(0).ok();
        let state = super::super::types::NodeStateSnapshot::default();
        handle_utxo_by_txin(&state, &as_dyn, &mut minicbor::Decoder::new(&buf));
        let asked = provider.asked_inputs.lock().unwrap().clone();
        assert_eq!(asked, vec![(vec![7u8; 32], 3), (vec![8u8; 32], 0)]);
    }

    /// The reply bound: a result over `MAX_UTXO_QUERY_ENTRIES` is refused with an error
    /// (which the server turns into a connection teardown), and exactly the bound is not.
    #[test]
    fn get_utxo_by_address_is_bounded_like_get_utxo_whole() {
        let ask = |per_address: usize| {
            let provider: Option<Arc<dyn UtxoQueryProvider>> = Some(Arc::new(RecordingProvider {
                asked_inputs: Default::default(),
                per_address,
            }));
            let mut buf = Vec::new();
            minicbor::Encoder::new(&mut buf).bytes(&[0x61; 29]).ok();
            handle_utxo_by_address(
                &super::super::types::NodeStateSnapshot::default(),
                &provider,
                &mut minicbor::Decoder::new(&buf),
            )
        };
        match ask(MAX_UTXO_QUERY_ENTRIES + 1) {
            QueryResult::Error(msg) => assert!(msg.contains("result too large"), "{msg}"),
            _ => panic!("over the bound must be refused"),
        }
        match ask(MAX_UTXO_QUERY_ENTRIES) {
            QueryResult::UtxoByAddress(u, _) => assert_eq!(u.len(), MAX_UTXO_QUERY_ENTRIES),
            _ => panic!("exactly the bound is answered"),
        }
    }

    #[test]
    fn test_utxo_by_address_set() {
        let addr1 = vec![0x61; 29];
        let addr2 = vec![0x62; 29];
        let provider = make_provider(vec![
            make_utxo(vec![1u8; 32], 0, addr1.clone(), 5_000_000),
            make_utxo(vec![2u8; 32], 0, addr2.clone(), 3_000_000),
        ]);
        // Encode tag(258) Set<Address>
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.tag(minicbor::data::Tag::new(258)).ok();
        enc.array(2).ok();
        enc.bytes(&addr1).ok();
        enc.bytes(&addr2).ok();
        let mut dec = minicbor::Decoder::new(&buf);

        let state = super::super::types::NodeStateSnapshot::default();
        let result = handle_utxo_by_address(&state, &provider, &mut dec);
        match result {
            QueryResult::UtxoByAddress(utxos, _) => {
                assert_eq!(utxos.len(), 2);
            }
            _ => panic!("Expected UtxoByAddress"),
        }
    }

    #[test]
    fn test_utxo_by_address_no_provider() {
        let addr = vec![0x61; 29];
        let mut buf = Vec::new();
        minicbor::Encoder::new(&mut buf).bytes(&addr).ok();
        let mut dec = minicbor::Decoder::new(&buf);

        let state = super::super::types::NodeStateSnapshot::default();
        let result = handle_utxo_by_address(&state, &None, &mut dec);
        match result {
            QueryResult::UtxoByAddress(utxos, _) => assert!(utxos.is_empty()),
            _ => panic!("Expected UtxoByAddress"),
        }
    }

    #[test]
    fn test_utxo_by_address_empty_result() {
        let addr = vec![0xFF; 29]; // address not in set
        let provider = make_provider(vec![make_utxo(vec![1u8; 32], 0, vec![0x61; 29], 5_000_000)]);
        let mut buf = Vec::new();
        minicbor::Encoder::new(&mut buf).bytes(&addr).ok();
        let mut dec = minicbor::Decoder::new(&buf);

        let state = super::super::types::NodeStateSnapshot::default();
        let result = handle_utxo_by_address(&state, &provider, &mut dec);
        match result {
            QueryResult::UtxoByAddress(utxos, _) => assert!(utxos.is_empty()),
            _ => panic!("Expected UtxoByAddress"),
        }
    }

    #[test]
    fn test_utxo_whole_no_provider() {
        let result = handle_utxo_whole(&super::super::types::NodeStateSnapshot::default(), &None);
        match result {
            QueryResult::UtxoByAddress(utxos, _) => assert!(utxos.is_empty()),
            _ => panic!("Expected UtxoByAddress"),
        }
    }

    #[test]
    fn test_utxo_whole_returns_all() {
        let provider = make_provider(vec![
            make_utxo(vec![1u8; 32], 0, vec![0x61; 29], 5_000_000),
            make_utxo(vec![2u8; 32], 1, vec![0x62; 29], 3_000_000),
        ]);
        let result = handle_utxo_whole(
            &super::super::types::NodeStateSnapshot::default(),
            &provider,
        );
        match result {
            QueryResult::UtxoByAddress(utxos, _) => {
                assert_eq!(utxos.len(), 2);
            }
            _ => panic!("Expected UtxoByAddress"),
        }
    }

    #[test]
    fn test_utxo_whole_empty_store() {
        let provider = make_provider(vec![]);
        let result = handle_utxo_whole(
            &super::super::types::NodeStateSnapshot::default(),
            &provider,
        );
        match result {
            QueryResult::UtxoByAddress(utxos, _) => assert!(utxos.is_empty()),
            _ => panic!("Expected UtxoByAddress"),
        }
    }

    // ── C2 tests: GetUTxOWhole entry cap ──────────────────────────────────────

    /// C2: UTxO set at exactly the limit must succeed.
    #[test]
    fn c2_utxo_whole_at_limit_succeeds() {
        let utxos: Vec<_> = (0..MAX_UTXO_QUERY_ENTRIES)
            .map(|i| {
                let mut hash = vec![0u8; 32];
                hash[0..8].copy_from_slice(&(i as u64).to_le_bytes());
                make_utxo(hash, 0, vec![0x61; 29], 1_000_000)
            })
            .collect();
        let provider = make_provider(utxos);
        let result = handle_utxo_whole(
            &super::super::types::NodeStateSnapshot::default(),
            &provider,
        );
        match result {
            QueryResult::UtxoByAddress(entries, _) => {
                assert_eq!(entries.len(), MAX_UTXO_QUERY_ENTRIES);
            }
            QueryResult::Error(msg) => panic!("Expected success at limit, got error: {msg}"),
            _ => panic!("Expected UtxoByAddress"),
        }
    }

    /// C2: UTxO set one over the limit must return Error.
    #[test]
    fn c2_utxo_whole_over_limit_returns_error() {
        let utxos: Vec<_> = (0..=MAX_UTXO_QUERY_ENTRIES)
            .map(|i| {
                let mut hash = vec![0u8; 32];
                hash[0..8].copy_from_slice(&(i as u64).to_le_bytes());
                make_utxo(hash, 0, vec![0x61; 29], 1_000_000)
            })
            .collect();
        let provider = make_provider(utxos);
        let result = handle_utxo_whole(
            &super::super::types::NodeStateSnapshot::default(),
            &provider,
        );
        match result {
            QueryResult::Error(msg) => {
                assert!(
                    msg.contains("too large"),
                    "Error message should mention size: {msg}"
                );
                assert!(
                    !msg.contains('{') && !msg.contains('}'),
                    "Error must not expose internal formatting: {msg}"
                );
            }
            QueryResult::UtxoByAddress(_, _) => {
                panic!("Expected Error for oversized UTxO set, got UtxoByAddress")
            }
            _ => panic!("Expected Error variant"),
        }
    }

    #[test]
    fn test_utxo_by_txin_single() {
        let tx_hash = vec![0xAA; 32];
        let provider = make_provider(vec![
            make_utxo(tx_hash.clone(), 0, vec![0x61; 29], 5_000_000),
            make_utxo(vec![0xBB; 32], 1, vec![0x62; 29], 3_000_000),
        ]);
        // Encode array(1) [ [tx_hash, 0] ]
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(1).ok();
        enc.array(2).ok();
        enc.bytes(&tx_hash).ok();
        enc.u32(0).ok();
        let mut dec = minicbor::Decoder::new(&buf);

        let result = handle_utxo_by_txin(
            &super::super::types::NodeStateSnapshot::default(),
            &provider,
            &mut dec,
        );
        match result {
            QueryResult::UtxoByAddress(utxos, _) => {
                assert_eq!(utxos.len(), 1);
                assert_eq!(utxos[0].tx_hash, tx_hash);
            }
            _ => panic!("Expected UtxoByAddress"),
        }
    }

    #[test]
    fn test_utxo_by_txin_no_provider() {
        let mut buf = Vec::new();
        minicbor::Encoder::new(&mut buf).array(0).ok();
        let mut dec = minicbor::Decoder::new(&buf);

        let result = handle_utxo_by_txin(
            &super::super::types::NodeStateSnapshot::default(),
            &None,
            &mut dec,
        );
        match result {
            QueryResult::UtxoByAddress(utxos, _) => assert!(utxos.is_empty()),
            _ => panic!("Expected UtxoByAddress"),
        }
    }

    #[test]
    fn test_utxo_by_txin_not_found() {
        let provider = make_provider(vec![make_utxo(
            vec![0xAA; 32],
            0,
            vec![0x61; 29],
            5_000_000,
        )]);
        // Query for a TxIn that doesn't exist
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(1).ok();
        enc.array(2).ok();
        enc.bytes(&[0xFF; 32]).ok();
        enc.u32(99).ok();
        let mut dec = minicbor::Decoder::new(&buf);

        let result = handle_utxo_by_txin(
            &super::super::types::NodeStateSnapshot::default(),
            &provider,
            &mut dec,
        );
        match result {
            QueryResult::UtxoByAddress(utxos, _) => assert!(utxos.is_empty()),
            _ => panic!("Expected UtxoByAddress"),
        }
    }

    #[test]
    fn test_utxo_by_txin_multiple() {
        let tx1 = vec![0xAA; 32];
        let tx2 = vec![0xBB; 32];
        let provider = make_provider(vec![
            make_utxo(tx1.clone(), 0, vec![0x61; 29], 5_000_000),
            make_utxo(tx2.clone(), 1, vec![0x62; 29], 3_000_000),
            make_utxo(vec![0xCC; 32], 2, vec![0x63; 29], 1_000_000),
        ]);
        let mut buf = Vec::new();
        let mut enc = minicbor::Encoder::new(&mut buf);
        enc.array(2).ok();
        enc.array(2).ok();
        enc.bytes(&tx1).ok();
        enc.u32(0).ok();
        enc.array(2).ok();
        enc.bytes(&tx2).ok();
        enc.u32(1).ok();
        let mut dec = minicbor::Decoder::new(&buf);

        let result = handle_utxo_by_txin(
            &super::super::types::NodeStateSnapshot::default(),
            &provider,
            &mut dec,
        );
        match result {
            QueryResult::UtxoByAddress(utxos, _) => {
                assert_eq!(utxos.len(), 2);
            }
            _ => panic!("Expected UtxoByAddress"),
        }
    }
}
