//! UTxO-related query handlers (tags 6, 7, 15).

use std::sync::Arc;
use tracing::debug;

use super::filter::{self, FilterArgError};
use super::types::{
    NodeStateSnapshot, QueryResult, ShelleyBasedEra, UtxoQueryProvider, UtxoSnapshot,
};
use dugite_network::UtxoViewPoint;

/// Handle GetUTxOByAddress (tag 6).
///
/// Argument: `Set Addr`.
pub(crate) fn handle_utxo_by_address(
    state: &NodeStateSnapshot,
    utxo_provider: &Option<Arc<dyn UtxoQueryProvider>>,
    decoder: &mut minicbor::Decoder<'_>,
) -> QueryResult {
    debug!("Query: GetUTxOByAddress");
    let query = "GetUTxOByAddress";
    let Some(era) = ShelleyBasedEra::from_hfc_index(state.era) else {
        return QueryResult::refused(format!("{query}: no Shelley-based era {}", state.era));
    };
    // `GetUTxOByAddress <$> fromEraCBOR @era` (ouroboros-consensus 5.5.0.0
    // `Shelley/Ledger/Query.hs` L843). A repeated address is refused or merged: otherwise a
    // client could name one busy address 8,000 times and be handed 8,000 copies of its UTxO
    // set.
    let read = |d: &mut minicbor::Decoder<'_>, index: usize| read_address(era, d, index);
    let addresses = match filter::filter_arg_era(decoder, query, state.era, read) {
        Ok(Some(addresses)) => addresses,
        Ok(None) => return QueryResult::Error(format!("{query}: no set of addresses")),
        Err(e) => return *e,
    };
    if let Some(provider) = utxo_provider {
        let at = acquired_point(state);
        // One call for the whole set: the provider takes its lock and builds its undo plan
        // once, and stops gathering once the reply would exceed the bound. (A single
        // address's UTxOs are still materialised whole before the check; the bound is
        // checked between addresses and on the total.)
        let Some(all_utxos) =
            provider.utxos_at_addresses_bytes(&addresses, &at, MAX_UTXO_QUERY_ENTRIES)
        else {
            return unpinnable("GetUTxOByAddress", &at);
        };
        // A bound `GetUTxOWhole` does not have. This is a known divergence from Haskell, which
        // has none. Hitting it yields `QueryResult::Error`, which the LocalStateQuery server
        // turns into a protocol error: the client sees the connection torn down, not an
        // error reply it can read.
        if all_utxos.len() > MAX_UTXO_QUERY_ENTRIES {
            return QueryResult::refused(format!(
                "GetUTxOByAddress: result too large (more than {MAX_UTXO_QUERY_ENTRIES} \
                 entries); narrow the set of addresses"
            ));
        }
        utxo_reply(state, all_utxos, "GetUTxOByAddress")
    } else {
        utxo_reply(state, vec![], "GetUTxOByAddress")
    }
}

/// An element of the `Set Addr`: its bytes as the ledger writes them.
///
/// `fromCborBothAddr` (cardano-ledger 8af7a3a915 `Cardano/Ledger/Address.hs` L459-503): an
/// address that does not decode fails the query. Before Babbage the bytes after an address are
/// dropped, and before Conway a pointer out of range is normalised. A reward account is no
/// `Addr` in any era (`headerNonShelleyBits`, L655-668).
fn read_address(
    era: ShelleyBasedEra,
    decoder: &mut minicbor::Decoder<'_>,
    index: usize,
) -> Result<Vec<u8>, FilterArgError> {
    use dugite_primitives::address::Address;
    let bytes = decoder
        .bytes()
        .map_err(|e| filter::err(format!("element {index}: not an address: {e}")))?;
    match Address::from_bytes_at_decoder_version(bytes, era.lowest_protocol_version()) {
        Ok(Address::Reward(_)) => Err(filter::err(format!(
            "element {index}: a reward account is not an address"
        ))),
        Ok(address) => Ok(address.to_bytes()),
        Err(e) => Err(filter::err(format!("element {index}: address: {e}"))),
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
        return QueryResult::refused(format!("{query}: no Shelley-based era {}", state.era));
    };
    for utxo in &utxos {
        if let Some(field) = field_outside_era(era, utxo) {
            return QueryResult::refused(format!(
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
    crate::node::serve::view_point(&state.tip.point)
}

/// The UTxO set at the acquired point cannot be made any more.
///
/// cardano-node cannot get here, because a client holds the set it has acquired, and neither
/// can a node with a UTxO store (`serve::AcquiredUtxos`). The in-memory set has no view to
/// hold, and a set acquired while the store was being restored is not held either: those are
/// made from the live one, for as long as the point is in the volatile window. Answering from
/// the live set as it is would be the silent torn read of #1068, so this refuses.
fn unpinnable(query: &str, at: &UtxoViewPoint) -> QueryResult {
    tracing::warn!(
        query,
        ?at,
        "UTxO query: the acquired chain point has fallen out of the volatile \
         window; refusing to answer from a different ledger point"
    );
    QueryResult::refused(format!(
        "{query}: the acquired chain point is no longer available; \
         re-acquire and retry"
    ))
}

/// The most entries a `GetUTxOByAddress` reply may have (see `handle_utxo_by_address`,
/// which says why that query is bounded). `GetUTxOWhole` is not bounded by it.
pub const MAX_UTXO_QUERY_ENTRIES: usize = 500_000;

/// Handle GetUTxOWhole (tag 7): the entire UTxO set, as cardano-node answers it, whatever
/// its size (`GetUTxOWhole`, ouroboros-consensus `Shelley/Ledger/Query.hs`: the ledger's
/// whole `UTxO era`, no limit). The local socket is the operator's own.
///
/// The set is never held as a list: each entry is read from the provider in `TxIn` order
/// and written straight into the reply (`encoding::UtxoMapWriter`). With `pieces` the reply
/// is given away as it is written and nothing held grows with the set; without, the reply's
/// bytes are the only thing that does. The provider reads the acquired
/// point without holding the ledger lock (`UtxoQueryProvider::utxos_all_in_order`).
///
/// Inside `get_cbor` of `GetCBOR` the reply begins with its length, so the set is read twice:
/// once to measure it, and once to write it.
///
/// `abandoned` is asked before each entry: once it says that nobody waits for the answer
/// (the client has left, or the node stops), the walk ends there.
pub(crate) fn handle_utxo_whole_unless(
    state: &NodeStateSnapshot,
    utxo_provider: &Option<Arc<dyn UtxoQueryProvider>>,
    get_cbor: usize,
    pieces: Option<&tokio::sync::mpsc::Sender<Vec<u8>>>,
    abandoned: &dyn Fn() -> bool,
) -> QueryResult {
    use super::encoding::UtxoMapWriter;
    debug!(get_cbor, "Query: GetUTxOWhole");
    let query = match get_cbor {
        0 => "GetUTxOWhole",
        _ => "GetCBOR: GetUTxOWhole",
    };
    let Some(era) = ShelleyBasedEra::from_hfc_index(state.era) else {
        return QueryResult::refused(format!("{query}: no Shelley-based era {}", state.era));
    };
    let write = |reply: &mut UtxoMapWriter<'_>| match utxo_provider {
        Some(provider) => write_whole(query, state, provider.as_ref(), era, reply, abandoned),
        None => Ok(()),
    };
    let mut reply = match get_cbor {
        0 => UtxoMapWriter::new(era, pieces),
        levels => {
            let mut measured = UtxoMapWriter::measuring(era);
            if let Err(not_answered) = write(&mut measured) {
                return *not_answered;
            }
            UtxoMapWriter::in_cbor(levels, measured.map_len(), era, pieces)
        }
    };
    match write(&mut reply) {
        Ok(()) => match reply.finish() {
            Ok(reply) => QueryResult::UtxoEncoded(reply),
            Err(why) => not_taken(query, why),
        },
        Err(not_answered) => *not_answered,
    }
}

/// Give every output at the acquired point to `reply`, or say why the query is not answered.
fn write_whole(
    query: &str,
    state: &NodeStateSnapshot,
    provider: &dyn UtxoQueryProvider,
    era: ShelleyBasedEra,
    reply: &mut super::encoding::UtxoMapWriter<'_>,
    abandoned: &dyn Fn() -> bool,
) -> Result<(), Box<QueryResult>> {
    use super::encoding::NotTaken;
    let at = acquired_point(state);
    let mut ended: Option<QueryResult> = None;
    // The walk ends at the first output that is not written: nothing after it is read.
    let walked = provider.utxos_all_in_order(&at, &mut |utxo| {
        ended = if abandoned() {
            Some(not_taken(query, NotTaken::ClientLeft))
        } else if let Some(field) = field_outside_era(era, &utxo) {
            // As `utxo_reply`: an output its era's `TxOut` cannot hold refuses the reply.
            Some(QueryResult::refused(format!(
                "{query}: output {}#{} carries {field}, which a {era:?} TxOut cannot hold",
                hex::encode(&utxo.tx_hash),
                utxo.output_index
            )))
        } else {
            let taken = reply.entry(&utxo);
            taken.err().map(|why| not_taken(query, why))
        };
        ended.is_none()
    });
    if walked.is_none() {
        return Err(Box::new(unpinnable(query, &at)));
    }
    ended.map_or(Ok(()), |ended| Err(Box::new(ended)))
}

fn not_taken(query: &str, why: super::encoding::NotTaken) -> QueryResult {
    use super::encoding::NotTaken;
    match why {
        NotTaken::ClientLeft => {
            QueryResult::refused(format!("{query}: stopped, nobody waits for the answer"))
        }
        NotTaken::OtherLength => QueryResult::Error(
            dugite_network::protocol::local_state_query::server::failed_query(format!(
                "{query}: the set was not the same when it was read again"
            )),
        ),
    }
}

/// Handle GetUTxOByTxIn (tag 15).
///
/// Argument: `Set TxIn`, read with `fromEraCBOR @era` (ouroboros-consensus 5.5.0.0
/// `Shelley/Ledger/Query.hs` L852).
pub(crate) fn handle_utxo_by_txin(
    state: &NodeStateSnapshot,
    utxo_provider: &Option<Arc<dyn UtxoQueryProvider>>,
    decoder: &mut minicbor::Decoder<'_>,
) -> QueryResult {
    debug!("Query: GetUTxOByTxIn");
    let query = "GetUTxOByTxIn";
    let inputs = match filter::filter_arg_era(decoder, query, state.era, filter::read_tx_in) {
        Ok(Some(inputs)) => inputs,
        Ok(None) => return QueryResult::Error(format!("{query}: no set of inputs")),
        Err(e) => return *e,
    };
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

    /// The handler for a client that waits for the whole answer.
    fn handle_utxo_whole(
        state: &NodeStateSnapshot,
        utxo_provider: &Option<Arc<dyn UtxoQueryProvider>>,
    ) -> QueryResult {
        handle_utxo_whole_unless(state, utxo_provider, 0, None, &|| false)
    }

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

    /// A `Set Addr` of one address, as every era reads it.
    fn set_of_one(buf: &mut Vec<u8>, address: &[u8]) {
        let mut enc = minicbor::Encoder::new(buf);
        enc.array(1).unwrap().bytes(address).unwrap();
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
            set_of_one(&mut buf, &addr);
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
        set_of_one(&mut buf, &addr);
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
        set_of_one(&mut buf, &addr);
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
        enc.array(8_000).ok();
        for _ in 0..8_000 {
            enc.bytes(&addr).ok();
        }
        let state = |era| super::super::types::NodeStateSnapshot {
            era,
            ..Default::default()
        };
        let ask =
            |era| handle_utxo_by_address(&state(era), &provider, &mut minicbor::Decoder::new(&buf));
        // Babbage merges, Conway refuses.
        match ask(5) {
            QueryResult::UtxoByAddress(utxos, _) => assert_eq!(utxos.len(), 2),
            _ => panic!("Expected UtxoByAddress"),
        }
        assert!(matches!(ask(6), QueryResult::Error(_)));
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
        enc.array(6_001).ok();
        for _ in 0..6_000 {
            enc.array(2).ok();
            enc.bytes(&[7u8; 32]).ok();
            enc.u32(3).ok();
        }
        enc.array(2).ok();
        enc.bytes(&[8u8; 32]).ok();
        enc.u32(0).ok();
        let state = |era| super::super::types::NodeStateSnapshot {
            era,
            ..Default::default()
        };
        // Conway refuses, without asking the provider. Babbage merges.
        let result = handle_utxo_by_txin(&state(6), &as_dyn, &mut minicbor::Decoder::new(&buf));
        assert!(matches!(result, QueryResult::Error(_)));
        assert!(provider.asked_inputs.lock().unwrap().is_empty());
        handle_utxo_by_txin(&state(5), &as_dyn, &mut minicbor::Decoder::new(&buf));
        let asked = provider.asked_inputs.lock().unwrap().clone();
        assert_eq!(asked, vec![(vec![7u8; 32], 3), (vec![8u8; 32], 0)]);
    }

    /// The reply bound: a result over `MAX_UTXO_QUERY_ENTRIES` is refused with an error
    /// (which the server turns into a connection teardown), and exactly the bound is not.
    #[test]
    fn get_utxo_by_address_is_bounded() {
        let ask = |per_address: usize| {
            let provider: Option<Arc<dyn UtxoQueryProvider>> = Some(Arc::new(RecordingProvider {
                asked_inputs: Default::default(),
                per_address,
            }));
            let mut buf = Vec::new();
            set_of_one(&mut buf, &[0x61; 29]);
            handle_utxo_by_address(
                &super::super::types::NodeStateSnapshot::default(),
                &provider,
                &mut minicbor::Decoder::new(&buf),
            )
        };
        match ask(MAX_UTXO_QUERY_ENTRIES + 1) {
            QueryResult::Error(msg) => {
                assert!(msg.contains("result too large"), "{msg}");
                // What the log then says: a refused query with the limit, which a user
                // can act on, and not a decode error.
                use dugite_network::protocol::local_state_query::server::refusal_reason;
                let reason = refusal_reason(&msg).expect("marked as a refusal");
                let shown = dugite_network::error::ProtocolError::QueryRefused {
                    reason: reason.to_string(),
                }
                .to_string();
                assert!(shown.contains("query refused: GetUTxOByAddress"), "{shown}");
                assert!(shown.contains("more than 500000 entries"), "{shown}");
                assert!(!shown.contains("CBOR decode error"), "{shown}");
            }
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
        let addr2 = vec![0x60; 29];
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
        set_of_one(&mut buf, &addr);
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
        let addr = vec![0x60; 29]; // address not in set
        let provider = make_provider(vec![make_utxo(vec![1u8; 32], 0, vec![0x61; 29], 5_000_000)]);
        let mut buf = Vec::new();
        set_of_one(&mut buf, &addr);
        let mut dec = minicbor::Decoder::new(&buf);

        let state = super::super::types::NodeStateSnapshot::default();
        let result = handle_utxo_by_address(&state, &provider, &mut dec);
        match result {
            QueryResult::UtxoByAddress(utxos, _) => assert!(utxos.is_empty()),
            _ => panic!("Expected UtxoByAddress"),
        }
    }

    /// The entries of a `GetUTxOWhole` reply: `0x81`, then the map, definite or not.
    fn whole_entries(result: QueryResult) -> Vec<(Vec<u8>, u32)> {
        let bytes = match result {
            QueryResult::UtxoEncoded(bytes) => bytes,
            other => panic!("expected an encoded UTxO map, got {other:?}"),
        };
        assert_eq!(bytes[0], 0x81, "the HFC wrapper");
        let mut d = minicbor::Decoder::new(&bytes[1..]);
        let len = d.map().expect("a map");
        let mut entries = Vec::new();
        loop {
            match len {
                Some(n) if entries.len() as u64 == n => break,
                None if d.datatype().expect("an entry or the break")
                    == minicbor::data::Type::Break =>
                {
                    d.set_position(d.position() + 1);
                    break;
                }
                _ => {}
            }
            assert_eq!(d.array().expect("a TxIn"), Some(2));
            let hash = d.bytes().expect("the tx id").to_vec();
            let index = d.u32().expect("the index");
            d.skip().expect("the TxOut");
            entries.push((hash, index));
        }
        assert_eq!(d.position(), bytes.len() - 1, "nothing after the map");
        entries
    }

    #[test]
    fn test_utxo_whole_no_provider() {
        let result = handle_utxo_whole(&super::super::types::NodeStateSnapshot::default(), &None);
        assert!(whole_entries(result).is_empty());
    }

    /// Whatever order the provider has them in, the reply has them in `TxIn` order.
    #[test]
    fn test_utxo_whole_returns_all() {
        let provider = make_provider(vec![
            make_utxo(vec![2u8; 32], 1, vec![0x62; 29], 3_000_000),
            make_utxo(vec![1u8; 32], 0, vec![0x61; 29], 5_000_000),
        ]);
        let result = handle_utxo_whole(
            &super::super::types::NodeStateSnapshot::default(),
            &provider,
        );
        assert_eq!(
            whole_entries(result),
            vec![(vec![1u8; 32], 0), (vec![2u8; 32], 1)]
        );
    }

    #[test]
    fn test_utxo_whole_empty_store() {
        let provider = make_provider(vec![]);
        let result = handle_utxo_whole(
            &super::super::types::NodeStateSnapshot::default(),
            &provider,
        );
        assert!(whole_entries(result).is_empty());
    }

    /// The streamed reply is byte for byte the reply of the list encoder, at every size
    /// around the definite/indefinite threshold of `encodeMap` (23).
    #[test]
    fn the_whole_reply_is_the_list_encoders_bytes() {
        let state = super::super::types::NodeStateSnapshot::default();
        let era = ShelleyBasedEra::from_hfc_index(state.era).expect("a Shelley-based era");
        for n in [0usize, 1, 22, 23, 24, 25, 300, 5_000] {
            let utxos: Vec<_> = (0..n)
                .rev()
                .map(|i| {
                    let mut hash = vec![0u8; 32];
                    hash[0..8].copy_from_slice(&(i as u64).to_be_bytes());
                    make_utxo(hash, (i % 3) as u32, vec![0x61; 29], 1_000_000 + i as u64)
                })
                .collect();
            let listed = super::super::encoding::encode_query_result_payload(
                &QueryResult::UtxoByAddress(utxos.clone(), era),
            );
            let provider = make_provider(utxos);
            match handle_utxo_whole(&state, &provider) {
                QueryResult::UtxoEncoded(streamed) => assert_eq!(streamed, listed, "{n} entries"),
                other => panic!("expected an encoded UTxO map, got {other:?}"),
            }
            // The same in pieces, and in `GetCBOR`s one in another.
            for get_cbor in 0..=4 {
                let mut expected = listed.clone();
                for _ in 0..get_cbor {
                    let mut wrapped = vec![0x81];
                    let mut enc = minicbor::Encoder::new(&mut wrapped);
                    enc.tag(minicbor::data::Tag::new(24)).unwrap();
                    enc.bytes(&expected[1..]).unwrap();
                    expected = wrapped;
                }
                let (whole, pieces) = whole_in_pieces(&state, &provider, get_cbor);
                assert_eq!(pieces == 0, n < 5_000, "{n} entries");
                let whole = whole.expect("a reply");
                assert!(whole == expected, "{n} entries, {get_cbor} times GetCBOR");
                let result = handle_utxo_whole_unless(&state, &provider, get_cbor, None, &|| false);
                let QueryResult::UtxoEncoded(at_once) = result else {
                    panic!("expected an encoded UTxO map, got {result:?}");
                };
                assert!(at_once == expected, "{n} entries, {get_cbor} times GetCBOR");
            }
        }
    }

    /// What a client gets of a reply in pieces, and how many pieces came before the end of it.
    fn whole_in_pieces(
        state: &NodeStateSnapshot,
        provider: &Option<Arc<dyn UtxoQueryProvider>>,
        get_cbor: usize,
    ) -> (Result<Vec<u8>, String>, usize) {
        let (pieces_tx, mut pieces) = tokio::sync::mpsc::channel::<Vec<u8>>(1);
        let reader = std::thread::spawn(move || {
            let mut taken = Vec::new();
            while let Some(piece) = pieces.blocking_recv() {
                taken.push(piece);
            }
            taken
        });
        let rest = handle_utxo_whole_unless(state, provider, get_cbor, Some(&pieces_tx), &|| false);
        drop(pieces_tx);
        let taken = reader.join().expect("the reader");
        let whole = match rest {
            QueryResult::UtxoEncoded(rest) => Ok([taken.concat(), rest].concat()),
            QueryResult::Error(why) => Err(why),
            other => panic!("expected the end of a UTxO map, got {other:?}"),
        };
        (whole, taken.len())
    }

    /// The length is sent before the set. If the set is another one when it is read again, that
    /// is a fault of this node, and the reply does not end as if it were whole. It never has more
    /// bytes than it has announced.
    #[test]
    fn a_set_of_another_length_ends_no_reply() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Changing([usize; 2], AtomicUsize);
        impl UtxoQueryProvider for Changing {
            fn utxos_at_address_bytes(
                &self,
                _addr_bytes: &[u8],
                _at: &UtxoViewPoint,
            ) -> Option<Vec<super::super::types::UtxoSnapshot>> {
                Some(vec![])
            }
            fn utxos_all(
                &self,
                _at: &UtxoViewPoint,
            ) -> Option<Vec<super::super::types::UtxoSnapshot>> {
                let n = self.0[self.1.fetch_add(1, Ordering::SeqCst)];
                let output = |i: usize| {
                    let hash = [&(i as u64).to_be_bytes()[..], &[0; 24]].concat();
                    make_utxo(hash, 0, vec![0x61; 29], 1_000_000)
                };
                Some((0..n).map(output).collect())
            }
        }
        let state = super::super::types::NodeStateSnapshot::default();
        for lengths in [
            [5, 6],
            [6, 5],
            [5_000, 5_001],
            [5_001, 5_000],
            [5_000, 9_000],
        ] {
            let changing: Arc<dyn UtxoQueryProvider> =
                Arc::new(Changing(lengths, AtomicUsize::new(0)));
            let (reply, pieces) = whole_in_pieces(&state, &Some(changing), 1);
            let why = reply.expect_err("the lengths differ");
            assert!(why.starts_with("failed: GetCBOR: GetUTxOWhole"), "{why}");
            let most = lengths[0] * 90 / (64 * 1024);
            assert!(pieces <= most, "{lengths:?}: {pieces} of at most {most}");
        }
    }

    /// An acquired point the provider cannot reconstruct is refused, not answered from
    /// another point.
    #[test]
    fn test_utxo_whole_of_an_unreachable_point_is_refused() {
        let provider = make_provider_at(vec![]);
        match handle_utxo_whole(&snapshot_at(7, 7), &provider) {
            QueryResult::Error(msg) => assert!(msg.contains("no longer available"), "{msg}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    /// An output its era's `TxOut` cannot hold refuses the reply, and the walk is told
    /// to stop there: the provider is asked for nothing after it.
    #[test]
    fn test_utxo_whole_stops_at_an_output_its_era_cannot_hold() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Counting(Vec<super::super::types::UtxoSnapshot>, AtomicUsize);
        impl UtxoQueryProvider for Counting {
            fn utxos_at_address_bytes(
                &self,
                _addr_bytes: &[u8],
                _at: &UtxoViewPoint,
            ) -> Option<Vec<super::super::types::UtxoSnapshot>> {
                Some(vec![])
            }
            fn utxos_all_in_order(
                &self,
                _at: &UtxoViewPoint,
                emit: &mut dyn FnMut(super::super::types::UtxoSnapshot) -> bool,
            ) -> Option<()> {
                for utxo in self.0.clone() {
                    self.1.fetch_add(1, Ordering::SeqCst);
                    if !emit(utxo) {
                        break;
                    }
                }
                Some(())
            }
        }
        let mut with_asset = make_utxo(vec![2u8; 32], 0, vec![0x61; 29], 2_000_000);
        with_asset.multi_asset = vec![(vec![7u8; 28], vec![(vec![1u8], 1)])];
        let counting = Arc::new(Counting(
            vec![
                make_utxo(vec![1u8; 32], 0, vec![0x61; 29], 1_000_000),
                with_asset,
                make_utxo(vec![3u8; 32], 0, vec![0x61; 29], 3_000_000),
                make_utxo(vec![4u8; 32], 0, vec![0x61; 29], 4_000_000),
            ],
            AtomicUsize::new(0),
        ));
        let provider: Option<Arc<dyn UtxoQueryProvider>> = Some(counting.clone());
        // Shelley: a `TxOut` holds a coin, no multi-asset value.
        let state = super::super::types::NodeStateSnapshot {
            era: 1,
            ..Default::default()
        };
        match handle_utxo_whole(&state, &provider) {
            QueryResult::Error(msg) => {
                assert!(msg.contains("a multi-asset value"), "{msg}");
                assert!(msg.contains(&hex::encode([2u8; 32])), "{msg}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert_eq!(
            counting.1.load(Ordering::SeqCst),
            2,
            "read past the refusal"
        );
    }

    // ── GetUTxOWhole above the by-address limit ───────────────────────────────

    fn small_utxos(n: usize) -> Vec<super::super::types::UtxoSnapshot> {
        (0..n)
            .map(|i| {
                let mut hash = vec![0u8; 32];
                hash[0..8].copy_from_slice(&(i as u64).to_le_bytes());
                make_utxo(hash, 0, vec![0x61; 29], 1_000_000)
            })
            .collect()
    }

    /// A set of exactly `MAX_UTXO_QUERY_ENTRIES` is answered.
    #[test]
    fn c2_utxo_whole_at_limit_succeeds() {
        let provider = make_provider(small_utxos(MAX_UTXO_QUERY_ENTRIES));
        let result = handle_utxo_whole(
            &super::super::types::NodeStateSnapshot::default(),
            &provider,
        );
        assert_eq!(whole_entries(result).len(), MAX_UTXO_QUERY_ENTRIES);
    }

    /// A set above 500,000 entries is answered whole and in order, as cardano-node
    /// answers it; it was refused, which closed the client's connection. The time is
    /// printed (`--nocapture`): the handler's share, over a provider that holds a list.
    #[test]
    fn utxo_whole_above_the_by_address_limit_is_answered_whole() {
        let n = MAX_UTXO_QUERY_ENTRIES + 100_001;
        let provider = make_provider(small_utxos(n));
        let started = std::time::Instant::now();
        let result = handle_utxo_whole(
            &super::super::types::NodeStateSnapshot::default(),
            &provider,
        );
        eprintln!("GetUTxOWhole of {n} entries: {:?}", started.elapsed());
        let entries = whole_entries(result);
        assert_eq!(entries.len(), n);
        assert!(entries.windows(2).all(|w| w[0] < w[1]), "ascending TxIn");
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
