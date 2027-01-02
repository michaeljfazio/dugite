//! Conversion of the ledger's `Vec<ValidationError>` into the wire-level
//! [`TxValidationError`] that `encode_apply_tx_err` turns into an `ApplyTxErr`.
//!
//! This code used to live, `pub(crate)`, in `dugite-node`'s `serve.rs`.  It moved here unchanged
//! so that the node-diversity conformance harness (#1125) runs the SAME conversion, at the same
//! protocol version, that a real LocalTxSubmission rejection goes through.  The harness then
//! decodes the bytes `encode_apply_tx_err` emits and never consults a hand-written name table.

use dugite_network::TxValidationError;
use dugite_primitives::transaction::Transaction;

/// Turn every failure the ledger raised for `tx` into the single `TxValidationError` the N2C
/// server encodes: one failure stays as it is, several become [`TxValidationError::Multiple`].
///
/// This is the tail of `LedgerTxValidator::validate_tx` (`dugite-node`), extracted so the node
/// and the conformance harness cannot drift apart.  `pv_major` is the CURRENT protocol version
/// (two DELEG failures and the script-integrity mismatch change shape at PV 11).
///
/// `errors` must be non-empty: a rejection with no failure is not a rejection.
pub fn rejection_from_validation_errors(
    errors: Vec<dugite_ledger::validation::ValidationError>,
    tx: &Transaction,
    utxo_view: &impl dugite_ledger::utxo::UtxoLookup,
    pv_major: u64,
) -> TxValidationError {
    let mut mapped: Vec<TxValidationError> =
        enrich_validation_errors(errors, tx, utxo_view, pv_major);
    if mapped.len() == 1 {
        mapped.pop().expect("vec has exactly one element")
    } else {
        TxValidationError::Multiple(mapped)
    }
}

/// The Conway MEMPOOL rule's refusal of a vote by an unelected committee member
/// (`Conway/Rules/Mempool.hs:126-140`, cardano-ledger 95b369053f):
///
/// ```haskell
/// unless (hardforkConwayDisallowUnelectedCommitteeFromVoting protVer) $
///   failOnNonEmpty (unelectedCommitteeVoters committee committeeState votes)
///     (ConwayMempoolFailure . addPrefix . T.pack . show . NE.toList)
/// ```
///
/// `hardforkConwayDisallowUnelectedCommitteeFromVoting pv = pvMajor pv > 10`
/// (`Conway/Era.hs:261-262`), so this runs below PV 11 only; from PV 11 the SAME check
/// is the GOV rule's `UnelectedCommitteeVoters` (`Conway/Rules/Gov.hs:478-481`), which
/// the ledger already raises on every path.
///
/// Call it through [`mempool_only_refusal`]: Haskell does not get to this check when no input
/// of the transaction is in the UTxO.
///
/// `elected` is the set of authorised hot credentials backed by an ENACTED committee
/// member (typed 32-byte hashes), `None` when the context does not carry one.
///
/// Returns the text of the failure. Its list is `show` of the offending credentials in `Set`
/// order (script before key, then hash):
/// `[KeyHashObj (KeyHash {unKeyHash = "..."}),ScriptHashObj (ScriptHash "...")]`.
pub fn mempool_unelected_committee_voters(
    tx: &Transaction,
    elected: Option<&std::collections::HashSet<dugite_primitives::hash::Hash32>>,
    pv_major: u64,
) -> Option<String> {
    use dugite_primitives::credentials::Credential;
    use dugite_primitives::transaction::Voter;
    if pv_major > 10 {
        return None;
    }
    let elected = elected?;
    let mut unelected: Vec<(u8, [u8; 28])> = Vec::new();
    for voter in tx.body.voting_procedures.keys() {
        if let Voter::ConstitutionalCommittee(cred) = voter {
            if !elected.contains(&cred.to_typed_hash32()) {
                let (rank, hash) = match cred {
                    Credential::Script(h) => (0u8, *h.as_bytes()),
                    Credential::VerificationKey(h) => (1u8, *h.as_bytes()),
                };
                unelected.push((rank, hash));
            }
        }
    }
    unelected.sort();
    unelected.dedup();
    if unelected.is_empty() {
        return None;
    }
    let shown: Vec<String> = unelected
        .iter()
        .map(|(rank, h)| {
            let h = hex::encode(h);
            if *rank == 0 {
                format!("ScriptHashObj (ScriptHash \"{h}\")")
            } else {
                format!("KeyHashObj (KeyHash {{unKeyHash = \"{h}\"}})")
            }
        })
        .collect();
    Some(format!(
        "Unelected committee members are not allowed to cast votes: [{}]",
        shown.join(",")
    ))
}

pub use dugite_network::ALL_INPUTS_SPENT_TEXT;

/// A refusal the MEMPOOL rule makes itself, before it runs LEDGER.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MempoolRefusal {
    /// No spending input of the tx is in the UTxO. The rule stops there (`whenFailureFreeDefault`),
    /// so this is the ONLY failure: no LEDGER failure may be reported with it.
    AllInputsSpent,
    /// Votes by unelected committee members, with the text that names them. LEDGER still runs
    /// and its failures follow this one.
    UnelectedCommitteeVoters(String),
}

impl From<MempoolRefusal> for TxValidationError {
    fn from(refusal: MempoolRefusal) -> Self {
        match refusal {
            MempoolRefusal::AllInputsSpent => Self::AllInputsAreSpent,
            MempoolRefusal::UnelectedCommitteeVoters(text) => Self::ConwayMempoolFailure { text },
        }
    }
}

/// The MEMPOOL rule's own refusal of `tx` against the ledger `context` was built from, at
/// protocol version `pv_major`. The one entry point for submission, post-block revalidation,
/// post-rollback revalidation and the forge-time snapshot.
///
/// `mempoolTransition` (cardano-ledger 8af7a3a915 `Conway/Rules/Mempool.hs:114-144`):
///
/// ```haskell
/// let inputs = tx ^. bodyTxL . inputsTxBodyL
///     notAllSpent = any (`Map.member` utxo) inputs
/// notAllSpent ?! ConwayMempoolFailure "All inputs are spent. ..."
/// whenFailureFreeDefault ledgerState $ do
///   unless (hardforkConwayDisallowUnelectedCommitteeFromVoting protVer) $ ...
///   trans @(EraRule "LEDGER" era) $ TRC trc
/// ```
///
/// Only the spending inputs count, whatever the tx's `isValid`, and a tx with none is refused
/// the same way (`any` over the empty set).
///
/// Conway is the first era with the rule: Shelley to Babbage apply and reapply pooled txs with
/// `@"LEDGER"`. Conway uses `@"MEMPOOL"` for both (`Conway.hs:55,57`), and neither check is
/// `lblStatic`, so a revalidation repeats them: a vote leaves the pool when its member stops
/// being elected. Block application does not run the rule, so this must NOT be called there.
///
/// Dijkstra's own rule (cardano-ledger 12.0.1 `Dijkstra/Rules/Mempool.hs`) makes the first check
/// and not the second, which its GOV rule makes, as Conway's does from PV 11. It looks at the
/// inputs of the top-level tx alone: those of its sub-transactions are LEDGER's. The failure is
/// `AllInputsAreSpent` there, a constructor without a text.
pub fn mempool_only_refusal(
    tx: &Transaction,
    context: &dugite_ledger::validation::ValidationContext,
    pv_major: u64,
    utxo_view: &impl dugite_ledger::utxo::UtxoLookup,
) -> Option<MempoolRefusal> {
    // The first protocol version of Conway.
    if pv_major < 9 {
        return None;
    }
    if !tx.body.inputs.iter().any(|i| utxo_view.contains(i)) {
        return Some(MempoolRefusal::AllInputsSpent);
    }
    mempool_unelected_committee_voters(
        tx,
        context.committee_authorized_elected_hot_keys.as_deref(),
        pv_major,
    )
    .map(MempoolRefusal::UnelectedCommitteeVoters)
}

/// Convert a `dugite_primitives::transaction::Voter` into the `(disc, credential_hex)`
/// wire representation used by the GOV predicate failure CBOR encoder.
///
/// Wire discriminators match the Conway CDDL `voter` encoding:
///   0 = CC key, 1 = CC script, 2 = DRep key, 3 = DRep script, 4 = SPO (key only)
fn voter_to_disc_hex(voter: &dugite_primitives::transaction::Voter) -> (u8, String) {
    use dugite_primitives::credentials::Credential;
    use dugite_primitives::transaction::Voter;
    match voter {
        Voter::ConstitutionalCommittee(Credential::VerificationKey(h)) => {
            (0u8, hex::encode(&h.as_bytes()[..28]))
        }
        Voter::ConstitutionalCommittee(Credential::Script(h)) => {
            (1u8, hex::encode(&h.as_bytes()[..28]))
        }
        Voter::DRep(Credential::VerificationKey(h)) => (2u8, hex::encode(&h.as_bytes()[..28])),
        Voter::DRep(Credential::Script(h)) => (3u8, hex::encode(&h.as_bytes()[..28])),
        Voter::StakePool(h32) => {
            // Pool voter: 28 bytes stored in the first 28 bytes of Hash32
            (4u8, hex::encode(&h32.as_bytes()[..28]))
        }
    }
}

/// Convert a `GovActionId` to `"<txhash>#<action_index>"` string.
fn gov_action_id_to_string(id: &dugite_primitives::transaction::GovActionId) -> String {
    format!("{}#{}", id.transaction_id.to_hex(), id.action_index)
}

/// Map a `NetworkId` to the wire byte Haskell's `Network` uses: 0 testnet,
/// 1 mainnet.
fn network_id_to_wire(n: dugite_primitives::network::NetworkId) -> u8 {
    match n {
        dugite_primitives::network::NetworkId::Mainnet => 1,
        _ => 0,
    }
}

/// Map dugite's redeemer-purpose name to the `PlutusPurpose AsIx` wire tag.
///
/// Conway numbering (`ConwayPlutusPurpose`): 0 spending, 1 minting,
/// 2 certifying, 3 rewarding, 4 voting, 5 proposing. An unknown name returns
/// `None` so the caller falls back rather than inventing a tag.
fn redeemer_tag_to_wire(tag: &str) -> Option<u8> {
    match tag.to_ascii_lowercase().as_str() {
        "spend" | "spending" => Some(0),
        "mint" | "minting" => Some(1),
        "cert" | "certifying" => Some(2),
        "reward" | "rewarding" | "withdrawal" => Some(3),
        "vote" | "voting" => Some(4),
        "propose" | "proposing" => Some(5),
        "guarding" => Some(6),
        _ => None,
    }
}

/// A context error with what cardano-node writes of it. The votes, proposals, deposits, intervals
/// and guards are those of the transaction: the error of the ledger does not carry them.
/// `None` if the ledger names something that is not there.
fn context_translation_error(
    error: &dugite_ledger::validation::ContextError,
    tx: &Transaction,
) -> Option<dugite_network::ContextTranslationError> {
    use dugite_ledger::validation::ContextError as K;
    use dugite_ledger::validation::TxOutSource;
    use dugite_network::ContextTranslationError as C;
    use dugite_primitives::credentials::Credential;
    use dugite_serialization as cbor;
    let source = |source: &TxOutSource| match source {
        TxOutSource::FromInput { tx_id, index } => dugite_network::ContextTxOutSource::FromInput {
            tx_id: *tx_id,
            index: *index,
        },
        TxOutSource::FromOutput { index } => {
            dugite_network::ContextTxOutSource::FromOutput { index: *index }
        }
    };
    let body = &tx.body;
    Some(match error {
        K::InlineDatumsNotSupported(output) => C::InlineDatumsNotSupported(source(output)),
        K::VotingProceduresFieldNotSupported => C::VotingProceduresFieldNotSupported {
            cbor: cbor::encode_voting_procedures(&body.voting_procedures),
        },
        K::ProposalProceduresFieldNotSupported => C::ProposalProceduresFieldNotSupported {
            cbor: cbor::encode_proposal_procedures(&body.proposal_procedures),
        },
        K::TreasuryDonationFieldNotSupported(coin) => C::TreasuryDonationFieldNotSupported(*coin),
        K::CurrentTreasuryFieldNotSupported(coin) => C::CurrentTreasuryFieldNotSupported(*coin),
        K::TimeTranslationPastHorizon { slot, horizon } => C::TimeTranslationPastHorizon(format!(
            "PastHorizon: slot {slot} is at or past the horizon {horizon}"
        )),
        K::DirectDepositsNotSupported => C::DirectDepositsNotSupported {
            cbor: cbor::encode_direct_deposits(&body.direct_deposits),
        },
        K::AccountBalanceIntervalsNotSupported => C::AccountBalanceIntervalsNotSupported {
            cbor: cbor::encode_account_balance_intervals(&body.account_balance_intervals),
        },
        K::StartingAccountBalanceIntervalsNotSupported => {
            C::StartingAccountBalanceIntervalsNotSupported {
                cbor: cbor::encode_account_balance_intervals(
                    &body.starting_account_balance_intervals,
                ),
            }
        }
        K::GuardScriptHashesNotSupported => {
            let mut hashes: Vec<[u8; 28]> = Vec::new();
            for guard in &body.guards {
                if let Credential::Script(hash) = guard {
                    if !hashes.contains(&hash.0) {
                        hashes.push(hash.0);
                    }
                }
            }
            C::GuardScriptHashesNotSupported(hashes)
        }
        K::RequiredTopLevelGuardsNotSupported => {
            let mut guards: Vec<&Credential> = body
                .required_top_level_guards
                .iter()
                .map(|g| &g.0)
                .collect();
            guards.sort_by(|a, b| a.cmp_ledger(b));
            guards.dedup();
            let guards = guards.into_iter().map(credential_to_wire);
            C::RequiredTopLevelGuardsNotSupported(guards.collect())
        }
        K::PointerPresentInOutput(output) => C::PointerPresentInOutput(source(output)),
        K::ByronTxOutInContext(output) => C::ByronTxOutInContext(source(output)),
        K::ReferenceInputsNotDisjointFromInputs(both) => not_disjoint(both)?,
        K::UnsupportedScriptInSubTx { language, tx_id } => C::UnsupportedScriptInSubTx {
            language: *language,
            tx_id: hex::decode(tx_id).ok()?.try_into().ok()?,
        },
        K::InSubTransaction { tx_id, error } => C::SubTx {
            tx_id: *tx_id,
            error: Box::new(context_translation_error(error, tx)?),
        },
    })
}

/// A credential as it is on the wire: 0 for a key, 1 for a script, and the hash.
fn credential_to_wire(credential: &dugite_primitives::credentials::Credential) -> (u8, [u8; 28]) {
    use dugite_primitives::credentials::Credential;
    match credential {
        Credential::VerificationKey(hash) => (0, hash.0),
        Credential::Script(hash) => (1, hash.0),
    }
}

/// An encoded `Coin`, which is an `Integer`.
fn wide_coin(coin: u128) -> Vec<u8> {
    dugite_serialization::encode_wide_value(&dugite_primitives::value::WideValue {
        coin,
        multi_asset: Default::default(),
    })
}

/// The failures of Dijkstra's ENTITIES about direct deposits and account balance intervals
/// (cardano-ledger 12.0.1 `Dijkstra/Rules/Entities.hs` L162-169).
fn dijkstra_accounts(
    rule: &'static str,
    accounts: Vec<(String, dugite_ledger::validation::AccountFault)>,
) -> TxValidationError {
    use dugite_ledger::validation::AccountFault as F;
    use dugite_serialization::encode_account_balance_interval as interval;
    let network = accounts.iter().find_map(|(_, fault)| match fault {
        F::NotOf(network) => Some(network_id_to_wire(*network)),
        _ => None,
    });
    let value = |fault: F| match fault {
        F::NotOf(_) => vec![],
        F::NoneForDeposit(amount) => wide_coin(amount.0.into()),
        F::NoneForInterval(demanded) => interval(&demanded),
        F::Outside(balance, demanded) => {
            [vec![0x82], wide_coin(balance.0.into()), interval(&demanded)].concat()
        }
    };
    let accounts = accounts.into_iter();
    TxValidationError::DijkstraEntities {
        rule,
        network,
        accounts: accounts
            .map(|(account, fault)| (account, hex::encode(value(fault))))
            .collect(),
    }
}

/// `both` are inputs as the ledger's errors write them: the id in hex, `#` and the index.
fn not_disjoint(both: &[String]) -> Option<dugite_network::ContextTranslationError> {
    let input = |text: &String| {
        let (id, index) = text.split_once('#')?;
        Some((hex::decode(id).ok()?.try_into().ok()?, index.parse().ok()?))
    };
    let both: Option<Vec<([u8; 32], u32)>> = both.iter().map(input).collect();
    let both = both.filter(|both| !both.is_empty())?;
    Some(dugite_network::ContextTranslationError::ReferenceInputsNotDisjointFromInputs(both))
}

/// #1025: build the full `Vec<TxValidationError>` for a rejected tx,
/// COMBINING same-kind `ValidationError` occurrences into a single
/// byte-correct typed wire arm where the real Haskell predicate failure
/// needs a whole set/collection that dugite raises one entry at a time —
/// and, for two kinds whose payload needs data the raw `ValidationError`
/// never carries, re-deriving that data fresh from the already-decoded
/// `tx` (and, for collateral, the same UTxO view Phase-1 validation used).
///
/// This exists in `dugite-node` specifically because `dugite-ledger`'s
/// validation code (owned by a concurrent session this session) is off
/// limits: none of `ValidationError`'s payloads were widened to make this
/// possible. Everything below is a PURE re-derivation of data the
/// validator already established — it makes no new accept/reject decision,
/// only reshapes already-validated facts into the wire shape Haskell uses.
/// Where that reshape needs data genuinely absent here too (a `ScriptHash`
/// for `MissingRedeemer`, the whole `GovAction` for `MalformedProposal`),
/// the corresponding error is left generic by the per-error fallback below
/// — see the #1025 PR description for the full per-variant table.
pub fn enrich_validation_errors(
    errors: Vec<dugite_ledger::validation::ValidationError>,
    tx: &dugite_primitives::transaction::Transaction,
    utxo_view: &impl dugite_ledger::utxo::UtxoLookup,
    pv_major: u64,
) -> Vec<TxValidationError> {
    use dugite_ledger::validation::ValidationError as VE;
    use dugite_primitives::transaction::GovAction;

    let mut consumed = vec![false; errors.len()];
    let mut mapped: Vec<TxValidationError> = Vec::new();

    // ── MissingRequiredDatumsUTXOW (UTXOW tag 11) ──
    //
    // Haskell's second field is `Map.keysSet (tx witness datums)` — every
    // datum hash the tx's OWN witness set supplies, a pure witness-set
    // derivation independent of which hashes are missing. If it can't be
    // derived faithfully (no preserved raw spans — see the datum-hash
    // re-encoding trap documented on `supplied_datum_hashes`), these
    // occurrences are left generic rather than shipped with a wrong set.
    let missing_idx: Vec<usize> = errors
        .iter()
        .enumerate()
        .filter_map(|(i, e)| matches!(e, VE::MissingDatumWitness(_)).then_some(i))
        .collect();
    if !missing_idx.is_empty() {
        if let Some(provided) = supplied_datum_hashes(tx) {
            let missing = missing_idx
                .iter()
                .map(|&i| match &errors[i] {
                    VE::MissingDatumWitness(h) => h.clone(),
                    _ => unreachable!("filtered above"),
                })
                .collect();
            mapped.push(TxValidationError::MissingRequiredDatumsUTXOW { missing, provided });
            for &i in &missing_idx {
                consumed[i] = true;
            }
        }
    }

    // ── NotAllowedSupplementalDatumsUTXOW (UTXOW tag 12) ──
    //
    // The second field is the supplemental datums the tx DOES supply and may:
    // see `supplied_supplemental_datums`, which hashes the witness datums as
    // the validator did when it raised these.
    let extra_idx: Vec<usize> = errors
        .iter()
        .enumerate()
        .filter_map(|(i, e)| matches!(e, VE::ExtraDatumWitness(_)).then_some(i))
        .collect();
    if !extra_idx.is_empty() {
        let allowed = dugite_ledger::validation::supplied_supplemental_datums(tx, utxo_view)
            .iter()
            .map(|hash| hash.to_hex())
            .collect();
        let extra = extra_idx
            .iter()
            .map(|&i| match &errors[i] {
                VE::ExtraDatumWitness(h) => h.clone(),
                _ => unreachable!("filtered above"),
            })
            .collect();
        mapped.push(TxValidationError::NotAllowedSupplementalDatumsUTXOW { extra, allowed });
        for &i in &extra_idx {
            consumed[i] = true;
        }
    }

    // ── OutputBootAddrAttrsTooBigUTXO (UTXO tag 10) ──
    //
    // `oversized_outputs` already carries the exact tx-body output indices
    // (outputs are an ORDERED sequence, not a set, so this is a direct
    // positional lookup — no UTxO join needed).
    for (i, e) in errors.iter().enumerate() {
        if let VE::OutputBootAddrAttrsTooBig { oversized_outputs } = e {
            let outs: Option<Vec<String>> = oversized_outputs
                .iter()
                .map(|&idx| {
                    // The sentinel names `collateral_return`, which Haskell folds
                    // into the same failure via `allSizedOutputsTxBodyF`.
                    let out = if idx == dugite_ledger::validation::COLLATERAL_RETURN_OUTPUT_INDEX {
                        tx.body.collateral_return.as_ref()
                    } else {
                        tx.body.outputs.get(idx)
                    };
                    out.map(raw_output_hex)
                })
                .collect();
            if let Some(outputs_raw_cbor) = outs {
                mapped.push(TxValidationError::OutputBootAddrAttrsTooBigUTXO { outputs_raw_cbor });
                consumed[i] = true;
            }
        }
    }

    // ── Dijkstra's PtrPresentInCollateralReturn (UTXO tag 22) ──
    for (i, e) in errors.iter().enumerate() {
        let of_this = matches!(e, VE::PtrPresentInCollateralReturn);
        if let Some(output) = tx.body.collateral_return.as_ref().filter(|_| of_this) {
            let output_raw_cbor = raw_output_hex(output);
            mapped.push(TxValidationError::PtrPresentInCollateralReturn { output_raw_cbor });
            consumed[i] = true;
        }
    }

    // ── ScriptsNotPaidUTxOUTXO (UTXO tag 13) ──
    //
    // `ScriptLockedCollateral`'s `inputs` are TxIn refs only; the matching
    // `TxOut` is looked up against the SAME `utxo_view` Phase-1 validation
    // already used (no new trust decision — the input was already resolved
    // once during validation).
    for (i, e) in errors.iter().enumerate() {
        if let VE::ScriptLockedCollateral { inputs } = e {
            let resolved: Option<Vec<(String, String)>> = inputs
                .iter()
                .map(|s| {
                    let txin = parse_tx_input_ref(s)?;
                    let out = utxo_view.lookup(&txin)?;
                    Some((s.clone(), raw_output_hex(&out)))
                })
                .collect();
            if let Some(inputs_outputs) = resolved {
                mapped.push(TxValidationError::ScriptsNotPaidUTxOUTXO { inputs_outputs });
                consumed[i] = true;
            }
        }
    }

    // ── OutputTooBigUTxO (Conway UTXO tag 11) ──
    //
    // Haskell raises ONE `OutputTooBigUTxO (NonEmpty (Int, Int, TxOut era))`
    // for every offending output of the tx, the collateral-return output
    // included (`allSizedOutputsTxBodyF`). dugite raises one
    // `OutputValueTooLarge` per offender, in sequence order; Haskell's
    // `foldl'` PREPENDS, so the wire list is in REVERSE order.
    let output_too_big_idx: Vec<usize> = errors
        .iter()
        .enumerate()
        .filter_map(|(i, e)| matches!(e, VE::OutputValueTooLarge { .. }).then_some(i))
        .collect();
    if !output_too_big_idx.is_empty() {
        let outs: Option<Vec<(u64, u64, String)>> = output_too_big_idx
            .iter()
            .rev()
            .map(|&i| match &errors[i] {
                VE::OutputValueTooLarge {
                    maximum,
                    actual,
                    output_index,
                } => {
                    let out = if *output_index
                        == dugite_ledger::validation::COLLATERAL_RETURN_OUTPUT_INDEX
                    {
                        tx.body.collateral_return.as_ref()
                    } else {
                        tx.body.outputs.get(*output_index)
                    };
                    out.map(|o| (*actual, *maximum, raw_output_hex(o)))
                }
                _ => unreachable!("filtered above"),
            })
            .collect();
        if let Some(outputs) = outs {
            mapped.push(TxValidationError::OutputTooBigUTxO { outputs });
            for &i in &output_too_big_idx {
                consumed[i] = true;
            }
        }
    }

    // ── BabbageOutputTooSmallUTxO (Conway UTXO tag 21) ──
    //
    // Haskell aggregates EVERY offending output in the tx into ONE
    // `NonEmpty (TxOut era, Coin)` failure; dugite's Phase-1 validator
    // raises one `ValidationError::OutputTooSmall` PER offending output
    // (carrying its `output_index` into `tx.body.outputs`), so this groups
    // every occurrence from a single `validate_transaction` call back into
    // the one Haskell-shaped failure — same aggregation pattern as
    // `OutputBootAddrAttrsTooBigUTXO` above, except each `ValidationError`
    // here already carries its own index rather than one error carrying
    // many.
    let output_too_small_idx: Vec<usize> = errors
        .iter()
        .enumerate()
        .filter_map(|(i, e)| matches!(e, VE::OutputTooSmall { .. }).then_some(i))
        .collect();
    if !output_too_small_idx.is_empty() {
        let outs: Option<Vec<(String, u64)>> = output_too_small_idx
            .iter()
            .map(|&i| match &errors[i] {
                VE::OutputTooSmall {
                    minimum,
                    output_index,
                    ..
                } => {
                    // The sentinel index points at `collateral_return`, which
                    // Haskell folds into the SAME `BabbageOutputTooSmallUTxO`
                    // via `allSizedOutputsTxBodyF`.
                    let out = if *output_index
                        == dugite_ledger::validation::COLLATERAL_RETURN_OUTPUT_INDEX
                    {
                        tx.body.collateral_return.as_ref()
                    } else {
                        tx.body.outputs.get(*output_index)
                    };
                    out.map(|o| (raw_output_hex(o), *minimum))
                }
                _ => unreachable!("filtered above"),
            })
            .collect();
        if let Some(outputs) = outs {
            mapped.push(TxValidationError::BabbageOutputTooSmallUTxO { outputs });
            for &i in &output_too_small_idx {
                consumed[i] = true;
            }
        }
    }

    // ── CollectErrors [BadTranslation ctx] (UTXOS tag 1) ──
    //
    // A V1/V2 context cannot hold votes or proposals, and Haskell's error carries the
    // transaction's OWN `VotingProcedures` / `OSet ProposalProcedure`: they are re-read
    // from the transaction here rather than copied into every ledger error.
    //
    // The scripts of a sub-transaction are collected with those of the top level
    // (`plutusScriptsWithContextDijkstraStAnnTx`, cardano-ledger 12.0.1 `Dijkstra/UTxO.hs`
    // L310-329), so an error of theirs is not among the failures of the sub-transactions. The
    // first level with an error gives the only one.
    let mut told = false;
    for (i, e) in errors.iter().enumerate() {
        let of_a_sub = match e {
            VE::InSubTransaction { error, .. } => Some(&**error),
            _ => None,
        };
        let error = match of_a_sub.unwrap_or(e) {
            VE::Phase2ContextError(c) => context_translation_error(c, tx),
            VE::ReferenceInputsNotDisjointFromInputs(both) if of_a_sub.is_some() => {
                not_disjoint(both)
            }
            _ => continue,
        };
        let Some(error) = error else { continue };
        if tx.body.sub_transactions.is_empty() || !std::mem::replace(&mut told, true) {
            mapped.push(TxValidationError::BadTranslation { error });
        }
        consumed[i] = true;
    }

    // ── ConwayWdrlNotDelegatedToDRep (LEDGER tag 4) ──
    //
    // `validateWithdrawalsDelegated` raises ONE failure over every key-credential reward
    // account that is not DRep-delegated, in `Map` order of the withdrawals
    // (`Conway/Rules/Ledger.hs:483-498`, cardano-ledger 95b369053f). dugite raises one per
    // account; they are merged here into the one `NonEmpty (KeyHash Staking)`.
    {
        let idx: Vec<usize> = errors
            .iter()
            .enumerate()
            .filter_map(|(i, e)| matches!(e, VE::WdrlNotDelegatedToDRep { .. }).then_some(i))
            .collect();
        if !idx.is_empty() {
            let key_hashes: Vec<String> = idx
                .iter()
                .map(|&i| match &errors[i] {
                    VE::WdrlNotDelegatedToDRep { credential_hash } => {
                        credential_hash.chars().take(56).collect()
                    }
                    _ => unreachable!("filtered above"),
                })
                .collect();
            mapped.push(TxValidationError::WdrlNotDelegatedToDRep { key_hashes });
            for i in idx {
                consumed[i] = true;
            }
        }
    }

    // ── InvalidWitnessesUTXOW (UTXOW tag 1) ──
    //
    // `validateVerifiedWits` raises ONE `InvalidWitnessesUTXOW (NonEmpty (VKey))`
    // over `failed <> failedBootstrap` (`Shelley/Rules/Utxow.hs:404-418`,
    // cardano-ledger 95b369053f): the vkey witnesses in `Set WitVKey` order
    // (key hash, then signature hash), then the bootstrap witnesses in
    // `Set BootstrapWitness` order (`bootstrapWitKeyHash`). dugite raises one
    // `InvalidWitnessKey` per failing witness, carrying those sort keys.
    {
        // (bootstrap, sort key, tie-break, vkey)
        type BadWitness = (bool, [u8; 28], [u8; 32], [u8; 32]);
        let mut bad: Vec<BadWitness> = Vec::new();
        let mut idx: Vec<usize> = Vec::new();
        for (i, e) in errors.iter().enumerate() {
            if let VE::InvalidWitnessKey {
                vkey,
                sort_key,
                tiebreak,
                bootstrap,
            } = e
            {
                bad.push((*bootstrap, *sort_key, *tiebreak, *vkey));
                idx.push(i);
            }
        }
        if !bad.is_empty() {
            bad.sort();
            // A `Set` holds one of two witnesses that compare equal.
            bad.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1 && a.2 == b.2);
            mapped.push(TxValidationError::InvalidWitnessesUTXOW {
                vkeys: bad.iter().map(|(_, _, _, k)| hex::encode(k)).collect(),
            });
            for i in idx {
                consumed[i] = true;
            }
        }
    }

    // ── MissingVKeyWitnessesUTXOW (UTXOW tag 2) / MissingScriptWitnessesUTXOW (tag 3) ──
    //
    // `validateNeededWitnesses` raises ONE `MissingVKeyWitnessesUTXOW` over
    // `Set.difference needed provided` (`Shelley/Rules/Utxow.hs:431-434`), and
    // `babbageMissingScripts` ONE `MissingScriptWitnessesUTXOW`
    // (`Babbage/Rules/Utxow.hs:200-208`). dugite finds each missing hash while
    // walking one source of need at a time (inputs, collateral, withdrawals,
    // certificates, votes, required signers; for scripts also mint and proposals), so the
    // hashes are gathered back into the one set here. If ANY hash does not parse
    // as 28 bytes (the Byron-root "unparseable" marker), the whole group is left
    // to the per-error arm: a set missing a member would be a wrong report.
    {
        let mut vkey_idx: Vec<usize> = Vec::new();
        let mut vkey_hashes: Vec<String> = Vec::new();
        let mut vkey_ok = true;
        let mut script_idx: Vec<usize> = Vec::new();
        let mut script_hashes: Vec<String> = Vec::new();
        let mut script_ok = true;
        for (i, e) in errors.iter().enumerate() {
            match e {
                // `reqSignerHashes` is a 32-byte-wide padding of a 28-byte hash.
                VE::MissingRequiredSigner(h) => {
                    vkey_idx.push(i);
                    match h.get(..56).filter(|_| h.len() == 56 || h.len() == 64) {
                        Some(h28) if hex::decode(h28).is_ok() => vkey_hashes.push(h28.to_string()),
                        _ => vkey_ok = false,
                    }
                }
                VE::MissingInputWitness(h)
                | VE::MissingGenesisDelegateWitness(h)
                | VE::MissingCertificateWitness(h)
                | VE::MissingWithdrawalWitness(h) => {
                    vkey_idx.push(i);
                    if h.len() == 56 && hex::decode(h).is_ok() {
                        vkey_hashes.push(h.clone());
                    } else {
                        vkey_ok = false;
                    }
                }
                VE::MissingScriptWitness(h)
                | VE::MissingCertificateScriptWitness(h)
                | VE::MissingWithdrawalScriptWitness(h) => {
                    script_idx.push(i);
                    if h.len() == 56 && hex::decode(h).is_ok() {
                        script_hashes.push(h.clone());
                    } else {
                        script_ok = false;
                    }
                }
                _ => {}
            }
        }
        if !vkey_idx.is_empty() && vkey_ok {
            mapped.push(TxValidationError::MissingVKeyWitnessesUTXOW {
                key_hashes: vkey_hashes,
            });
            for i in vkey_idx {
                consumed[i] = true;
            }
        }
        if !script_idx.is_empty() && script_ok {
            // `NonEmptySet ScriptHash`: ascending, a hash needed for two purposes once.
            script_hashes.sort_unstable();
            script_hashes.dedup();
            mapped.push(TxValidationError::MissingScriptWitnessesUTXOW { script_hashes });
            for i in script_idx {
                consumed[i] = true;
            }
        }
    }

    // ── MissingTxBodyMetadataHash (UTXOW tag 5) / MissingTxMetadata (tag 6) ──
    //
    // `validateMetadata` (`Shelley/Rules/Utxow.hs:438-451`): auxiliary data with
    // no body hash fails `MissingTxBodyMetadataHash (hashTxAuxData md)`, a body
    // hash with no auxiliary data fails `MissingTxMetadata mdh`. The first needs
    // the hash of the auxiliary data's ORIGINAL bytes; with none kept (a locally
    // built transaction) it is left generic rather than hashed over a re-encode.
    for (i, e) in errors.iter().enumerate() {
        match e {
            VE::AuxiliaryDataWithoutHash => {
                if let Some(raw) = tx
                    .auxiliary_data
                    .as_ref()
                    .and_then(|a| a.raw_cbor.as_deref())
                {
                    mapped.push(TxValidationError::MissingTxBodyMetadataHashUTXOW {
                        hash: dugite_primitives::hash::blake2b_256(raw).to_hex(),
                    });
                    consumed[i] = true;
                }
            }
            VE::AuxiliaryDataHashWithoutData => {
                if let Some(declared) = tx.body.auxiliary_data_hash.as_ref() {
                    mapped.push(TxValidationError::MissingTxMetadataUTXOW {
                        hash: declared.to_hex(),
                    });
                    consumed[i] = true;
                }
            }
            _ => {}
        }
    }

    // ── ExtraRedeemersUTXOW (UTXOW tag 15) ──
    //
    // `hasExactSetOfRedeemers` raises ONE `ExtraRedeemers (NonEmpty (PlutusPurpose
    // AsIx))` over every supplied redeemer that no needed script answers, in
    // `Map.keys` order of the redeemers (`Alonzo/Rules/Utxow.hs:251-274`,
    // cardano-ledger 95b369053f): `Ord (ConwayPlutusPurpose AsIx)`, i.e. spending,
    // minting, certifying, rewarding, voting, proposing, each by index. A redeemer
    // that points at nothing at all (index past the end) is just an extra redeemer:
    // Haskell has no separate predicate for it, so dugite's out-of-range check and
    // its extra-redeemer check describe the SAME redeemer and are merged here.
    // An unknown purpose name abandons the aggregate.
    {
        let mut purposes: Vec<(u8, u32)> = Vec::new();
        let mut idx: Vec<usize> = Vec::new();
        let mut ok = true;
        for (i, e) in errors.iter().enumerate() {
            let (tag, index) = match e {
                VE::ExtraRedeemer { tag, index } => (tag, *index),
                VE::RedeemerIndexOutOfRange { tag, index, .. } => (tag, *index),
                _ => continue,
            };
            idx.push(i);
            match redeemer_tag_to_wire(tag) {
                Some(t) => purposes.push((t, index)),
                None => ok = false,
            }
        }
        if !idx.is_empty() && ok {
            purposes.sort_unstable();
            purposes.dedup();
            mapped.push(TxValidationError::ExtraRedeemersUTXOW { purposes });
            for i in idx {
                consumed[i] = true;
            }
        }
    }

    // ── MissingRedeemersUTXOW (UTXOW tag 10) ──
    //
    // Haskell raises ONE `MissingRedeemers (NonEmpty (PlutusPurpose AsItem era,
    // ScriptHash))` carrying every missing purpose; dugite raises one error per
    // purpose, so they aggregate into a single frame.
    //
    // ORDER: `hasExactSetOfRedeemers` (`Alonzo/Rules/Utxow.hs:251-274`,
    // cardano-ledger 95b369053f) keeps `scriptsNeeded`'s own order, and
    // `getConwayScriptsNeeded` (`Conway/UTxO.hs:62-73`) is spending, withdrawing,
    // certifying, minting, voting, proposing, each by its index. dugite raises
    // them in a different order (minting before certifying), so the entries are
    // sorted by (purpose rank, index) here.
    //
    // The ScriptHash travels on the ValidationError itself — every raise site
    // already had it. The ITEM is re-derived here by (tag, index) using the SAME
    // ordering the raise site indexed by, which is documented at each site in
    // `dugite_ledger::validation::collateral`:
    //
    //   Spend   the spent input, carried on the error
    //   Mint    `body.mint.keys().enumerate()`                 (BTreeMap order)
    //   Cert    raw positional index into `body.certificates`
    //   Reward  `ledger_ordered_withdrawal_accounts(&body.withdrawals)` (AccountAddress order)
    //   Vote    `ledger_ordered_voters(&body.voting_procedures)`        (Voter order)
    //   Propose raw positional index into `body.proposal_procedures`
    //
    // Every one of those is a deterministic order over a container this
    // function has in hand, so the lookup cannot name a different item than
    // the validator meant. If ANY entry fails to resolve, the whole aggregate
    // is abandoned and every occurrence falls through to the generic arm —
    // a frame naming the wrong input would be worse than a free-text reason.
    {
        let missing_redeemer_idx: Vec<usize> = errors
            .iter()
            .enumerate()
            .filter_map(|(i, e)| {
                matches!(
                    e,
                    VE::MissingRedeemer { .. } | VE::MissingSpendRedeemer { .. }
                )
                .then_some(i)
            })
            .collect();
        if !missing_redeemer_idx.is_empty() {
            type Entry = (u8, u32, dugite_network::PlutusPurposeItem, String);
            let mut entries: Vec<Entry> = Vec::new();
            let mut all_resolved = true;
            for &i in &missing_redeemer_idx {
                let resolved = match &errors[i] {
                    VE::MissingSpendRedeemer {
                        index,
                        script_hash,
                        input,
                    } => Some((
                        0u8,
                        *index,
                        dugite_network::PlutusPurposeItem::Spending {
                            tx_in: input.clone(),
                        },
                        script_hash.clone(),
                    )),
                    VE::MissingRedeemer {
                        tag,
                        index,
                        script_hash,
                    } => {
                        let ix = *index as usize;
                        let rank_item = match tag.as_str() {
                            "Reward" => dugite_primitives::redeemer_order::ledger_ordered_withdrawal_accounts(
                                &tx.body.withdrawals,
                            )
                            .get(ix)
                            .map(|a| {
                                (
                                    1u8,
                                    dugite_network::PlutusPurposeItem::Withdrawing {
                                        account: hex::encode(a.as_slice()),
                                    },
                                )
                            }),
                            "Cert" => tx.body.certificates.get(ix).map(|c| {
                                (
                                    2u8,
                                    dugite_network::PlutusPurposeItem::Certifying(Box::new(
                                        c.clone(),
                                    )),
                                )
                            }),
                            "Mint" => tx.body.mint.keys().nth(ix).map(|p| {
                                (
                                    3u8,
                                    dugite_network::PlutusPurposeItem::Minting {
                                        policy_id: p.to_hex(),
                                    },
                                )
                            }),
                            "Vote" => dugite_primitives::redeemer_order::ledger_ordered_voters(
                                &tx.body.voting_procedures,
                            )
                            .get(ix)
                            .map(|v| {
                                (
                                    4u8,
                                    dugite_network::PlutusPurposeItem::Voting(Box::new(
                                        (*v).clone(),
                                    )),
                                )
                            }),
                            "Propose" => tx.body.proposal_procedures.get(ix).map(|p| {
                                (
                                    5u8,
                                    dugite_network::PlutusPurposeItem::Proposing(Box::new(
                                        p.clone(),
                                    )),
                                )
                            }),
                            // An unrecognised tag must NOT be guessed at.
                            _ => None,
                        };
                        rank_item.map(|(rank, item)| (rank, *index, item, script_hash.clone()))
                    }
                    _ => unreachable!("filtered above"),
                };
                match resolved {
                    Some(entry) => entries.push(entry),
                    None => {
                        all_resolved = false;
                        break;
                    }
                }
            }
            if all_resolved && !entries.is_empty() {
                entries.sort_by_key(|(rank, index, _, _)| (*rank, *index));
                mapped.push(TxValidationError::MissingRedeemersUTXOW {
                    entries: entries
                        .into_iter()
                        .map(|(_, _, item, sh)| (item, sh))
                        .collect(),
                });
                for &i in &missing_redeemer_idx {
                    consumed[i] = true;
                }
            }
        }
    }

    // ── MalformedProposalGOV (GOV tag 1) ──
    //
    // Haskell's payload is the WHOLE `GovAction`, one failure per offending
    // proposal. `ValidationError::MalformedProposal` now carries the proposal's
    // INDEX (#1025), so this is a direct positional lookup into
    // `tx.body.proposal_procedures` — the same shape as the
    // `OutputBootAddrAttrsTooBigUTXO` enrichment below.
    //
    // The index is what makes this well-defined for a multi-proposal tx. The
    // alternative considered and rejected was re-deriving `ppuWellFormed` here,
    // which would duplicate a ~30-field structural check in a second place and
    // could disagree with the validator that actually made the decision.
    for (i, e) in errors.iter().enumerate() {
        if let VE::MalformedProposal { proposal_index, .. } = e {
            if let Some(p) = tx.body.proposal_procedures.get(*proposal_index) {
                mapped.push(TxValidationError::MalformedProposalGOV {
                    action: Box::new(p.gov_action.clone()),
                });
                consumed[i] = true;
            }
            // Out-of-range index: fall through to the generic arm rather than
            // ship a frame describing the wrong proposal.
        }
    }

    // ── ZeroTreasuryWithdrawalsGOV (GOV tag 15) ──
    //
    // Haskell raises ONE `ZeroTreasuryWithdrawals (GovAction era)` PER
    // offending proposal — dugite's `offending_proposals` aggregates into a
    // single marker with no correlation back to a specific proposal, so
    // this re-derives the zero-sum condition directly from
    // `tx.body.proposal_procedures` (mirroring
    // `is_treasury_withdrawals_zero_sum`'s PV==9 bootstrap skip) rather
    // than trying to match strings back to proposals.
    if errors
        .iter()
        .any(|e| matches!(e, VE::ZeroTreasuryWithdrawals { .. }))
    {
        let mut any_built = false;
        for p in &tx.body.proposal_procedures {
            if let GovAction::TreasuryWithdrawals {
                withdrawals,
                policy_hash,
            } = &p.gov_action
            {
                let sum: u128 = withdrawals.values().map(|c| c.0 as u128).sum();
                if sum == 0 && pv_major != 9 {
                    mapped.push(TxValidationError::ZeroTreasuryWithdrawalsGOV {
                        withdrawals: withdrawals
                            .iter()
                            .map(|(a, c)| (hex::encode(a), c.0))
                            .collect(),
                        policy_hash: policy_hash.as_ref().map(|h| hex::encode(h.as_ref())),
                    });
                    any_built = true;
                }
            }
        }
        if any_built {
            for (i, e) in errors.iter().enumerate() {
                if matches!(e, VE::ZeroTreasuryWithdrawals { .. }) {
                    consumed[i] = true;
                }
            }
        }
    }

    // Everything not combined above goes through the existing per-error
    // mapping (typed where #979/#1025 already cover it, generic otherwise).
    let mut interval_reported = false;
    for (i, e) in errors.into_iter().enumerate() {
        // `failureUnless (inInterval slot (txb ^. vldtTxBodyL)) $ OutsideValidityIntervalUTxO
        // (txb ^. vldtTxBodyL) slot` (cardano-ledger 8af7a3a915, `Allegra/Rules/Utxo.hs`
        // L242-244): one failure with the tx's whole interval, also when an empty interval
        // violates both bounds.
        if let VE::TtlExpired { current_slot, .. } | VE::NotYetValid { current_slot, .. } = e {
            if !std::mem::replace(&mut interval_reported, true) {
                mapped.push(TxValidationError::OutsideValidityInterval {
                    invalid_before: tx.body.validity_interval_start.map(|s| s.0),
                    invalid_hereafter: tx.body.ttl.map(|s| s.0),
                    current_slot,
                });
            }
            continue;
        }
        if !consumed[i] {
            mapped.push(convert_validation_error_at_pv(e, pv_major));
        }
    }
    mapped
}

/// Every datum hash the tx's OWN witness set supplies — `Map.keysSet`
/// applied to Haskell's `TxDats`, needed by `MissingRequiredDatumsUTXOW`'s
/// second field.
///
/// Prefers the raw per-element CBOR spans (`plutus_data_element_spans`) the
/// SAME way `dugite-ledger`'s own datum validation does: on-chain datums
/// are frequently non-canonically encoded, and Haskell memoises + hashes
/// the ORIGINAL bytes, never a re-encoding (see the crate-wide
/// `crypto-output-cbor-reencode` lesson). Returns `None` — rather than a
/// hash set built from a lossy re-encode — when those spans aren't
/// available, so the caller can fall back to leaving the occurrence
/// generic instead of shipping a wrong set.
fn supplied_datum_hashes(tx: &dugite_primitives::transaction::Transaction) -> Option<Vec<String>> {
    // No datums supplied: the set is empty, whatever raw bytes were kept.
    if tx.witness_set.plutus_data.is_empty() {
        return Some(Vec::new());
    }
    let spans = tx
        .witness_set
        .raw_plutus_data_cbor
        .as_deref()
        .and_then(dugite_serialization::plutus_data_element_spans)?;
    if spans.len() != tx.witness_set.plutus_data.len() {
        return None;
    }
    Some(
        spans
            .iter()
            .map(|raw| dugite_primitives::hash::blake2b_256(raw).to_hex())
            .collect(),
    )
}

/// Hex-encoded CBOR of a `TransactionOutput` as a predicate failure carries
/// it: Haskell's `EncCBOR (BabbageTxOut era)` re-encodes the decoded output
/// and is not `MemoBytes`, so the envelope follows the output's contents, not
/// the form it was written in. An inline datum and a native reference script
/// keep their original bytes, as Haskell's `BinaryData` and `MemoBytes` do.
/// See [`dugite_serialization::encode_ledger_transaction_output`].
fn raw_output_hex(output: &dugite_primitives::transaction::TransactionOutput) -> String {
    hex::encode(dugite_serialization::encode_ledger_transaction_output(
        output,
    ))
}

/// Parse dugite's `"<txhash>#<index>"` `TransactionInput::Display` format
/// back into a real `TransactionInput` for a UTxO lookup.
fn parse_tx_input_ref(s: &str) -> Option<dugite_primitives::transaction::TransactionInput> {
    let (hash_hex, idx_str) = s.rsplit_once('#')?;
    let transaction_id = dugite_primitives::hash::Hash32::from_hex(hash_hex).ok()?;
    let index: u32 = idx_str.parse().ok()?;
    Some(dugite_primitives::transaction::TransactionInput {
        transaction_id,
        index,
    })
}

/// Convert a ledger `ValidationError` into the network-facing
/// `TxValidationError`, at the CURRENT protocol version.
///
/// The protocol version is load-bearing, not decoration. Two DELEG failures
/// changed shape at PV 11 (`hardforkConwayDELEGIncorrectDepositsAndRefunds`):
/// below it, an incorrect stake-key deposit OR refund is
/// `IncorrectDepositDELEG Coin` (tag 1, carrying only the supplied value);
/// from PV 11 they split into `DepositIncorrectDELEG` (tag 7) and
/// `RefundIncorrectDELEG` (tag 8), each carrying a full `Mismatch`.
///
/// Every real network runs PV 10 today, so emitting only the PV>=11 form would
/// mean the reachable case degrades while the implemented arms are dead code —
/// exactly the inversion #978 found in the withdrawal path.
pub fn convert_validation_error_at_pv(
    e: dugite_ledger::validation::ValidationError,
    pv_major: u64,
) -> TxValidationError {
    use dugite_ledger::validation::ValidationError as VE;
    // Pre-PV11 collapses both mismatches onto ONE constructor carrying only
    // the supplied amount. Handle them here so the main table stays a plain
    // 1:1 map.
    if pv_major <= 10 {
        match e {
            VE::StakeRegistrationDepositMismatch { declared, .. } => {
                return TxValidationError::IncorrectDepositDELEG { supplied: declared };
            }
            VE::StakeDeregistrationRefundMismatch { declared, .. } => {
                // Upstream reports the REFUND through the same
                // `IncorrectDepositDELEG` constructor pre-PV11 — there is no
                // separate refund tag before the split.
                return TxValidationError::IncorrectDepositDELEG { supplied: declared };
            }
            other => return convert_validation_error(other),
        }
    }
    // #1058: the script-integrity-hash mismatch also splits at PV 11.
    // `checkScriptIntegrityHash` chooses
    //   pv < 11  -> PPViewHashesDontMatch mismatch                    (UTXOW 13)
    //   pv >= 11 -> ScriptIntegrityHashMismatch mismatch preimage      (UTXOW 18)
    // and the two differ in tag AND payload shape (13 flattens the Mismatch via
    // ToGroup; 18 nests it and adds a third field). dugite emitted 13 at every
    // PV, which is wrong on preview/PV11 — the #978 inversion.
    // `expectedScriptIntegrity` is `originalBytes <$> scriptIntegrity` (cardano-ledger 12.0.1
    // `Alonzo/Rules/Utxow.hs` L278-298).
    if let Some((declared, computed, preimage)) = script_integrity_mismatch(&e) {
        return TxValidationError::ScriptIntegrityHashMismatchUTXOW {
            supplied: declared,
            expected: computed,
            expected_bytes: preimage.cloned(),
        };
    }
    convert_validation_error(e)
}

/// The three ways in which the declared integrity hash is not the one of the transaction, as
/// Haskell's `Mismatch` has them: the hash that the transaction declares, the one it should, and
/// what that is the hash of.
fn script_integrity_mismatch(
    e: &dugite_ledger::validation::ValidationError,
) -> Option<(
    Option<String>,
    Option<String>,
    Option<&dugite_ledger::validation::ScriptIntegrityBytes>,
)> {
    use dugite_ledger::validation::ValidationError as VE;
    match e {
        // The ledger calls the declared hash `expected`, and the one it computes `actual`.
        VE::ScriptDataHashMismatch {
            expected,
            actual,
            preimage,
        } => Some((Some(expected.clone()), Some(actual.clone()), Some(preimage))),
        VE::UnexpectedScriptDataHash { declared } => Some((Some(declared.clone()), None, None)),
        VE::MissingScriptDataHash { computed, preimage } => {
            Some((None, Some(computed.clone()), Some(preimage)))
        }
        _ => None,
    }
}

/// Convert a ledger `ValidationError` into the network-facing `TxValidationError`.
///
/// PV-independent mappings only — see [`convert_validation_error_at_pv`] for
/// the two that are gated.
pub fn convert_validation_error(
    e: dugite_ledger::validation::ValidationError,
) -> TxValidationError {
    use dugite_ledger::validation::ValidationError as VE;
    if let Some((actual, expected, _)) = script_integrity_mismatch(&e) {
        return TxValidationError::ScriptDataHashMismatch { expected, actual };
    }
    match e {
        VE::NoInputs => TxValidationError::NoInputs,
        VE::OutsideForecast { slot } => TxValidationError::OutsideForecast { slot },
        VE::BadInputsUTxO(inputs) => TxValidationError::BadInputsUTxO {
            inputs: inputs.iter().map(|i| i.to_string()).collect(),
        },
        VE::ValueNotConserved {
            inputs,
            outputs,
            fee,
            consumed,
            produced,
        } => TxValidationError::ValueNotConserved {
            inputs,
            outputs,
            fee,
            consumed,
            produced,
        },
        VE::FeeTooSmall { minimum, actual } => TxValidationError::FeeTooSmall { minimum, actual },
        VE::OutputTooSmall {
            minimum, actual, ..
        } => TxValidationError::OutputTooSmall { minimum, actual },
        VE::TxTooLarge { maximum, actual } => TxValidationError::TxTooLarge { maximum, actual },
        VE::MissingRequiredSigner(signer) => TxValidationError::MissingRequiredSigner { signer },
        VE::MissingWitness(input) => TxValidationError::MissingWitness { input },
        // Without the tx only the violated bound is known; `enrich_validation_errors` has the
        // tx and reports both.
        VE::TtlExpired { current_slot, ttl } => TxValidationError::OutsideValidityInterval {
            invalid_before: None,
            invalid_hereafter: Some(ttl),
            current_slot,
        },
        VE::NotYetValid {
            current_slot,
            valid_from,
        } => TxValidationError::OutsideValidityInterval {
            invalid_before: Some(valid_from),
            invalid_hereafter: None,
            current_slot,
        },
        // `ValidationError::ScriptFailed` has exactly ONE producer —
        // `phase2_admission_error`, for `is_valid = true` + a genuine evaluation
        // failure — so it maps to the dedicated phase-2 carrier and gets the
        // typed `ValidationTagMismatch … FailedUnexpectedly` wire class (#1053).
        //
        // It deliberately does NOT ride `TxValidationError::ScriptFailed`: that
        // network variant is the free-text catch-all for ~20 unrelated
        // rejections below, and a typed phase-2 class stamped on all of them
        // would be worse than the generic fallback (#979).
        VE::ScriptFailed(reason) => TxValidationError::Phase2ScriptsFailedUnexpectedly {
            messages: vec![reason],
        },
        VE::InsufficientCollateral { balance, required } => {
            TxValidationError::InsufficientCollateral { balance, required }
        }
        VE::NoCollateralInputs => TxValidationError::NoCollateralInputs,
        VE::TooManyCollateralInputs { max, actual } => {
            TxValidationError::TooManyCollateralInputs { max, actual }
        }
        // No dedicated wire variant yet (dugite issue #1024, tracked
        // alongside #979's "generic rejections" backlog) — falls back to the
        // same generic-reason pattern already used for `MalformedProposal`
        // below. The transaction is still correctly rejected; only the
        // MsgRejectTx REASON is generic rather than a byte-exact
        // `ConwayLedgerPredFailure` tag-6 frame.
        VE::RefScriptsSizeTooBig { maximum, actual } => {
            TxValidationError::ConwayTxRefScriptsSizeTooBig { maximum, actual }
        }
        VE::CollateralHasTokens(value) => TxValidationError::CollateralHasTokens { value },
        VE::CollateralMismatch { declared, computed } => {
            TxValidationError::CollateralMismatch { declared, computed }
        }
        VE::ReferenceInputOverlapsInput(input) => {
            TxValidationError::ReferenceInputOverlapsInput { input }
        }
        VE::Phase2ByronTxOutInContext(source) => TxValidationError::ByronTxOutInContext {
            source: match source {
                dugite_ledger::validation::TxOutSource::FromInput { tx_id, index } => {
                    dugite_network::ContextTxOutSource::FromInput { tx_id, index }
                }
                dugite_ledger::validation::TxOutSource::FromOutput { index } => {
                    dugite_network::ContextTxOutSource::FromOutput { index }
                }
            },
        },
        VE::ReferenceInputsNotDisjointFromInputs(inputs) => {
            TxValidationError::ReferenceInputsNotDisjointFromInputs { inputs }
        }
        VE::ExUnitsExceeded {
            total_mem,
            total_steps,
            max_mem,
            max_steps,
        } => TxValidationError::ExUnitsExceeded {
            total_mem,
            total_steps,
            max_mem,
            max_steps,
        },
        VE::ScriptDataHashMismatch { .. }
        | VE::UnexpectedScriptDataHash { .. }
        | VE::MissingScriptDataHash { .. } => unreachable!("returned above"),
        VE::DuplicateInput(input) => TxValidationError::DuplicateInput { input },
        VE::NativeScriptFailed { hashes } => TxValidationError::NativeScriptFailed {
            script_hashes: hashes,
        },
        VE::InvalidWitnessSignature(vkey) => TxValidationError::InvalidWitnessSignature { vkey },
        // Always aggregated into one failure by `enrich_validation_errors`; this is
        // the standalone mapping for a caller that converts one error at a time.
        VE::InvalidWitnessKey { vkey, .. } => TxValidationError::InvalidWitnessesUTXOW {
            vkeys: vec![hex::encode(vkey)],
        },
        VE::WrongNetworkInTxBody { expected, supplied } => {
            TxValidationError::WrongNetworkInTxBody {
                expected: network_id_to_wire(expected),
                supplied: network_id_to_wire(supplied),
            }
        }
        VE::AuxiliaryDataHashWithoutData => TxValidationError::AuxiliaryDataHashWithoutData,
        VE::AuxiliaryDataWithoutHash => TxValidationError::AuxiliaryDataWithoutHash,
        VE::BlockExUnitsExceeded {
            resource,
            limit,
            total,
        } => TxValidationError::BlockExUnitsExceeded {
            resource,
            limit,
            total,
        },
        VE::OutputValueTooLarge {
            maximum, actual, ..
        } => {
            TxValidationError::OutputValueTooLarge { maximum, actual }
        }
        VE::MissingRawCbor => TxValidationError::MissingRawCbor,
        VE::MissingSlotConfig => TxValidationError::MissingSlotConfig,
        // UTXOS' `ValidationTagMismatch (IsValid False) PassedUnexpectedly` for a
        // transaction with nothing to evaluate.
        VE::InvalidTxHasNothingToEvaluate => TxValidationError::IsValidTagMismatch {
            declared: false,
            evaluated: true,
        },
        VE::IsValidTagMismatch { declared, evaluated } => {
            TxValidationError::IsValidTagMismatch { declared, evaluated }
        }
        // Phase-2 collection/context errors (Haskell `UtxosFailure
        // (CollectErrors …)` — e.g. TimeTranslationPastHorizon, strict UTxO
        // decode) ride the ScriptFailed wire variant so the N2C reject
        // reason carries the full message without a wire-format change.
        VE::Phase2NoCostModel { languages } => {
            TxValidationError::CollectErrorsNoCostModel { languages }
        }
        VE::Phase2CollectError(reason) => TxValidationError::ScriptFailed { reason },
        // Needs the transaction's own votes/proposals for two constructors, so the typed
        // frame is built in `enrich_validation_errors`; a caller converting one error at
        // a time gets the free-text carrier.
        e @ VE::Phase2ContextError(_) => TxValidationError::ScriptFailed {
            reason: e.to_string(),
        },
        // CEK panic: rejected at admission (reject-by-default), surfaced to
        // the client as a script failure (#733 correction 3).
        VE::Phase2EvalPanic(reason) => TxValidationError::ScriptFailed { reason },
        VE::MissingSpendRedeemer { index, .. } => TxValidationError::MissingSpendRedeemer { index },
        VE::RedeemerIndexOutOfRange { tag, index, max } => {
            TxValidationError::RedeemerIndexOutOfRange { tag, index, max: max as u32 }
        }
        VE::MissingInputWitness(credential) | VE::MissingGenesisDelegateWitness(credential) => {
            TxValidationError::MissingInputWitness { credential }
        }
        VE::MissingScriptWitness(credential) => {
            TxValidationError::MissingScriptWitness { credential }
        }
        VE::MissingWithdrawalWitness(credential) => {
            TxValidationError::MissingWithdrawalWitness { credential }
        }
        VE::MissingWithdrawalScriptWitness(credential) => {
            TxValidationError::MissingWithdrawalScriptWitness { credential }
        }
        VE::MissingCertificateWitness(credential) => {
            TxValidationError::MissingCertificateWitness { credential }
        }
        VE::MissingCertificateScriptWitness(credential) => {
            TxValidationError::MissingCertificateScriptWitness { credential }
        }
        VE::ValueOverflow => TxValidationError::ValueOverflow,
        VE::EraGatingViolation {
            certificate_type,
            required_era,
            current_era,
        } => TxValidationError::ScriptFailed {
            reason: format!(
                "Era gating violation: {certificate_type} requires {required_era}, current era is {current_era}"
            ),
        },
        VE::GovernancePreConway { current_version } => TxValidationError::ScriptFailed {
            reason: format!(
                "Governance features not available pre-Conway (current protocol version: {current_version})"
            ),
        },
        VE::TreasuryValueMismatch { declared, actual } => {
            TxValidationError::TreasuryValueMismatch {
                supplied: declared,
                expected: actual,
            }
        }
        VE::UnelectedCommitteeMember {
            cold_credential_hash,
        } => TxValidationError::ConwayCommitteeIsUnknown {
            credential: cold_credential_hash,
        },
        VE::MissingRedeemer {
            tag,
            index,
            script_hash,
        } => TxValidationError::ScriptFailed {
            reason: format!("Missing redeemer for {tag} at index {index} (script {script_hash})"),
        },
        VE::MissingDatumWitness(datum_hash) => TxValidationError::ScriptFailed {
            reason: format!("Missing datum witness for script-locked input: datum hash {datum_hash}"),
        },
        VE::ExtraDatumWitness(datum_hash) => TxValidationError::ScriptFailed {
            reason: format!("Extra (unreferenced) datum witness in transaction: datum hash {datum_hash}"),
        },
        VE::TxRefScriptSizeTooLarge { actual, limit } => TxValidationError::TxTooLarge {
            // Map to TxTooLarge — closest semantic match for a transaction that
            // exceeds a size-based limit (ppMaxRefScriptSizePerTxG, Conway+).
            maximum: limit,
            actual,
        },
        VE::ZeroWithdrawal { account } => TxValidationError::ScriptFailed {
            reason: format!("Zero withdrawal amount for reward account: {account}"),
        },
        VE::ConwayWithdrawalsMissingAccounts { missing } => {
            TxValidationError::WithdrawalsMissingAccounts {
                missing: missing.clone(),
            }
        }
        VE::WithdrawalAccountsMissingFromOriginal { missing } => {
            let missing = missing
                .into_iter()
                .map(|(account, amount)| (account, hex::encode(wide_coin(amount.into()))));
            TxValidationError::DijkstraEntities {
                rule: "WithdrawalAccountsMissingFromOriginal",
                network: None,
                accounts: missing.collect(),
            }
        }
        VE::WithdrawalsExceedAccountBalance { exceeded } => {
            // `Mismatch`: what the whole batch withdraws, which no `Word64` need hold, and the
            // balance.
            let exceeded = exceeded.into_iter().map(|(account, sum, balance)| {
                let mismatch = [vec![0x82], wide_coin(sum), wide_coin(balance.into())];
                (account, hex::encode(mismatch.concat()))
            });
            TxValidationError::DijkstraEntities {
                rule: "WithdrawalAmountsExceedingOriginalBalance",
                network: None,
                accounts: exceeded.collect(),
            }
        }
        VE::DijkstraAccounts { rule, accounts } => dijkstra_accounts(rule, accounts),
        VE::DijkstraGuards { rule, guards } => TxValidationError::DijkstraGuards {
            rule,
            guards: guards.iter().map(credential_to_wire).collect(),
        },
        VE::WithdrawalKeyNotAnAccount { key } => TxValidationError::ScriptFailed {
            reason: format!("WithdrawalKeyNotAnAccount: {key}"),
        },
        VE::InSubTransaction { .. } => TxValidationError::ScriptFailed {
            reason: e.to_string(),
        },
        VE::ValueNotConservedInLegacyMode { consumed, produced } => {
            TxValidationError::ValueNotConservedInLegacyMode { consumed, produced }
        }
        VE::SubBadInputsUTxO { .. } => TxValidationError::ScriptFailed {
            reason: e.to_string(),
        },
        VE::ConwayIncompleteWithdrawals { incomplete } => {
            TxValidationError::IncompleteWithdrawals {
                mismatches: incomplete.clone(),
            }
        }
        VE::PoolRetirementTooLate {
            retirement_epoch,
            current_epoch,
            max_epoch,
            ..
        } => TxValidationError::StakePoolRetirementWrongEpochPOOL {
            gt_expected: current_epoch,
            lt_supplied: retirement_epoch,
            lt_expected: max_epoch,
        },
        VE::PoolRetirementTooEarly {
            retirement_epoch,
            current_epoch,
            max_epoch,
        } => TxValidationError::StakePoolRetirementWrongEpochPOOL {
            // Upstream folds "too early" and "too late" into ONE constructor carrying both
            // bounds, the current epoch and `limitEpoch`, eMax epochs later, whichever is broken
            // (cardano-ledger 12.0.1 `Shelley/Rules/Pool.hs` L300-312).
            gt_expected: current_epoch,
            lt_supplied: retirement_epoch,
            lt_expected: max_epoch,
        },
        VE::WrongNetworkPool {
            expected,
            actual,
            pool_id,
        } => TxValidationError::WrongNetworkPOOL {
            expected: network_id_to_wire(expected),
            supplied: network_id_to_wire(actual),
            pool_id,
        },
        VE::StakeRegistrationDepositMismatch { declared, expected } => {
            TxValidationError::DepositIncorrectDELEG {
                supplied: declared,
                expected,
            }
        }
        VE::StakeKeyHasNonZeroBalance { balance, .. } => {
            // Upstream's payload is the BALANCE alone — the credential is not
            // part of `StakeKeyHasNonZeroAccountBalanceDELEG`.
            TxValidationError::StakeKeyHasNonZeroAccountBalanceDELEG { balance }
        }
        VE::StakeDeregistrationRefundMismatch { declared, expected } => {
            TxValidationError::RefundIncorrectDELEG {
                supplied: declared,
                expected,
            }
        }
        VE::StakeKeyAlreadyRegistered { credential_hash } => {
            TxValidationError::StakeKeyRegisteredDELEG {
                credential: credential_hash.clone(),
            }
        }
        VE::StakeKeyNotRegisteredForDeregistration { credential_hash } => {
            TxValidationError::StakeKeyNotRegisteredDELEG {
                credential: credential_hash.clone(),
            }
        }
        VE::DelegateePoolNotRegistered { pool_id } => {
            TxValidationError::DelegateeStakePoolNotRegisteredDELEG {
                pool_id: pool_id.clone(),
            }
        }
        VE::StakePoolNotRegisteredForRetirement { pool_id } => {
            TxValidationError::StakePoolNotRegisteredOnKeyPOOL {
                pool_id: pool_id.clone(),
            }
        }
        VE::DRepAlreadyRegistered { credential_hash } => {
            TxValidationError::ConwayDRepAlreadyRegistered {
                credential: credential_hash,
            }
        }
        VE::DRepIncorrectDeposit { declared, expected } => {
            TxValidationError::ConwayDRepIncorrectDeposit {
                supplied: declared,
                expected,
            }
        }
        VE::DRepIncorrectRefund {
            declared, expected, ..
        } => TxValidationError::ConwayDRepIncorrectRefund {
            supplied: declared,
            expected,
        },
        VE::MalformedScriptWitnesses { hashes } => {
            TxValidationError::MalformedScriptWitnessesUTXOW {
                script_hashes: hashes,
            }
        }
        VE::MalformedReferenceScripts { hashes } => {
            TxValidationError::MalformedReferenceScriptsUTXOW {
                script_hashes: hashes,
            }
        }
        VE::DisallowedVotesDuringBootstrap { violations } => {
            TxValidationError::DisallowedVotesDuringBootstrap {
                violations: violations
                    .iter()
                    .map(|(voter, gid)| {
                        let (disc, hex) = voter_to_disc_hex(voter);
                        (disc, hex, gov_action_id_to_string(gid))
                    })
                    .collect(),
            }
        }
        VE::TreasuryWithdrawalReturnAccountsDoNotExist { bad_addrs } => {
            TxValidationError::TreasuryWithdrawalReturnAccountsDoNotExist {
                accounts: bad_addrs,
            }
        }
        VE::InvalidMetadata { .. } => TxValidationError::InvalidMetadataUTXOW,
        VE::ProposalDepositIncorrect { declared, expected } => {
            TxValidationError::ProposalDepositIncorrect { declared, expected }
        }
        VE::CommitteeHasPreviouslyResigned {
            cold_credential_hash,
        } => TxValidationError::ConwayCommitteeHasPreviouslyResigned {
            credential: cold_credential_hash,
        },
        VE::VrfKeyHashAlreadyRegistered {
            vrf_keyhash,
            existing_pool_id,
        } => TxValidationError::VrfKeyHashAlreadyRegisteredPOOL {
            pool_id: existing_pool_id,
            vrf_key_hash: vrf_keyhash,
        },
        VE::BlsKeyInvalidProofOfPossession { pool, key } => {
            TxValidationError::BlsKeyInvalidProofOfPossessionPOOL {
                pool_id: pool,
                bls_key: key,
            }
        }
        VE::BlsKeyAlreadyRegistered { pool, key } => {
            TxValidationError::BlsKeyAlreadyRegisteredPOOL {
                pool_id: pool,
                bls_key: key,
            }
        }
        VE::StakePoolCostTooLow { actual, minimum } => {
            TxValidationError::StakePoolCostTooLowPOOL {
                supplied: actual,
                expected: minimum,
            }
        }
        VE::AuxiliaryDataHashMismatch { declared, computed } => {
            TxValidationError::ConflictingMetadataHashUTXOW {
                supplied: declared,
                expected: computed,
            }
        }
        VE::WrongNetworkInOutput {
            expected, addresses, ..
        } => TxValidationError::WrongNetworkInOutput {
            // The wire shape carries the EXPECTED network plus the offending
            // address set — there is no "actual network" field.
            expected: network_id_to_wire(expected),
            addresses,
        },
        VE::WrongNetworkWithdrawal {
            expected, accounts, ..
        } => TxValidationError::WrongNetworkWithdrawal {
            expected: network_id_to_wire(expected),
            accounts,
        },
        // #1028: both sides are now typed `Option<Hash28>` end to end, so the
        // `StrictMaybe` distinction survives from the predicate to the wire.
        // Previously the ledger carried hex STRINGS and used the empty string as
        // an absence sentinel, which this arm had to re-interpret — and which
        // could not express "the constitution has no guardrail" at all.
        VE::InvalidGuardrailsScriptHash { got, expected } => {
            TxValidationError::InvalidGuardrailsScriptHash {
                got: got.map(|h| h.to_hex()),
                expected: expected.map(|h| h.to_hex()),
            }
        }
        VE::UnspendableUTxONoDatumHash { input, .. } => {
            TxValidationError::UnspendableUTxONoDatumHashUTXOW {
                inputs: vec![input],
            }
        }
        // The ledger reports the credential as a 32-byte padded hash; the wire carries the
        // 28-byte key hash. (Several are merged into one failure in `enrich_validation_errors`.)
        VE::WdrlNotDelegatedToDRep { credential_hash } => {
            TxValidationError::WdrlNotDelegatedToDRep {
                key_hashes: vec![credential_hash.chars().take(56).collect()],
            }
        }
        VE::MalformedProposal {
            reason,
            proposal_index,
        } => TxValidationError::ScriptFailed {
            reason: format!(
                "Governance proposal rejected: malformed PParamsUpdate at proposal \
                 {proposal_index} ({reason})"
            ),
        },
        VE::DisallowedVoters { violations } => TxValidationError::DisallowedVoters {
            violations: violations
                .iter()
                .map(|(voter, action_id)| {
                    let (disc, cred_hex) = voter_to_disc_hex(voter);
                    (disc, cred_hex, gov_action_id_to_string(action_id))
                })
                .collect(),
        },
        VE::VotersDoNotExist { voters } => TxValidationError::VotersDoNotExist {
            voters: voters.iter().map(voter_to_disc_hex).collect(),
        },
        VE::GovActionsDoNotExist { action_ids } => TxValidationError::GovActionsDoNotExist {
            action_ids: action_ids.iter().map(gov_action_id_to_string).collect(),
        },
        VE::InvalidPrevGovActionId {
            action_index,
            action_type,
            prev_action_id,
            proposal,
        } => TxValidationError::InvalidPrevGovActionId {
            action_index,
            action_type: action_type.to_string(),
            prev_action_id: prev_action_id.as_ref().map(gov_action_id_to_string),
            proposal,
        },
        // #1026: PV9 bootstrap proposal-submission restriction, GOV tag 12.
        // Typed from the start — see the encoder arm's note on why a new
        // predicate must not join the #979/#1050 generic-fallback backlog.
        VE::DisallowedProposalDuringBootstrap {
            action_index,
            action_type,
            proposal,
        } => TxValidationError::DisallowedProposalDuringBootstrap {
            action_index,
            action_type: action_type.to_string(),
            proposal,
        },
        // No dedicated wire variant yet (dugite issue #1021, tracked
        // alongside #979's "generic rejections" backlog) — same
        // generic-reason fallback pattern as `MalformedProposal` above. The
        // transaction is still correctly rejected; only the MsgRejectTx
        // REASON is generic rather than a byte-exact `ConwayGovPredFailure`
        // tag-10 frame.
        VE::ProposalCantFollow {
            prev_action_id,
            target_major,
            target_minor,
            base_major,
            base_minor,
            ..
        } => TxValidationError::ProposalCantFollowGOV {
            prev_action_id: prev_action_id.as_ref().map(gov_action_id_to_string),
            supplied: (target_major, target_minor),
            expected: (base_major, base_minor),
        },
        VE::UnelectedCommitteeVoters { hot_keys } => TxValidationError::UnelectedCommitteeVoters {
            // hot_keys are Hash32 (typed: byte 28 = 0x00 key, 0x01 script).
            // Map each to (disc, credential_hex) where disc=0 for key, 1 for script,
            // and the credential is the first 28 bytes (the actual hash).
            hot_credentials: hot_keys
                .iter()
                .map(|h| {
                    let bytes = h.as_bytes();
                    let disc = if bytes[28] == 0x01 { 1u8 } else { 0u8 };
                    (disc, hex::encode(&bytes[..28]))
                })
                .collect(),
        },
        VE::VotingOnExpiredGovAction { expired_votes } => {
            TxValidationError::VotingOnExpiredGovAction {
                expired_votes: expired_votes
                    .iter()
                    .map(|(voter, action_id, _expires, _current)| {
                        let (disc, cred_hex) = voter_to_disc_hex(voter);
                        (disc, cred_hex, gov_action_id_to_string(action_id))
                    })
                    .collect(),
            }
        }
        VE::ProposalReturnAccountDoesNotExist { bad_addrs } => {
            TxValidationError::ProposalReturnAccountDoesNotExist {
                bad_addrs: bad_addrs.clone(),
            }
        }
        VE::ProposalProcedureNetworkIdMismatch {
            expected,
            mismatched,
        } => match mismatched.first() {
            // Upstream carries ONE offending account per failure
            // (`ProposalProcedureNetworkIdMismatch AccountAddress Network`);
            // dugite aggregates, so the first is reported and the rest are
            // visible in the server-side log.
            Some((account, _)) => TxValidationError::ProposalProcedureNetworkIdMismatch {
                account: account.clone(),
                network: expected,
            },
            None => TxValidationError::ScriptFailed {
                reason: "ProposalProcedureNetworkIdMismatch".to_string(),
            },
        },
        VE::TreasuryWithdrawalsNetworkIdMismatch {
            expected,
            mismatched,
        } => TxValidationError::TreasuryWithdrawalsNetworkIdMismatch {
            accounts: mismatched.into_iter().map(|(a, _)| a).collect(),
            network: expected,
        },
        VE::ZeroTreasuryWithdrawals {
            offending_proposals,
        } => TxValidationError::ScriptFailed {
            reason: format!("ZeroTreasuryWithdrawals: {offending_proposals:?}"),
        },
        VE::ConflictingCommitteeUpdate { conflicts } => {
            TxValidationError::ConflictingCommitteeUpdate {
                credentials: conflicts,
            }
        }
        VE::ExpirationEpochTooSmall { invalid_members } => {
            TxValidationError::ExpirationEpochTooSmall {
                members: invalid_members,
            }
        }
        VE::ExtraRedeemer { tag, index } => match redeemer_tag_to_wire(&tag) {
            Some(t) => TxValidationError::ExtraRedeemersUTXOW {
                purposes: vec![(t, index)],
            },
            None => TxValidationError::ScriptFailed {
                reason: format!("ExtraRedeemer: unknown purpose {tag}"),
            },
        },
        VE::ScriptLockedCollateral { inputs } => TxValidationError::ScriptFailed {
            reason: format!("Collateral input(s) at script-locked addresses: {inputs:?}"),
        },
        VE::ExtraneousScriptWitness { hashes } => {
            TxValidationError::ExtraneousScriptWitnessesUTXOW {
                script_hashes: hashes,
            }
        }
        VE::PoolMedataHashTooBig { pool, hash_size } => {
            TxValidationError::PoolMedataHashTooBigPOOL {
                pool_id: pool,
                size: hash_size as u64,
            }
        }
        VE::PtrPresentInCollateralReturn => TxValidationError::ScriptFailed {
            reason: "PtrPresentInCollateralReturn".into(),
        },
        VE::OutputBootAddrAttrsTooBig { oversized_outputs } => TxValidationError::ScriptFailed {
            reason: format!("OutputBootAddrAttrsTooBig: {oversized_outputs:?}"),
        },
        VE::MIRCertificateTooLateInEpoch {
            current_slot,
            deadline,
        } => TxValidationError::ScriptFailed {
            reason: format!(
                "MIRCertificateTooLateInEpoch: current_slot={current_slot}, deadline={deadline}"
            ),
        },
        VE::InsufficientForInstantaneousRewards {
            pot,
            required,
            available,
        } => TxValidationError::ScriptFailed {
            reason: format!(
                "InsufficientForInstantaneousRewards: pot={pot:?}, required={required}, available={available}"
            ),
        },
        VE::MIRTransferNotCurrentlyAllowed => TxValidationError::ScriptFailed {
            reason: "MIRTransferNotCurrentlyAllowed (pre-Alonzo MIR pot-to-pot transfer)"
                .to_string(),
        },
        VE::MIRNegativesNotCurrentlyAllowed => TxValidationError::ScriptFailed {
            reason: "MIRNegativesNotCurrentlyAllowed (pre-Alonzo negative MIR delta)".to_string(),
        },
        VE::MIRProducesNegativeUpdate { credentials } => TxValidationError::ScriptFailed {
            reason: format!("MIRProducesNegativeUpdate: credentials={credentials:?}"),
        },
        VE::InsufficientForTransferDELEG {
            pot,
            requested,
            available,
        } => TxValidationError::ScriptFailed {
            reason: format!(
                "InsufficientForTransferDELEG: pot={pot:?}, requested={requested}, available={available}"
            ),
        },
        VE::MIRNegativeTransfer { pot, amount } => TxValidationError::ScriptFailed {
            reason: format!("MIRNegativeTransfer: pot={pot:?}, amount={amount}"),
        },
        // #804: Shelley UTXOW `MIRInsufficientGenesisSigsUTXOW` — a
        // whole-transaction check (not a per-cert DELEG predicate like the
        // MIR variants above), but riding the same `ScriptFailed` wire
        // variant for the same reason as `Phase2CollectError`/
        // `Phase2EvalPanic` below: no dedicated N2C wire tag exists for it
        // yet, and the reason string carries full diagnostic detail.
        VE::MIRInsufficientGenesisSigs {
            present,
            required,
            signers,
        } => TxValidationError::ScriptFailed {
            reason: format!(
                "MIRInsufficientGenesisSigsUTXOW: present={present}, required={required}, signers={signers:?}"
            ),
        },
        VE::NonGenesisUpdatePPUP { proposed, genesis } => TxValidationError::ScriptFailed {
            reason: format!(
                "NonGenesisUpdatePPUP: proposed_keys not subset of genesis_delegates \
                 ({proposed:?} ∉ {genesis:?})"
            ),
        },
        VE::PPUpdateWrongEpoch {
            current,
            target,
            period,
        } => TxValidationError::ScriptFailed {
            reason: format!(
                "PPUpdateWrongEpoch: current={current}, target={target}, period={period:?}"
            ),
        },
        VE::PVCannotFollowPPUP { bad_pv } => TxValidationError::ScriptFailed {
            reason: format!("PVCannotFollowPPUP: bad_pv={bad_pv:?}"),
        },
        VE::DRepNotRegistered { credential_hash } => {
            TxValidationError::DRepNotRegistered { credential_hash }
        }
        VE::PoolMarginInvalid {
            numerator,
            denominator,
        } => TxValidationError::PoolMarginInvalid {
            numerator,
            denominator,
        },
        VE::InvalidRewardAccount(msg) => TxValidationError::ScriptFailed {
            reason: format!("InvalidRewardAccount: {msg}"),
        },
        VE::DelegateeDRepNotRegistered { drep_id } => {
            TxValidationError::DelegateeDRepNotRegisteredDELEG {
                credential: drep_id.clone(),
            }
        }
        VE::StakeKeyNotRegisteredForDelegation { credential_hash } => {
            TxValidationError::StakeKeyNotRegisteredDELEG {
                credential: credential_hash.clone(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dugite_primitives::hash::Hash32;
    use dugite_primitives::transaction::{Anchor, GovAction, ProposalProcedure};
    use dugite_primitives::value::Lovelace;

    // ─── convert_validation_error ────────────────────────────────────────────
    //
    // The N2C tx-submission path calls `convert_validation_error` on every
    // ledger rejection.  cardano-cli surfaces the resulting `TxValidationError`
    // discriminant to operators and to scripts that match on it, so the
    // ledger→network mapping is part of our wire contract.  A regression here
    // would silently rebrand "fee too small" rejections as generic script
    // failures (etc.) — exactly the class of bug that bites operators in
    // production.

    /// #1053 WIRING test. The typed `ValidationTagMismatch` encoder arm is
    /// worthless if this mapping still points `VE::ScriptFailed` at the free-text
    /// catch-all — #977's exact failure mode, where the fix landed in a path
    /// nothing reached.
    ///
    /// The assertion is deliberately two-sided: the phase-2 failure must become
    /// the dedicated carrier, AND a rejection that merely BORROWS the catch-all
    /// (`GovernancePreConway`) must NOT, because a typed phase-2 class stamped
    /// on it would be a confident lie (#979).
    #[test]
    fn convert_validation_error_routes_phase2_failure_to_its_own_carrier() {
        use dugite_ledger::validation::ValidationError as VE;

        let e = convert_validation_error(VE::ScriptFailed(
            "Plutus evaluation failed: script returned Error term".to_string(),
        ));
        match e {
            TxValidationError::Phase2ScriptsFailedUnexpectedly { messages } => {
                assert_eq!(messages.len(), 1, "one message per failed script");
                assert!(
                    messages[0].contains("script returned Error term"),
                    "the evaluator's diagnostic must survive: {:?}",
                    messages[0]
                );
            }
            other => panic!(
                "VE::ScriptFailed must map to the dedicated phase-2 carrier so it \
                 reaches the client as a typed ValidationTagMismatch; got {other:?}"
            ),
        }

        // The catch-all must keep its other tenants.
        let e = convert_validation_error(VE::GovernancePreConway { current_version: 8 });
        assert!(
            matches!(e, TxValidationError::ScriptFailed { .. }),
            "GovernancePreConway is NOT a phase-2 script failure and must not \
             acquire the phase-2 wire class; got {e:?}"
        );
    }

    #[test]
    fn convert_validation_error_preserves_known_variants() {
        use dugite_ledger::validation::ValidationError as VE;

        // Structural pass-throughs: discriminant + payload must be preserved.
        let e = convert_validation_error(VE::FeeTooSmall {
            minimum: 100,
            actual: 50,
        });
        assert!(matches!(
            e,
            TxValidationError::FeeTooSmall {
                minimum: 100,
                actual: 50
            }
        ));

        let e = convert_validation_error(VE::TxTooLarge {
            maximum: 16384,
            actual: 20000,
        });
        assert!(matches!(
            e,
            TxValidationError::TxTooLarge {
                maximum: 16384,
                actual: 20000
            }
        ));

        let e = convert_validation_error(VE::ValueNotConserved {
            inputs: 10,
            outputs: 9,
            fee: 0,
            consumed: dugite_primitives::value::WideValue {
                coin: 10,
                multi_asset: Default::default(),
            },
            produced: dugite_primitives::value::WideValue {
                coin: 9,
                multi_asset: Default::default(),
            },
        });
        assert!(matches!(
            e,
            TxValidationError::ValueNotConserved {
                inputs: 10,
                outputs: 9,
                fee: 0,
                ..
            }
        ));

        let e = convert_validation_error(VE::InsufficientCollateral {
            balance: -500,
            required: 1_500_000,
        });
        assert!(matches!(
            e,
            TxValidationError::InsufficientCollateral {
                balance: -500,
                required: 1_500_000,
            }
        ));

        assert!(matches!(
            convert_validation_error(VE::NoCollateralInputs),
            TxValidationError::NoCollateralInputs
        ));

        // `VE::CollateralHasTokens` must carry the offending `Value` straight
        // through to the wire-facing variant — the whole point of #1050 is
        // that a plain reason string can no longer represent this payload.
        let mut multi_asset = std::collections::BTreeMap::new();
        multi_asset.insert(
            dugite_primitives::hash::Hash28::from_bytes([0x11; 28]),
            std::collections::BTreeMap::from([(
                dugite_primitives::value::AssetName(b"x".to_vec()),
                7u64,
            )]),
        );
        let value = dugite_primitives::value::Value {
            coin: dugite_primitives::value::Lovelace(123),
            multi_asset,
        };
        let e = convert_validation_error(VE::CollateralHasTokens(value.clone()));
        match e {
            TxValidationError::CollateralHasTokens { value: got } => {
                assert_eq!(
                    got, value,
                    "the exact offending Value must survive conversion"
                );
            }
            other => panic!("expected CollateralHasTokens, got {other:?}"),
        }

        let e = convert_validation_error(VE::NoInputs);
        assert!(matches!(e, TxValidationError::NoInputs));

        let e = convert_validation_error(VE::ValueOverflow);
        assert!(matches!(e, TxValidationError::ValueOverflow));

        // An invalid tx with nothing to evaluate is UTXOS' PassedUnexpectedly.
        let e = convert_validation_error(VE::InvalidTxHasNothingToEvaluate);
        assert!(
            matches!(
                e,
                TxValidationError::IsValidTagMismatch {
                    declared: false,
                    evaluated: true
                }
            ),
            "InvalidTxHasNothingToEvaluate maps to the tag mismatch, got {e:?}"
        );

        // IsValidTagMismatch (#522) must map 1:1 to the network variant so
        // the rejection reason is visible to the submitting client.
        let e = convert_validation_error(VE::IsValidTagMismatch {
            declared: false,
            evaluated: true,
        });
        assert!(
            matches!(
                e,
                TxValidationError::IsValidTagMismatch {
                    declared: false,
                    evaluated: true
                }
            ),
            "IsValidTagMismatch must map 1:1 to network variant, got {e:?}"
        );
    }

    /// #979: the predicates that remain generic do so DELIBERATELY, because
    /// Conway has no counterpart for them — not because nobody got round to
    /// them. Each case below names why.
    #[test]
    fn conway_predicates_without_a_haskell_counterpart_stay_generic() {
        use dugite_ledger::validation::ValidationError as VE;

        let cases: Vec<(VE, &str)> = vec![
            (
                // `ZeroWithdrawal` has no constructor anywhere in the Conway
                // failure tree. dugite raises it as a defensive check.
                VE::ZeroWithdrawal {
                    account: "stake_test1abc".to_string(),
                },
                "no Conway constructor",
            ),
            (
                // MIR certificates were REMOVED in Conway, so every MIR
                // failure is structurally unreachable for a Conway tx. The
                // Shelley constructors still exist upstream but cannot be
                // produced by the Conway LEDGER rule.
                VE::MIRNegativesNotCurrentlyAllowed,
                "MIR certs do not exist in Conway",
            ),
            (
                VE::MIRTransferNotCurrentlyAllowed,
                "MIR certs do not exist in Conway",
            ),
            (
                // The PPUP rule was removed in Conway (replaced by governance
                // actions), so its failures are likewise unreachable.
                VE::PVCannotFollowPPUP { bad_pv: (12, 0) },
                "PPUP rule removed in Conway",
            ),
            (
                // dugite-specific era gating with no upstream analogue: Haskell
                // enforces era shape at the DECODER, before any rule runs.
                VE::GovernancePreConway { current_version: 8 },
                "dugite-specific era gate",
            ),
        ];
        for (v, why) in cases {
            let mapped = convert_validation_error(v);
            assert!(
                matches!(mapped, TxValidationError::ScriptFailed { .. }),
                "expected a deliberate generic failure ({why}), got {mapped:?}"
            );
        }
    }

    /// #979 acceptance criterion 3: the remaining generic failures are a
    /// **closed, justified set**.
    ///
    /// This scans the mapping table itself and requires every arm that still
    /// produces `ScriptFailed` to appear below with a reason. Adding a new
    /// generic arm fails this test until it is justified, and typing one
    /// requires removing it from the list — so the set cannot drift in either
    /// direction.
    ///
    /// The reasons fall into four kinds, and only the third and fourth are
    /// outstanding work:
    ///
    /// * **Removed in Conway** — the rule that raised the failure no longer
    ///   exists, so the failure is structurally unreachable for a Conway
    ///   transaction. MIR certificates and the PPUP rule are both gone.
    /// * **dugite-specific** — a defensive check with no upstream analogue;
    ///   Haskell rejects the same transaction earlier, usually at the decoder.
    /// * **Payload insufficient** — a counterpart EXISTS, but dugite's error
    ///   does not carry what the wire needs (a whole `GovAction`, a `TxOut`,
    ///   a `UTxO` map, a script hash). Emitting a typed frame with an empty or
    ///   invented payload would reach cardano-cli as `DeserialiseFailure`,
    ///   which is strictly worse than the generic error. These need the ledger
    ///   error enriched first, exactly as #979 did for the four that were.
    /// * **No wire arm yet** — unlike "payload insufficient," the ledger
    ///   error already carries everything a typed frame would need; only the
    ///   CBOR encoder arm itself hasn't been written. Newly-added predicates
    ///   (found by this Conway-Phase-1 validation audit) land here until a
    ///   follow-up wires the encoder — tracked alongside #979.
    ///
    ///   `#1025` enriched five MORE of these — `MissingDatumWitness`,
    ///   `ExtraDatumWitness`, `OutputBootAddrAttrsTooBig`,
    ///   `ScriptLockedCollateral`, `ZeroTreasuryWithdrawals` — but WITHOUT
    ///   touching `dugite-ledger` (a concurrent session owns it): the
    ///   missing data is re-derived one layer up, in
    ///   `enrich_validation_errors`, from the already-decoded `tx` (and,
    ///   for collateral, the UTxO view Phase-1 validation already used).
    ///   Those five variants STILL appear in the list below, mapping to
    ///   `ScriptFailed`, exactly as before — `enrich_validation_errors`
    ///   intercepts them before they would ever reach
    ///   `convert_validation_error`, so their entries here are now the
    ///   FALLBACK for the rare case the enrichment itself can't build a
    ///   faithful payload (see each one's updated reason below), not the
    ///   normal path. This test only scans `convert_validation_error`'s own
    ///   source and cannot see that upstream interception — a live
    ///   round-trip is the only way to observe it, which is why #1025's
    ///   verification is a wire-byte assertion test on
    ///   `enrich_validation_errors` directly, not just this guard.
    #[test]
    fn remaining_generic_failures_are_a_closed_justified_set() {
        // (variant, why it is still generic)
        const JUSTIFIED: &[(&str, &str)] = &[
            // ── Removed in Conway: structurally unreachable ──
            (
                "MIRCertificateTooLateInEpoch",
                "MIR certs removed in Conway",
            ),
            ("MIRInsufficientGenesisSigs", "MIR certs removed in Conway"),
            ("MIRNegativeTransfer", "MIR certs removed in Conway"),
            (
                "MIRNegativesNotCurrentlyAllowed",
                "MIR certs removed in Conway",
            ),
            ("MIRProducesNegativeUpdate", "MIR certs removed in Conway"),
            (
                "MIRTransferNotCurrentlyAllowed",
                "MIR certs removed in Conway",
            ),
            (
                "InsufficientForInstantaneousRewards",
                "MIR certs removed in Conway",
            ),
            (
                "InsufficientForTransferDELEG",
                "MIR certs removed in Conway",
            ),
            ("NonGenesisUpdatePPUP", "PPUP rule removed in Conway"),
            ("PPUpdateWrongEpoch", "PPUP rule removed in Conway"),
            ("PVCannotFollowPPUP", "PPUP rule removed in Conway"),
            // ── dugite-specific: no upstream analogue ──
            (
                "EraGatingViolation",
                "dugite era gate; Haskell rejects at the decoder",
            ),
            (
                "GovernancePreConway",
                "dugite era gate; Haskell rejects at the decoder",
            ),
            (
                "InvalidRewardAccount",
                "dugite parse guard; no Conway constructor",
            ),
            ("ZeroWithdrawal", "no Conway constructor"),
            // ── Dijkstra-only ──
            (
                "PtrPresentInCollateralReturn",
                "UTXO 22 is typed by `enrich_validation_errors`, which takes the output from \
                 the transaction. This arm is the fallback for a transaction without one.",
            ),
            (
                "WithdrawalKeyNotAnAccount",
                "Dijkstra withdrawal key that is not an account address (#1507); Haskell \
                 fails it at decode, no typed predicate failure exists",
            ),
            (
                "InSubTransaction",
                "a failure of Dijkstra SUBLEDGERS; Dijkstra-only, no TxValidationError arm yet",
            ),
            (
                "SubBadInputsUTxO",
                "Dijkstra SUBUTXO; Dijkstra-only, no TxValidationError arm yet",
            ),
            // `ScriptFailed` was here as "the generic failure itself" until
            // #1053. It is now the ONLY ledger error meaning "phase-2 evaluation
            // ran and disagreed with a Phase2Valid tag", and it maps to
            // `Phase2ScriptsFailedUnexpectedly` → the typed
            // `ValidationTagMismatch … FailedUnexpectedly`. Re-adding it here
            // would mean the typed arm had been unwired.
            // ── Payload insufficient: counterpart exists, data does not ──
            (
                "MalformedProposal",
                "GOV 1 FIXED by `enrich_validation_errors` (#1025): the ValidationError now \
                 carries the offending proposal's INDEX, so the whole GovAction is a direct \
                 positional lookup into `tx.body.proposal_procedures` — no need to re-derive \
                 `ppuWellFormed` in a second place. This arm is the fallback for an \
                 out-of-range index.",
            ),
            (
                "ZeroTreasuryWithdrawals",
                "GOV 15's real shape is FIXED by `enrich_validation_errors` (#1025), which \
                 re-derives the zero-sum condition directly from \
                 `tx.body.proposal_procedures` and emits one `ZeroTreasuryWithdrawalsGOV` \
                 per offending proposal. This arm in `convert_validation_error` itself is \
                 unreachable in practice (the enrichment always finds at least one match \
                 whenever this `ValidationError` fires) but stays generic as the \
                 structural fallback.",
            ),
            (
                "MissingDatumWitness",
                "UTXOW 11 FIXED by `enrich_validation_errors` (#1025): aggregates every \
                 per-hash occurrence plus a fresh witness-set derivation into one \
                 `MissingRequiredDatumsUTXOW`. This arm is the fallback for the rare case \
                 the raw per-element CBOR spans aren't preserved (see \
                 `supplied_datum_hashes`).",
            ),
            (
                "ExtraDatumWitness",
                "UTXOW 12 FIXED by `enrich_validation_errors` (#1025), same shape as \
                 MissingDatumWitness above but always derivable (no raw-span dependency) \
                 — this arm should be effectively unreachable, kept as the structural \
                 fallback.",
            ),
            (
                "MissingRedeemer",
                "UTXOW 10 FIXED by `enrich_validation_errors` (#1025): the ValidationError \
                 now carries the ScriptHash (every raise site already had it), and the \
                 `AsItem` value is re-derived from `tx.body` using the same deterministic \
                 ordering the raise site indexed by. This arm is the fallback for an \
                 unresolvable (tag, index) pair — a frame naming the wrong item would be \
                 worse than a free-text reason.",
            ),
            (
                "OutputBootAddrAttrsTooBig",
                "UTXO 10 FIXED by `enrich_validation_errors` (#1025): tx-body outputs are \
                 an ordered sequence, so the indices dugite already carries are a direct \
                 positional lookup into `tx.body.outputs`. This arm is the fallback for \
                 an out-of-range index.",
            ),
            (
                "ScriptLockedCollateral",
                "UTXO 13 FIXED by `enrich_validation_errors` (#1025): each offending TxIn \
                 is resolved to its TxOut via the SAME UTxO view Phase-1 validation \
                 already used. This arm is the fallback for an unresolvable input.",
            ),
            (
                "Phase2CollectError",
                "UTXOS 1 needs the structured CollectError list",
            ),
            (
                "Phase2EvalPanic",
                "no upstream constructor for an evaluator panic",
            ),
            // ── Typed on the happy path; generic only when unencodable ──
            (
                "ExtraRedeemer",
                "typed unless the purpose name is unrecognised",
            ),
            (
                "ProposalProcedureNetworkIdMismatch",
                "typed unless the offender list is empty",
            ),
        ];

        let src = include_str!("lib.rs");
        let start = src
            .find("pub fn convert_validation_error(")
            .expect("mapping function present");
        // Bound the scan to the mapping function.
        let body = &src[start..];
        // The mapping function is the last item before the test module in this file (it was
        // followed by a `///` item in serve.rs), so bound the scan at either marker.
        let end = [body.find("\n/// "), body.find("\n#[cfg(test)]")]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(body.len());
        let body = &body[..end];

        // Comments are STRIPPED before scanning. A comment that merely NAMES
        // `TxValidationError::ScriptFailed` — for instance to explain why a
        // neighbouring arm deliberately does NOT use it (#1053) — would
        // otherwise be attributed to the arm it sits after and reported as an
        // unjustified degradation. The guard must measure code, not prose.
        let body: String = body
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .map(|l| format!("{l}\n"))
            .collect();
        let body = body.as_str();

        let mut found: Vec<&str> = Vec::new();
        let arms: Vec<(usize, &str)> = body
            .match_indices("\n        VE::")
            .map(|(i, _)| {
                let rest = &body[i + "\n        VE::".len()..];
                let name_end = rest
                    .find(|c: char| !c.is_alphanumeric() && c != '_')
                    .unwrap_or(rest.len());
                (i, &rest[..name_end])
            })
            .collect();
        for (k, (pos, name)) in arms.iter().enumerate() {
            let stop = arms.get(k + 1).map(|(p, _)| *p).unwrap_or(body.len());
            if body[*pos..stop].contains("TxValidationError::ScriptFailed") {
                found.push(name);
            }
        }
        found.sort_unstable();
        found.dedup();

        let justified: std::collections::BTreeSet<&str> =
            JUSTIFIED.iter().map(|(n, _)| *n).collect();
        let found_set: std::collections::BTreeSet<&str> = found.iter().copied().collect();

        let unjustified: Vec<&&str> = found_set.difference(&justified).collect();
        assert!(
            unjustified.is_empty(),
            "these still degrade to ScriptFailed with no recorded reason: {unjustified:?}\n\
             Either give them a typed arm, or add them to JUSTIFIED with why."
        );

        let stale: Vec<&&str> = justified.difference(&found_set).collect();
        assert!(
            stale.is_empty(),
            "these are listed as deliberately generic but are no longer generic: {stale:?}\n\
             Remove them from JUSTIFIED — a stale entry hides the next regression."
        );
    }

    // ══ #1025: `enrich_validation_errors` ══════════════════════════════

    fn minimal_tx(body: dugite_primitives::transaction::TransactionBody) -> Transaction {
        Transaction {
            hash: Hash32::from_bytes([0u8; 32]),
            era: dugite_primitives::era::Era::Conway,
            body,
            witness_set: dugite_primitives::transaction::TransactionWitnessSet::default(),
            is_valid: true,
            auxiliary_data: None,
            raw_cbor: None,
            raw_body_cbor: None,
            raw_witness_cbor: None,
        }
    }

    struct EmptyUtxo;
    impl dugite_ledger::utxo::UtxoLookup for EmptyUtxo {
        fn lookup(
            &self,
            _input: &dugite_primitives::transaction::TransactionInput,
        ) -> Option<dugite_primitives::transaction::TransactionOutput> {
            None
        }
    }

    use dugite_ledger::validation::ValidationError as VE;
    use dugite_primitives::transaction::Transaction;

    /// The REAL consumer path for missing inputs: the Phase-1 validator's verdict,
    /// the ledger->wire conversion and the `ApplyTxErr` encoder, end to end.
    ///
    /// A transaction that spends two absent inputs, names one of them (plus another
    /// absent input) as collateral, and references a third absent input must produce
    /// ONE `BadInputsUTxO` over the whole union, listed once and in `Set TxIn`
    /// order, as Haskell's `validateBadInputsUTxO utxo allInputs` does.
    ///
    /// Expected bytes are derived from the encoder rules (see the goldens in
    /// `dugite-network` `encode.rs`), not captured from a Haskell node. Only the
    /// bad-inputs failure is kept for the byte comparison: this transaction is
    /// deliberately minimal, so the validator also reports unrelated failures.
    #[test]
    fn missing_inputs_reach_the_wire_as_one_sorted_bad_inputs_set() {
        use dugite_primitives::transaction::TransactionInput;
        let txin = |b: u8, ix: u32| TransactionInput {
            transaction_id: Hash32::from_bytes([b; 32]),
            index: ix,
        };
        let body = dugite_primitives::transaction::TransactionBody {
            inputs: vec![txin(0x90, 1), txin(0x20, 7)],
            collateral: vec![txin(0x90, 1), txin(0x55, 0)],
            reference_inputs: vec![txin(0x10, 2)],
            ..Default::default()
        };
        let tx = minimal_tx(body);
        let params = dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults();
        let utxo = dugite_ledger::utxo::UtxoSet::new();

        let errors =
            dugite_ledger::validation::validate_transaction(&tx, &utxo, &params, 100, 300, None)
                .expect_err("every input is absent");
        let bad: Vec<VE> = errors
            .into_iter()
            .filter(|e| matches!(e, VE::BadInputsUTxO(_)))
            .collect();
        assert_eq!(bad.len(), 1, "exactly one BadInputsUTxO, got {bad:?}");

        let rejection = rejection_from_validation_errors(bad, &tx, &utxo, 10);
        let bytes = dugite_network::protocol::local_tx_submission::encode::encode_apply_tx_err(
            &rejection, 6,
        );
        let member = |b: u8, ix: u8| format!("825820{}{ix:02x}", hex::encode([b; 32]));
        let expected = format!(
            "81820681820182008201d9010284{}{}{}{}",
            member(0x10, 2),
            member(0x20, 7),
            member(0x55, 0),
            member(0x90, 1),
        );
        assert_eq!(hex::encode(bytes), expected);
    }

    /// A spending input that is not in the UTxO hides no missing signature: the witness check
    /// runs over the inputs that exist, and a missing one demands none
    /// (`getShelleyWitsVKeyNeededNoGov`, cardano-ledger 8af7a3a915 `Shelley/UTxO.hs:217-227`,
    /// `Nothing -> ans`). The refusal lists `BadInputsUTxO`, then `MissingVKeyWitnessesUTXOW`,
    /// and nothing else.
    ///
    /// Expected bytes are derived from the encoder rules, not captured from a Haskell node.
    #[test]
    fn an_unsigned_input_is_reported_beside_a_missing_one() {
        use dugite_primitives::hash::Hash28;
        use dugite_primitives::transaction::{OutputDatum, TransactionInput, TransactionOutput};
        let txin = |b: u8| TransactionInput {
            transaction_id: Hash32::from_bytes([b; 32]),
            index: 0,
        };
        let output = |lovelace| TransactionOutput {
            address: dugite_primitives::address::Address::Enterprise(
                dugite_primitives::address::EnterpriseAddress {
                    network: dugite_primitives::network::NetworkId::Testnet,
                    payment: dugite_primitives::credentials::Credential::VerificationKey(
                        Hash28::from_bytes([0x11; 28]),
                    ),
                },
            ),
            value: dugite_primitives::value::Value::lovelace(lovelace),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        };
        let mut utxo = dugite_ledger::utxo::UtxoSet::new();
        utxo.insert(txin(0x01), output(10_000_000));
        // Balanced over the input that exists, and signed by nobody.
        let tx = minimal_tx(dugite_primitives::transaction::TransactionBody {
            inputs: vec![txin(0x01), txin(0x66)],
            outputs: vec![output(9_800_000)],
            fee: dugite_primitives::value::Lovelace(200_000),
            ..Default::default()
        });
        let params = dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults();

        let errors =
            dugite_ledger::validation::validate_transaction(&tx, &utxo, &params, 100, 300, None)
                .expect_err("one input is missing, the other is not signed for");
        let rejection = rejection_from_validation_errors(errors, &tx, &utxo, 10);
        let bytes = dugite_network::protocol::local_tx_submission::encode::encode_apply_tx_err(
            &rejection, 6,
        );
        // [[6, [[1, [2, {0x11..}]], [1, [0, [1, {0x66..#0}]]]]]]: UTXOW checks the signatures and
        // then calls UTXO (cardano-ledger 12.0.1 `Babbage/Rules/Utxow.hs` L380-402), and a failure
        // goes to the end of the list (small-steps `Extended.hs` L722-738).
        let expected = format!(
            "8182068282018202d9010281581c{}820182008201d9010281825820{}00",
            "11".repeat(28),
            "66".repeat(32),
        );
        assert_eq!(hex::encode(bytes), expected, "{rejection:?}");
    }

    /// Minting policies without a script reach the wire as members of the one
    /// `MissingScriptWitnessesUTXOW`, with the script of a spent input: ascending, and the
    /// policy that also locks the input once (`babbageMissingScripts`, cardano-ledger
    /// 8af7a3a915 `Babbage/Rules/Utxow.hs:208-223`). Nothing else is refused.
    ///
    /// Expected bytes are derived from the encoder rules, not captured from a Haskell node.
    #[test]
    fn minting_policies_without_a_script_reach_the_wire_as_one_set() {
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::hash::Hash28;
        use dugite_primitives::transaction::{OutputDatum, TransactionInput, TransactionOutput};
        use dugite_primitives::value::{AssetName, Value};
        let hash = |b: u8| Hash28::from_bytes([b; 28]);
        let output = |payment, lovelace| TransactionOutput {
            address: dugite_primitives::address::Address::Enterprise(
                dugite_primitives::address::EnterpriseAddress {
                    network: dugite_primitives::network::NetworkId::Testnet,
                    payment,
                },
            ),
            value: Value::lovelace(lovelace),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        };
        let input = TransactionInput {
            transaction_id: Hash32::from_bytes([0x01; 32]),
            index: 0,
        };
        let mut utxo = dugite_ledger::utxo::UtxoSet::new();
        utxo.insert(
            input.clone(),
            output(Credential::Script(hash(0x33)), 10_000_000),
        );
        let mut body = dugite_primitives::transaction::TransactionBody {
            inputs: vec![input],
            outputs: vec![output(Credential::VerificationKey(hash(0x11)), 9_800_000)],
            fee: dugite_primitives::value::Lovelace(200_000),
            ..Default::default()
        };
        for policy in [hash(0xcc), hash(0x22), hash(0x33)] {
            let asset = AssetName(b"T".to_vec());
            body.mint
                .entry(policy)
                .or_default()
                .insert(asset.clone(), 1);
            body.outputs[0]
                .value
                .multi_asset
                .entry(policy)
                .or_default()
                .insert(asset, 1);
        }
        let tx = minimal_tx(body);
        let params = dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults();

        let errors =
            dugite_ledger::validation::validate_transaction(&tx, &utxo, &params, 100, 300, None)
                .expect_err("no script is provided");
        let rejection = rejection_from_validation_errors(errors, &tx, &utxo, 10);
        let bytes = dugite_network::protocol::local_tx_submission::encode::encode_apply_tx_err(
            &rejection, 6,
        );
        // [[6, [[1, [3, {0x22.., 0x33.., 0xcc..}]]]]]
        let expected = format!(
            "8182068182018203d9010283581c{}581c{}581c{}",
            "22".repeat(28),
            "33".repeat(28),
            "cc".repeat(28),
        );
        assert_eq!(hex::encode(bytes), expected, "{rejection:?}");
    }

    /// The rejection carries the tx's whole validity interval, whichever bound was violated, and
    /// is one failure also when an empty interval violates both (cardano-ledger 8af7a3a915,
    /// `Allegra/Rules/Utxo.hs` L242-244).
    ///
    /// Expected bytes are derived from the encoder rules, not captured from a Haskell node. Only
    /// the interval failures are kept: this transaction is deliberately minimal.
    #[test]
    fn a_validity_rejection_reaches_the_wire_with_both_bounds_of_the_tx() {
        use dugite_primitives::time::SlotNo;
        let slot = 300;
        for (invalid_before, invalid_hereafter, violated, failure) in [
            // [2, [[100], [200]], 300]
            (Some(100), Some(200), 1, "8302828118648118c819012c"),
            // [2, [[400], [500]], 300]
            (Some(400), Some(500), 1, "83028281190190811901f419012c"),
            // [2, [[], [200]], 300]
            (None, Some(200), 1, "830282808118c819012c"),
            // [2, [[400], []], 300]
            (Some(400), None, 1, "830282811901908019012c"),
            // [2, [[400], [200]], 300]
            (Some(400), Some(200), 2, "830282811901908118c819012c"),
        ] {
            let tx = minimal_tx(dugite_primitives::transaction::TransactionBody {
                validity_interval_start: invalid_before.map(SlotNo),
                ttl: invalid_hereafter.map(SlotNo),
                ..Default::default()
            });
            let params = dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults();
            let utxo = dugite_ledger::utxo::UtxoSet::new();
            let interval: Vec<VE> = dugite_ledger::validation::validate_transaction(
                &tx, &utxo, &params, slot, 300, None,
            )
            .expect_err("outside its interval")
            .into_iter()
            .filter(|e| matches!(e, VE::TtlExpired { .. } | VE::NotYetValid { .. }))
            .collect();
            assert_eq!(interval.len(), violated, "{interval:?}");

            let rejection = rejection_from_validation_errors(interval, &tx, &utxo, 10);
            let bytes = dugite_network::protocol::local_tx_submission::encode::encode_apply_tx_err(
                &rejection, 6,
            );
            assert_eq!(
                hex::encode(bytes),
                format!("8182068182018200{failure}"),
                "invalid_before {invalid_before:?}, invalid_hereafter {invalid_hereafter:?}"
            );
        }
    }

    /// `ZeroTreasuryWithdrawalsGOV` must be re-derived from
    /// `tx.body.proposal_procedures` (Haskell needs the whole `GovAction`,
    /// which dugite's `ValidationError` never carries — #1025).
    #[test]
    fn enrich_zero_treasury_withdrawals_rederives_from_tx_body() {
        let mut withdrawals = std::collections::BTreeMap::new();
        withdrawals.insert(vec![0x55u8; 29], Lovelace(0));
        let mut body = dugite_primitives::transaction::TransactionBody::default();
        body.proposal_procedures.push(ProposalProcedure {
            deposit: Lovelace(100_000_000_000),
            return_addr: vec![0xAAu8; 29],
            gov_action: GovAction::TreasuryWithdrawals {
                withdrawals,
                policy_hash: None,
            },
            anchor: Anchor {
                url: String::new(),
                data_hash: Hash32::from_bytes([0u8; 32]),
            },
        });
        let tx = minimal_tx(body);

        let errors = vec![VE::ZeroTreasuryWithdrawals {
            offending_proposals: vec!["placeholder".to_string()],
        }];
        let mapped = enrich_validation_errors(errors, &tx, &EmptyUtxo, 10);
        assert_eq!(mapped.len(), 1);
        assert!(
            matches!(
                &mapped[0],
                TxValidationError::ZeroTreasuryWithdrawalsGOV { withdrawals, policy_hash }
                    if withdrawals.len() == 1 && withdrawals[0].1 == 0 && policy_hash.is_none()
            ),
            "expected a real ZeroTreasuryWithdrawalsGOV rebuilt from tx.body, got {:?}",
            mapped[0]
        );
    }

    /// The PV==9 bootstrap skip (`hardforkConwayBootstrapPhase`) must carry
    /// over into the re-derivation, or a bootstrap-phase tx would get a
    /// typed rejection Haskell would never produce.
    #[test]
    fn enrich_zero_treasury_withdrawals_respects_pv9_bootstrap_skip() {
        let mut withdrawals = std::collections::BTreeMap::new();
        withdrawals.insert(vec![0x55u8; 29], Lovelace(0));
        let mut body = dugite_primitives::transaction::TransactionBody::default();
        body.proposal_procedures.push(ProposalProcedure {
            deposit: Lovelace(100_000_000_000),
            return_addr: vec![0xAAu8; 29],
            gov_action: GovAction::TreasuryWithdrawals {
                withdrawals,
                policy_hash: None,
            },
            anchor: Anchor {
                url: String::new(),
                data_hash: Hash32::from_bytes([0u8; 32]),
            },
        });
        let tx = minimal_tx(body);

        let errors = vec![VE::ZeroTreasuryWithdrawals {
            offending_proposals: vec!["placeholder".to_string()],
        }];
        let mapped = enrich_validation_errors(errors, &tx, &EmptyUtxo, 9);
        assert_eq!(mapped.len(), 1);
        assert!(
            matches!(&mapped[0], TxValidationError::ScriptFailed { .. }),
            "PV==9 bootstrap must fall through to the generic arm (no offender found \
             at PV 9, matching `is_treasury_withdrawals_zero_sum`'s bootstrap skip), \
             got {:?}",
            mapped[0]
        );
    }

    /// `OutputBootAddrAttrsTooBigUTXO` must be built from a direct
    /// positional lookup into `tx.body.outputs` — no UTxO join needed since
    /// outputs are the tx's own ordered sequence.
    #[test]
    fn enrich_output_boot_addr_attrs_too_big_indexes_tx_body_outputs() {
        use dugite_primitives::address::{Address, EnterpriseAddress};
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::hash::Hash28;
        use dugite_primitives::network::NetworkId;
        use dugite_primitives::transaction::{OutputDatum, TransactionOutput};
        use dugite_primitives::value::Value;

        let output = TransactionOutput {
            address: Address::Enterprise(EnterpriseAddress {
                network: NetworkId::Mainnet,
                payment: Credential::VerificationKey(Hash28::from_bytes([0x11; 28])),
            }),
            value: Value {
                coin: Lovelace(1_000_000),
                multi_asset: Default::default(),
            },
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: Some(vec![0x82, 0x01, 0x02]),
        };
        let mut body = dugite_primitives::transaction::TransactionBody::default();
        body.outputs.push(output);
        let tx = minimal_tx(body);

        let errors = vec![VE::OutputBootAddrAttrsTooBig {
            oversized_outputs: vec![0],
        }];
        let mapped = enrich_validation_errors(errors, &tx, &EmptyUtxo, 10);
        assert_eq!(mapped.len(), 1);
        match &mapped[0] {
            TxValidationError::OutputBootAddrAttrsTooBigUTXO { outputs_raw_cbor } => {
                // The output re-encoded as Haskell's `EncCBOR (BabbageTxOut era)` does
                // (`[address, value]`), not its wire bytes `raw_cbor`.
                assert_eq!(
                    outputs_raw_cbor,
                    &vec!["82581d61111111111111111111111111111111111111111111111111111111111a000f4240".to_string()]
                );
            }
            other => panic!("expected OutputBootAddrAttrsTooBigUTXO, got {other:?}"),
        }
    }

    /// An out-of-range index must NOT panic or silently drop the failure —
    /// it falls through to the generic arm rather than shipping a
    /// truncated `outputs_raw_cbor` list.
    #[test]
    fn enrich_output_boot_addr_attrs_too_big_falls_back_on_bad_index() {
        let tx = minimal_tx(dugite_primitives::transaction::TransactionBody::default());
        let errors = vec![VE::OutputBootAddrAttrsTooBig {
            oversized_outputs: vec![0], // tx has ZERO outputs
        }];
        let mapped = enrich_validation_errors(errors, &tx, &EmptyUtxo, 10);
        assert_eq!(mapped.len(), 1);
        assert!(matches!(&mapped[0], TxValidationError::ScriptFailed { .. }));
    }

    /// The collateral return is reported under the sentinel index and must
    /// resolve to `tx.body.collateral_return`, as `OutputTooSmall` does.
    #[test]
    fn enrich_output_boot_addr_attrs_too_big_resolves_the_collateral_return() {
        use dugite_primitives::address::{Address, EnterpriseAddress};
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::hash::Hash28;
        use dugite_primitives::network::NetworkId;
        use dugite_primitives::transaction::{OutputDatum, TransactionOutput};
        use dugite_primitives::value::Value;

        let collateral_return = TransactionOutput {
            address: Address::Enterprise(EnterpriseAddress {
                network: NetworkId::Mainnet,
                payment: Credential::VerificationKey(Hash28::from_bytes([0x11; 28])),
            }),
            value: Value {
                coin: Lovelace(1_000_000),
                multi_asset: Default::default(),
            },
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        };
        let body = dugite_primitives::transaction::TransactionBody {
            collateral_return: Some(collateral_return),
            ..Default::default()
        };
        let tx = minimal_tx(body);

        let errors = vec![VE::OutputBootAddrAttrsTooBig {
            oversized_outputs: vec![dugite_ledger::validation::COLLATERAL_RETURN_OUTPUT_INDEX],
        }];
        let mapped = enrich_validation_errors(errors, &tx, &EmptyUtxo, 10);
        assert_eq!(mapped.len(), 1);
        match &mapped[0] {
            TxValidationError::OutputBootAddrAttrsTooBigUTXO { outputs_raw_cbor } => {
                assert_eq!(
                    outputs_raw_cbor,
                    &vec!["82581d61111111111111111111111111111111111111111111111111111111111a000f4240".to_string()]
                );
            }
            other => panic!("expected OutputBootAddrAttrsTooBigUTXO, got {other:?}"),
        }
    }

    /// A Byron output whose HD-payload attribute is `n` bytes (a clear-cut case
    /// either side of the 64 cap), built through the strict wire decoder.
    fn byron_output_with_hd_payload(n: usize) -> dugite_primitives::transaction::TransactionOutput {
        use dugite_primitives::address::byron::{ByronAddrType, ByronAddressPayload};
        use dugite_primitives::address::Address;
        use dugite_primitives::transaction::{OutputDatum, TransactionOutput};
        use dugite_primitives::value::Value;

        // attributes = { 1: bstr(bstr(n bytes)) }, definite-length heads.
        assert!(
            (24..=250).contains(&n),
            "head widths below assume 1-byte lengths"
        );
        let mut attributes = vec![0xa1, 0x01, 0x58, (n + 2) as u8, 0x58, n as u8];
        attributes.extend(std::iter::repeat_n(0xAAu8, n));
        let wire = ByronAddressPayload {
            addr_type: ByronAddrType::PubKey,
            root: [0x44; 28],
            attributes,
        }
        .to_wire_bytes();
        TransactionOutput {
            address: Address::from_bytes(&wire).expect("a strict Byron address"),
            value: Value::lovelace(9_000_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        }
    }

    /// Run the REAL ledger Phase-1 on `tx` at PV 10, then `enrich_validation_errors`,
    /// then `encode_apply_tx_err`, and return the `OutputBootAddrAttrsTooBig`
    /// failure's bytes (`[1,[0,[10, list]]]`, the wrappers stripped) together
    /// with the ledger's own index list.
    fn boot_attrs_failure_through_the_wire(tx: &Transaction) -> (Vec<usize>, Vec<u8>) {
        let mut params = dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults();
        params.protocol_version_major = 10;
        let errors = dugite_ledger::validation::validate_transaction(
            tx, &EmptyUtxo, &params, 1_000, 1_000, None,
        )
        .expect_err("a transaction with an oversized Byron output is refused");
        let indices = errors
            .iter()
            .find_map(|e| match e {
                VE::OutputBootAddrAttrsTooBig { oversized_outputs } => {
                    Some(oversized_outputs.clone())
                }
                _ => None,
            })
            .expect("the ledger reports OutputBootAddrAttrsTooBig");
        let mapped = enrich_validation_errors(errors, tx, &EmptyUtxo, 10);
        let failure = mapped
            .into_iter()
            .find(|e| matches!(e, TxValidationError::OutputBootAddrAttrsTooBigUTXO { .. }))
            .expect("enrichment produced the typed failure, not the generic fallback");
        let bytes =
            dugite_network::protocol::local_tx_submission::encode::encode_apply_tx_err(&failure, 6);
        // `[[6, [failure]]]`: strip HFC array(1), `[era, failures]`, era, array(1).
        assert_eq!(
            &bytes[..4],
            &[0x81, 0x82, 0x06, 0x81],
            "ApplyTxErr wrappers"
        );
        (indices, bytes[4..].to_vec())
    }

    /// The failure bytes `[1,[0,[10, list(n)[TxOut...]]]]`, TxOuts as
    /// `encode_ledger_transaction_output` writes them.
    fn expected_boot_attrs_failure(
        outs: &[&dugite_primitives::transaction::TransactionOutput],
    ) -> Vec<u8> {
        let mut want = vec![0x82, 0x01, 0x82, 0x00, 0x82, 0x0A, 0x80 + outs.len() as u8];
        for o in outs {
            want.extend(dugite_serialization::encode_ledger_transaction_output(o));
        }
        want
    }

    /// Ledger -> enrich -> encode for a COLLATERAL RETURN: the bytes carry the
    /// collateral return's own `TxOut`.
    #[test]
    fn collateral_return_boot_attrs_failure_reaches_the_wire_with_its_txout() {
        let col_ret = byron_output_with_hd_payload(65);
        let body = dugite_primitives::transaction::TransactionBody {
            collateral_return: Some(col_ret.clone()),
            ..Default::default()
        };
        let tx = minimal_tx(body);
        let (indices, bytes) = boot_attrs_failure_through_the_wire(&tx);
        assert_eq!(
            indices,
            vec![dugite_ledger::validation::COLLATERAL_RETURN_OUTPUT_INDEX]
        );
        assert_eq!(
            hex::encode(&bytes),
            hex::encode(expected_boot_attrs_failure(&[&col_ret])),
            "the wire failure must list exactly the collateral return's TxOut"
        );
    }

    /// Regular outputs over the cap come first and the collateral return last,
    /// in the ledger's index list AND on the wire (Haskell `filter`s
    /// `allOutputs`, the outputs followed by the collateral return).
    #[test]
    fn regular_outputs_precede_the_collateral_return_on_the_wire() {
        let out0 = byron_output_with_hd_payload(65);
        let out2 = byron_output_with_hd_payload(80);
        let col_ret = byron_output_with_hd_payload(70);
        let mut small = out0.clone();
        small.address = dugite_primitives::address::Address::Enterprise(
            dugite_primitives::address::EnterpriseAddress {
                network: dugite_primitives::network::NetworkId::Mainnet,
                payment: dugite_primitives::credentials::Credential::VerificationKey(
                    dugite_primitives::hash::Hash28::from_bytes([0x11; 28]),
                ),
            },
        );
        let body = dugite_primitives::transaction::TransactionBody {
            outputs: vec![out0.clone(), small, out2.clone()],
            collateral_return: Some(col_ret.clone()),
            ..Default::default()
        };
        let tx = minimal_tx(body);
        let (indices, bytes) = boot_attrs_failure_through_the_wire(&tx);
        assert_eq!(
            indices,
            vec![
                0,
                2,
                dugite_ledger::validation::COLLATERAL_RETURN_OUTPUT_INDEX
            ],
            "regular indices ascending, the sentinel last"
        );
        assert_eq!(
            hex::encode(&bytes),
            hex::encode(expected_boot_attrs_failure(&[&out0, &out2, &col_ret])),
            "wire order: out 0, out 2, then the collateral return"
        );
    }

    /// `BabbageOutputTooSmallUTxO` must aggregate every offending
    /// `ValidationError::OutputTooSmall` occurrence from ONE
    /// `validate_transaction` call into a single typed arm, re-encoding
    /// each offending output via its `output_index` — mirroring Haskell's
    /// per-tx (not per-output) `NonEmpty` aggregation.
    #[test]
    fn enrich_output_too_small_aggregates_multiple_outputs_by_index() {
        use dugite_primitives::address::{Address, EnterpriseAddress};
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::hash::Hash28;
        use dugite_primitives::network::NetworkId;
        use dugite_primitives::transaction::{OutputDatum, TransactionOutput};
        use dugite_primitives::value::Value;

        let make_output = |raw: Vec<u8>, coin: u64| TransactionOutput {
            address: Address::Enterprise(EnterpriseAddress {
                network: NetworkId::Mainnet,
                payment: Credential::VerificationKey(Hash28::from_bytes([0x11; 28])),
            }),
            value: Value {
                coin: Lovelace(coin),
                multi_asset: Default::default(),
            },
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: Some(raw),
        };
        let mut body = dugite_primitives::transaction::TransactionBody::default();
        body.outputs.push(make_output(vec![0x82, 0x01, 0x02], 1)); // index 0
        body.outputs
            .push(make_output(vec![0x82, 0x03, 0x04], 999_999)); // index 1, NOT offending
        body.outputs.push(make_output(vec![0x82, 0x05, 0x06], 2)); // index 2
        let tx = minimal_tx(body);

        let errors = vec![
            VE::OutputTooSmall {
                minimum: 1_000_000,
                actual: 1,
                output_index: 0,
            },
            VE::OutputTooSmall {
                minimum: 2_000_000,
                actual: 2,
                output_index: 2,
            },
        ];
        let mapped = enrich_validation_errors(errors, &tx, &EmptyUtxo, 10);
        assert_eq!(mapped.len(), 1);
        match &mapped[0] {
            TxValidationError::BabbageOutputTooSmallUTxO { outputs } => {
                assert_eq!(
                    outputs,
                    &vec![
                        // Re-encoded `[address, value]`, not the wire bytes `raw_cbor`.
                        (
                            "82581d611111111111111111111111111111111111111111111111111111111101"
                                .to_string(),
                            1_000_000
                        ),
                        (
                            "82581d611111111111111111111111111111111111111111111111111111111102"
                                .to_string(),
                            2_000_000
                        ),
                    ]
                );
            }
            other => panic!("expected BabbageOutputTooSmallUTxO, got {other:?}"),
        }
    }

    /// `OutputTooBigUTxO` aggregates every `OutputValueTooLarge` of one
    /// validation call into ONE failure, resolves the collateral-return
    /// sentinel, and lists the offenders in REVERSE sequence order (Haskell's
    /// `foldl'` prepends, `Alonzo/Rules/Utxo.hs:438-444`).
    #[test]
    fn enrich_output_too_big_aggregates_in_reverse_sequence_order() {
        use dugite_primitives::address::{Address, EnterpriseAddress};
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::hash::Hash28;
        use dugite_primitives::network::NetworkId;
        use dugite_primitives::transaction::{OutputDatum, TransactionOutput};
        use dugite_primitives::value::Value;

        let make_output = |coin: u64| TransactionOutput {
            address: Address::Enterprise(EnterpriseAddress {
                network: NetworkId::Mainnet,
                payment: Credential::VerificationKey(Hash28::from_bytes([0x11; 28])),
            }),
            value: Value {
                coin: Lovelace(coin),
                multi_asset: Default::default(),
            },
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        };
        let mut body = dugite_primitives::transaction::TransactionBody::default();
        body.outputs.push(make_output(1)); // index 0
        body.outputs.push(make_output(2)); // index 1
        body.collateral_return = Some(make_output(3));
        let tx = minimal_tx(body);
        let too_big = |output_index| VE::OutputValueTooLarge {
            maximum: 0,
            actual: 1,
            output_index,
        };
        let errors = vec![
            too_big(0),
            too_big(1),
            too_big(dugite_ledger::validation::COLLATERAL_RETURN_OUTPUT_INDEX),
        ];
        let mapped = enrich_validation_errors(errors, &tx, &EmptyUtxo, 10);
        assert_eq!(mapped.len(), 1, "one aggregated failure: {mapped:?}");
        match &mapped[0] {
            TxValidationError::OutputTooBigUTxO { outputs } => {
                let coins: Vec<&str> = outputs.iter().map(|(_, _, o)| o.as_str()).collect();
                assert_eq!(
                    coins,
                    vec![
                        // collateral return (coin 3), then index 1 (coin 2), then index 0.
                        "82581d611111111111111111111111111111111111111111111111111111111103",
                        "82581d611111111111111111111111111111111111111111111111111111111102",
                        "82581d611111111111111111111111111111111111111111111111111111111101",
                    ]
                );
            }
            other => panic!("expected OutputTooBigUTxO, got {other:?}"),
        }
    }

    /// The sentinel index resolves to `body.collateral_return` — Haskell
    /// folds the collateral-return output into the SAME
    /// `BabbageOutputTooSmallUTxO` via `allSizedOutputsTxBodyF`, and 18d in
    /// the tx-zoo pins this on the wire.
    #[test]
    fn enrich_output_too_small_resolves_collateral_return_sentinel() {
        use dugite_primitives::address::{Address, EnterpriseAddress};
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::hash::Hash28;
        use dugite_primitives::network::NetworkId;
        use dugite_primitives::transaction::{OutputDatum, TransactionOutput};
        use dugite_primitives::value::Value;

        let body = dugite_primitives::transaction::TransactionBody {
            collateral_return: Some(TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    network: NetworkId::Mainnet,
                    payment: Credential::VerificationKey(Hash28::from_bytes([0x22; 28])),
                }),
                value: Value {
                    coin: Lovelace(1),
                    multi_asset: Default::default(),
                },
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: Some(vec![0x82, 0x0a, 0x0b]),
            }),
            ..Default::default()
        };
        let tx = minimal_tx(body);

        let errors = vec![VE::OutputTooSmall {
            minimum: 1_500_000,
            actual: 1,
            output_index: dugite_ledger::validation::COLLATERAL_RETURN_OUTPUT_INDEX,
        }];
        let mapped = enrich_validation_errors(errors, &tx, &EmptyUtxo, 10);
        assert_eq!(mapped.len(), 1);
        match &mapped[0] {
            TxValidationError::BabbageOutputTooSmallUTxO { outputs } => {
                // The output re-encoded as Haskell's `EncCBOR (BabbageTxOut era)` does
                // (`[address, value]`), not its wire bytes `raw_cbor`.
                assert_eq!(
                    outputs,
                    &vec![(
                        "82581d612222222222222222222222222222222222222222222222222222222201"
                            .to_string(),
                        1_500_000
                    )]
                );
            }
            other => panic!("expected BabbageOutputTooSmallUTxO, got {other:?}"),
        }
    }

    /// An out-of-range `output_index` must NOT panic or silently drop the
    /// failure — it falls through to `convert_validation_error`'s existing
    /// (unenriched) `TxValidationError::OutputTooSmall` mapping rather than
    /// shipping a truncated `outputs` list. Unlike `OutputBootAddrAttrsTooBig`
    /// above, `OutputTooSmall` already has a direct (if wire-unencoded)
    /// `TxValidationError` counterpart, so the fallback here is that
    /// variant, not `ScriptFailed`.
    #[test]
    fn enrich_output_too_small_falls_back_on_bad_index() {
        let tx = minimal_tx(dugite_primitives::transaction::TransactionBody::default());
        let errors = vec![VE::OutputTooSmall {
            minimum: 1_000_000,
            actual: 1,
            output_index: 0, // tx has ZERO outputs
        }];
        let mapped = enrich_validation_errors(errors, &tx, &EmptyUtxo, 10);
        assert_eq!(mapped.len(), 1);
        assert!(matches!(
            &mapped[0],
            TxValidationError::OutputTooSmall {
                minimum: 1_000_000,
                actual: 1,
            }
        ));
    }

    /// `MissingRequiredDatumsUTXOW`'s "provided" set needs the preserved raw
    /// CBOR spans; without them (`raw_plutus_data_cbor: None`, e.g. from a
    /// re-serialized tx), enrichment must decline rather than guess, and the
    /// occurrence falls through to the generic arm.
    #[test]
    fn enrich_missing_datum_witness_falls_back_without_raw_spans() {
        let mut tx = minimal_tx(dugite_primitives::transaction::TransactionBody::default());
        // A datum IS supplied, but its original bytes were not kept.
        tx.witness_set
            .plutus_data
            .push(dugite_primitives::transaction::PlutusData::Integer(
                1.into(),
            ));
        let errors = vec![VE::MissingDatumWitness("11".repeat(32))];
        let mapped = enrich_validation_errors(errors, &tx, &EmptyUtxo, 10);
        assert_eq!(mapped.len(), 1);
        assert!(matches!(&mapped[0], TxValidationError::ScriptFailed { .. }));
    }

    /// No datum at all in the witness set is a fact, not a missing derivation: the
    /// "received data hashes" half of `MissingRequiredDatums` is the EMPTY set.
    /// (Left generic before, so a transaction that supplied no datums — the common
    /// way to omit a needed one — never got the typed failure.)
    #[test]
    fn enrich_missing_datum_witness_with_no_datums_has_an_empty_provided_set() {
        let tx = minimal_tx(dugite_primitives::transaction::TransactionBody::default());
        let errors = vec![VE::MissingDatumWitness("11".repeat(32))];
        let mapped = enrich_validation_errors(errors, &tx, &EmptyUtxo, 10);
        assert_eq!(mapped.len(), 1);
        let TxValidationError::MissingRequiredDatumsUTXOW { missing, provided } = &mapped[0] else {
            panic!("expected MissingRequiredDatumsUTXOW, got {:?}", mapped[0]);
        };
        assert_eq!(missing, &vec!["11".repeat(32)]);
        assert!(provided.is_empty());
    }

    /// The second field of `NotAllowedSupplementalDatums` for a transaction of `era` that names
    /// datums everywhere it can, as the small integers whose datums it holds.
    ///
    /// Supplied in the witness set: 1 (named nowhere), 2 (an output), 4 (required by a spent
    /// Plutus input, and on an output too), 5 (a reference input), 6 (the collateral return).
    /// Not supplied: 3 (an output), 7 (a reference input). Alonzo has no reference inputs and
    /// no collateral return, so 5 and 6 are left out there.
    fn supplied_supplemental(era: dugite_primitives::era::Era) -> Vec<u8> {
        use dugite_primitives::address::{Address, EnterpriseAddress};
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::hash::{blake2b_224_tagged, blake2b_256, Hash28};
        use dugite_primitives::transaction::{
            OutputDatum, PlutusData, TransactionInput, TransactionOutput,
        };
        use dugite_primitives::value::Value;

        // The CBOR of an integer below 24 is one byte.
        let datum_hash = |n: u8| blake2b_256(&[n]);
        let out = |payment: Credential, n: u8| TransactionOutput {
            address: Address::Enterprise(EnterpriseAddress {
                network: dugite_primitives::network::NetworkId::Mainnet,
                payment,
            }),
            value: Value::lovelace(1_000_000),
            datum: OutputDatum::DatumHash(datum_hash(n)),
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        };
        let key = Credential::VerificationKey(Hash28::from_bytes([0x11; 28]));
        let txin = |b: u8| TransactionInput {
            transaction_id: Hash32::from_bytes([b; 32]),
            index: 0,
        };
        let script = vec![0x01];

        let mut utxo = dugite_ledger::utxo::UtxoSet::new();
        utxo.insert(
            txin(0xA4),
            out(Credential::Script(blake2b_224_tagged(1, &script)), 4),
        );
        utxo.insert(txin(0xA5), out(key.clone(), 5));
        utxo.insert(txin(0xA7), out(key.clone(), 7));

        let mut tx = minimal_tx(dugite_primitives::transaction::TransactionBody {
            inputs: vec![txin(0xA4)],
            outputs: [2, 3, 4].map(|n| out(key.clone(), n)).to_vec(),
            ..Default::default()
        });
        tx.era = era;
        tx.witness_set.plutus_v1_scripts = vec![script];
        let mut supplied = vec![1u8, 2, 4];
        if era > dugite_primitives::era::Era::Alonzo {
            tx.body.reference_inputs = vec![txin(0xA5), txin(0xA7)];
            tx.body.collateral_return = Some(out(key, 6));
            supplied.extend([5, 6]);
        }
        tx.witness_set.plutus_data = supplied
            .iter()
            .map(|n| PlutusData::Integer((*n).into()))
            .collect();

        let errors = vec![VE::ExtraDatumWitness(datum_hash(1).to_hex())];
        let mapped = enrich_validation_errors(errors, &tx, &utxo, 10);
        let [TxValidationError::NotAllowedSupplementalDatumsUTXOW { extra, allowed }] = &mapped[..]
        else {
            panic!("expected one NotAllowedSupplementalDatumsUTXOW, got {mapped:?}");
        };
        assert_eq!(extra, &vec![datum_hash(1).to_hex()]);
        assert!(allowed.is_sorted(), "a Set is sent in order: {allowed:?}");
        let mut named: Vec<u8> = allowed
            .iter()
            .map(|hash| {
                (0..24)
                    .find(|n| datum_hash(*n).to_hex() == *hash)
                    .expect("a datum of this test")
            })
            .collect();
        named.sort_unstable();
        named
    }

    /// `okSupplimentalDHs` (`Alonzo/Rules/Utxow.hs:237-245`) is what the witness set holds of the
    /// allowed datums, less those a spent input requires; not every datum hash on an output.
    #[test]
    fn supplemental_datums_of_an_alonzo_tx_are_those_supplied_for_its_outputs() {
        assert_eq!(
            supplied_supplemental(dugite_primitives::era::Era::Alonzo),
            [2]
        );
    }

    /// From Babbage on, reference inputs and the collateral return allow a datum too
    /// (`Babbage/UTxO.hs:74-84`).
    #[test]
    fn supplemental_datums_of_a_babbage_tx_include_reference_inputs_and_collateral_return() {
        assert_eq!(
            supplied_supplemental(dugite_primitives::era::Era::Babbage),
            [2, 5, 6]
        );
    }

    /// Conway uses Babbage's function (`Conway/UTxO.hs:137`).
    #[test]
    fn supplemental_datums_of_a_conway_tx_are_as_in_babbage() {
        assert_eq!(
            supplied_supplemental(dugite_primitives::era::Era::Conway),
            [2, 5, 6]
        );
    }

    /// `ScriptsNotPaidUTxOUTXO` must resolve each offending TxIn against
    /// the SAME UTxO view Phase-1 validation already used, and decline
    /// (fall through to generic) when the input can't be resolved rather
    /// than shipping a partial map.
    #[test]
    fn enrich_script_locked_collateral_resolves_against_utxo_view() {
        struct OneUtxo;
        impl dugite_ledger::utxo::UtxoLookup for OneUtxo {
            fn lookup(
                &self,
                input: &dugite_primitives::transaction::TransactionInput,
            ) -> Option<dugite_primitives::transaction::TransactionOutput> {
                use dugite_primitives::address::{Address, EnterpriseAddress};
                use dugite_primitives::credentials::Credential;
                use dugite_primitives::hash::Hash28;
                use dugite_primitives::transaction::{OutputDatum, TransactionOutput};
                use dugite_primitives::value::Value;
                if input.index == 0 {
                    Some(TransactionOutput {
                        address: Address::Enterprise(EnterpriseAddress {
                            network: dugite_primitives::network::NetworkId::Mainnet,
                            payment: Credential::Script(Hash28::from_bytes([0x22; 28])),
                        }),
                        value: Value {
                            coin: Lovelace(5_000_000),
                            multi_asset: Default::default(),
                        },
                        datum: OutputDatum::None,
                        script_ref: None,
                        is_legacy: false,
                        raw_cbor: Some(vec![0x82, 0x03, 0x04]),
                    })
                } else {
                    None
                }
            }
        }

        let tx = minimal_tx(dugite_primitives::transaction::TransactionBody::default());
        let resolvable_input = format!("{}#0", hex::encode([0x99u8; 32]));
        let unresolvable_input = format!("{}#1", hex::encode([0x99u8; 32]));

        // Resolvable case.
        let errors = vec![VE::ScriptLockedCollateral {
            inputs: vec![resolvable_input.clone()],
        }];
        let mapped = enrich_validation_errors(errors, &tx, &OneUtxo, 10);
        assert_eq!(mapped.len(), 1);
        match &mapped[0] {
            TxValidationError::ScriptsNotPaidUTxOUTXO { inputs_outputs } => {
                assert_eq!(inputs_outputs.len(), 1);
                assert_eq!(inputs_outputs[0].0, resolvable_input);
                // The output re-encoded as Haskell's `EncCBOR (BabbageTxOut era)` does
                // (`[address, value]`), not its wire bytes `raw_cbor`.
                assert_eq!(
                    inputs_outputs[0].1,
                    "82581d71222222222222222222222222222222222222222222222222222222221a004c4b40"
                );
            }
            other => panic!("expected ScriptsNotPaidUTxOUTXO, got {other:?}"),
        }

        // Unresolvable case — must decline, not emit a partial map.
        let errors = vec![VE::ScriptLockedCollateral {
            inputs: vec![unresolvable_input],
        }];
        let mapped = enrich_validation_errors(errors, &tx, &OneUtxo, 10);
        assert_eq!(mapped.len(), 1);
        assert!(matches!(&mapped[0], TxValidationError::ScriptFailed { .. }));
    }

    /// `checkScriptIntegrityHash` (cardano-ledger 12.0.1 `Alonzo/Rules/Utxow.hs` L278-298) has one
    /// failure for a wrong hash, one that should not be there and one that is not: below version 11
    /// `PPViewHashesDontMatch mismatch` (tag 13), from it on `ScriptIntegrityHashMismatch mismatch
    /// (originalBytes <$> scriptIntegrity)` (tag 18).
    #[test]
    fn every_integrity_hash_failure_has_the_form_of_its_version() {
        use dugite_ledger::validation::ScriptIntegrityBytes;
        use dugite_network::protocol::local_tx_submission::encode::encode_apply_tx_err;
        let (declared, computed) = ("aa".repeat(32), "bb".repeat(32));
        let (a, b) = (format!("815820{declared}"), format!("815820{computed}"));
        for version in [10, 11] {
            let preimage = || ScriptIntegrityBytes(vec![0xa0, 0xa0]);
            let wrong = VE::ScriptDataHashMismatch {
                expected: declared.clone(),
                actual: computed.clone(),
                preimage: preimage(),
            };
            let unexpected = VE::UnexpectedScriptDataHash {
                declared: declared.clone(),
            };
            let missing = VE::MissingScriptDataHash {
                computed: computed.clone(),
                preimage: preimage(),
            };
            for (error, mismatch, bytes) in [
                (wrong, format!("{a}{b}"), "8142a0a0"),
                (unexpected, format!("{a}80"), "80"),
                (missing, format!("80{b}"), "8142a0a0"),
            ] {
                let error = convert_validation_error_at_pv(error, version);
                // A log line says how many bytes there are, and a client gets them.
                let has_bytes = version >= 11 && bytes != "80";
                for logged in [
                    format!("{error:?}"),
                    format!("{error:#?}"),
                    error.to_string(),
                ] {
                    let logged = logged.to_lowercase();
                    assert!(
                        !logged.contains("a0a0") && !logged.contains("160"),
                        "{logged}"
                    );
                    assert_eq!(logged.contains("2 bytes"), has_bytes, "{logged}");
                }
                let reply = hex::encode(encode_apply_tx_err(&error, 6));
                let expected = if version < 11 {
                    format!("8201830d{mismatch}")
                } else {
                    format!("8201831282{mismatch}{bytes}")
                };
                assert!(reply.ends_with(&expected), "{version}: {reply}");
            }
        }
    }

    /// The one failure for a retirement too early or too late names the current epoch and the last
    /// one allowed (`Shelley/Rules/Pool.hs` L300-312 of cardano-ledger 12.0.1). The bytes are
    /// those of cardano-node 12.0.1 for epoch 1199 and an eMax of 18.
    #[test]
    fn a_retirement_too_early_names_the_last_epoch_allowed() {
        use dugite_network::protocol::local_tx_submission::encode::encode_apply_tx_err;
        let error = convert_validation_error(VE::PoolRetirementTooEarly {
            retirement_epoch: 1199,
            current_epoch: 1199,
            max_epoch: 1217,
        });
        let reply = |era| hex::encode(encode_apply_tx_err(&error, era));
        assert!(
            reply(7).ends_with("8301821904af1904af821904af1904c1"),
            "{}",
            reply(7)
        );
        assert!(reply(6).ends_with("84011904af1904af1904c1"), "{}", reply(6));
    }

    /// #979 acceptance criterion 4 — the PV inversion.
    ///
    /// `hardforkConwayDELEGIncorrectDepositsAndRefunds` is `pvMajor > 10`, so
    /// the same ledger error must produce DIFFERENT wire failures either side
    /// of PV 11. Getting this backwards is #978 exactly: the reachable case
    /// degrades while the implemented arm is dead code.
    #[test]
    fn deleg_deposit_and_refund_are_pv_gated() {
        use dugite_ledger::validation::ValidationError as VE;

        for pv in [9u64, 10] {
            assert!(
                matches!(
                    convert_validation_error_at_pv(
                        VE::StakeRegistrationDepositMismatch {
                            declared: 1,
                            expected: 2
                        },
                        pv
                    ),
                    TxValidationError::IncorrectDepositDELEG { supplied: 1 }
                ),
                "PV{pv}: deposit mismatch must use the pre-PV11 constructor"
            );
            assert!(
                matches!(
                    convert_validation_error_at_pv(
                        VE::StakeDeregistrationRefundMismatch {
                            declared: 3,
                            expected: 4
                        },
                        pv
                    ),
                    // Pre-PV11 the REFUND is reported through the same
                    // `IncorrectDepositDELEG` constructor — there is no
                    // separate refund tag before the split.
                    TxValidationError::IncorrectDepositDELEG { supplied: 3 }
                ),
                "PV{pv}: refund mismatch must also use IncorrectDepositDELEG"
            );
        }

        for pv in [11u64, 12] {
            assert!(matches!(
                convert_validation_error_at_pv(
                    VE::StakeRegistrationDepositMismatch {
                        declared: 1,
                        expected: 2
                    },
                    pv
                ),
                TxValidationError::DepositIncorrectDELEG {
                    supplied: 1,
                    expected: 2
                }
            ));
            assert!(matches!(
                convert_validation_error_at_pv(
                    VE::StakeDeregistrationRefundMismatch {
                        declared: 3,
                        expected: 4
                    },
                    pv
                ),
                TxValidationError::RefundIncorrectDELEG {
                    supplied: 3,
                    expected: 4
                }
            ));
        }
    }

    /// #979: the counterpart-bearing predicates must NOT be generic any more.
    ///
    /// This is the direction that regressed for years — an arm quietly falling
    /// through to `ScriptFailed` reaches cardano-cli as
    /// `ConwayMempoolFailure "transaction validation failed"`, which the
    /// bidirectional parity oracle scores CLASSDIFF the moment a test
    /// exercises it.
    #[test]
    fn predicates_with_a_haskell_counterpart_are_typed() {
        use dugite_ledger::validation::ValidationError as VE;
        let bls_key = Box::new(dugite_primitives::transaction::PoolBlsKey {
            public_key: vec![0x66; 192],
            possession_proof: vec![0x77; 96],
        });

        let cases: Vec<VE> = vec![
            VE::StakeKeyAlreadyRegistered {
                credential_hash: "00".repeat(32),
            },
            VE::StakeKeyNotRegisteredForDelegation {
                credential_hash: "00".repeat(32),
            },
            VE::DelegateeDRepNotRegistered {
                drep_id: "00".repeat(32),
            },
            VE::DelegateePoolNotRegistered {
                pool_id: "11".repeat(28),
            },
            VE::StakePoolNotRegisteredForRetirement {
                pool_id: "11".repeat(28),
            },
            VE::StakeRegistrationDepositMismatch {
                declared: 1,
                expected: 2,
            },
            VE::StakeDeregistrationRefundMismatch {
                declared: 1,
                expected: 2,
            },
            VE::StakeKeyHasNonZeroBalance {
                credential_hash: "00".repeat(32),
                balance: 7,
            },
            VE::DRepAlreadyRegistered {
                credential_hash: "00".repeat(32),
            },
            VE::DRepIncorrectDeposit {
                declared: 1,
                expected: 500_000_000,
            },
            VE::DRepIncorrectRefund {
                credential_hash: "00".repeat(32),
                declared: 1,
                expected: 2,
            },
            VE::CommitteeHasPreviouslyResigned {
                cold_credential_hash: "00".repeat(32),
            },
            VE::UnelectedCommitteeMember {
                cold_credential_hash: "00".repeat(32),
            },
            VE::StakePoolCostTooLow {
                actual: 1,
                minimum: 2,
            },
            VE::PoolMedataHashTooBig {
                pool: "11".repeat(28),
                hash_size: 64,
            },
            VE::VrfKeyHashAlreadyRegistered {
                vrf_keyhash: "22".repeat(32),
                existing_pool_id: "11".repeat(28),
            },
            VE::BlsKeyInvalidProofOfPossession {
                pool: "11".repeat(28),
                key: bls_key.clone(),
            },
            VE::BlsKeyAlreadyRegistered {
                pool: "11".repeat(28),
                key: bls_key,
            },
            VE::PoolRetirementTooLate {
                retirement_epoch: 99,
                current_epoch: 5,
                e_max: 5,
                max_epoch: 10,
            },
            VE::PoolRetirementTooEarly {
                retirement_epoch: 1,
                current_epoch: 5,
                max_epoch: 23,
            },
            VE::InvalidMetadata {
                labels: vec![7],
                malformed_scripts: vec![],
            },
            VE::ExtraneousScriptWitness {
                hashes: vec!["33".repeat(28)],
            },
            VE::MalformedScriptWitnesses {
                hashes: vec!["33".repeat(28)],
            },
            VE::MalformedReferenceScripts {
                hashes: vec!["33".repeat(28)],
            },
            VE::ExtraRedeemer {
                tag: "Spend".to_string(),
                index: 0,
            },
            VE::UnspendableUTxONoDatumHash {
                input: format!("{}#0", "44".repeat(32)),
                language: "PlutusV2".to_string(),
            },
            VE::ConflictingCommitteeUpdate {
                conflicts: vec!["00".repeat(32)],
            },
            VE::ExpirationEpochTooSmall {
                invalid_members: vec![("00".repeat(32), 5)],
            },
            VE::TreasuryWithdrawalReturnAccountsDoNotExist {
                bad_addrs: vec![format!("e0{}", "55".repeat(28))],
            },
            VE::TreasuryWithdrawalsNetworkIdMismatch {
                expected: 0,
                mismatched: vec![(format!("e0{}", "55".repeat(28)), 1)],
            },
            VE::ProposalProcedureNetworkIdMismatch {
                expected: 0,
                mismatched: vec![(format!("e0{}", "55".repeat(28)), 1)],
            },
            VE::InvalidGuardrailsScriptHash {
                got: None,
                expected: Some(dugite_primitives::hash::Hash28::from_bytes([0x66; 28])),
            },
            VE::WdrlNotDelegatedToDRep {
                credential_hash: "77".repeat(28),
            },
            VE::TreasuryValueMismatch {
                declared: 1,
                actual: 2,
            },
        ];
        for v in cases {
            let label = format!("{v:?}");
            let mapped = convert_validation_error(v);
            assert!(
                !matches!(mapped, TxValidationError::ScriptFailed { .. }),
                "still degrading to ScriptFailed: {label}"
            );
        }
    }

    /// GOV predicate failures now produce dedicated `TxValidationError` variants
    /// (not `ScriptFailed`) so that the CBOR encoder can emit structured
    /// `ConwayGovPredFailure` wire format instead of a generic `ConwayMempoolFailure`.
    #[test]
    fn convert_validation_error_maps_gov_predicates_to_dedicated_variants() {
        use dugite_ledger::validation::ValidationError as VE;

        // ProposalDepositIncorrect: typed, carrying both amounts, so the wire
        // form is ConwayGovPredFailure tag 4 rather than a generic mempool
        // failure. Verified end-to-end: cardano-cli 11.0.0.0 decodes it and
        // prints "ProposalDepositIncorrect".
        let mapped = convert_validation_error(VE::ProposalDepositIncorrect {
            declared: 1,
            expected: 100_000_000_000,
        });
        assert!(
            matches!(
                mapped,
                TxValidationError::ProposalDepositIncorrect {
                    declared: 1,
                    expected: 100_000_000_000
                }
            ),
            "ProposalDepositIncorrect must map to its own variant, got {mapped:?}"
        );

        let mapped = convert_validation_error(VE::DisallowedVoters { violations: vec![] });
        assert!(
            matches!(mapped, TxValidationError::DisallowedVoters { .. }),
            "DisallowedVoters must map to DisallowedVoters variant, got {mapped:?}"
        );

        let mapped = convert_validation_error(VE::VotersDoNotExist { voters: vec![] });
        assert!(
            matches!(mapped, TxValidationError::VotersDoNotExist { .. }),
            "VotersDoNotExist must map to VotersDoNotExist variant, got {mapped:?}"
        );

        let mapped = convert_validation_error(VE::VotingOnExpiredGovAction {
            expired_votes: vec![],
        });
        assert!(
            matches!(mapped, TxValidationError::VotingOnExpiredGovAction { .. }),
            "VotingOnExpiredGovAction must map to dedicated variant, got {mapped:?}"
        );

        let mapped = convert_validation_error(VE::GovActionsDoNotExist { action_ids: vec![] });
        assert!(
            matches!(mapped, TxValidationError::GovActionsDoNotExist { .. }),
            "GovActionsDoNotExist must map to dedicated variant, got {mapped:?}"
        );

        let mapped =
            convert_validation_error(VE::ProposalReturnAccountDoesNotExist { bad_addrs: vec![] });
        assert!(
            matches!(
                mapped,
                TxValidationError::ProposalReturnAccountDoesNotExist { .. }
            ),
            "ProposalReturnAccountDoesNotExist must map to dedicated variant, got {mapped:?}"
        );

        let mapped = convert_validation_error(VE::UnelectedCommitteeVoters { hot_keys: vec![] });
        assert!(
            matches!(mapped, TxValidationError::UnelectedCommitteeVoters { .. }),
            "UnelectedCommitteeVoters must map to dedicated variant, got {mapped:?}"
        );
    }

    #[test]
    fn convert_validation_error_maps_size_predicates_to_size_variants() {
        use dugite_ledger::validation::ValidationError as VE;

        // `TxRefScriptSizeTooLarge` is intentionally remapped to `TxTooLarge`
        // because that is the closest semantic match — exercised here so
        // future refactors keep the mapping intentional rather than accidental.
        let e = convert_validation_error(VE::TxRefScriptSizeTooLarge {
            actual: 2048,
            limit: 1024,
        });
        assert!(matches!(
            e,
            TxValidationError::TxTooLarge {
                maximum: 1024,
                actual: 2048
            }
        ));

        let e = convert_validation_error(VE::OutputValueTooLarge {
            maximum: 5000,
            actual: 6000,
            output_index: 0,
        });
        assert!(matches!(
            e,
            TxValidationError::OutputValueTooLarge {
                maximum: 5000,
                actual: 6000
            }
        ));
    }

    /// `MissingRedeemersUTXOW` names the purpose item by (tag, index). The
    /// index space is the LEDGER's, so Reward must name the SCRIPT account at
    /// index 0 (not the key account that byte order puts there) and Vote must
    /// name the script DRep at index 1 (not the derived-order voter).
    #[test]
    fn enrich_missing_redeemer_names_the_ledger_ordered_item() {
        use dugite_network::PlutusPurposeItem;
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::hash::Hash28;
        use dugite_primitives::transaction::{GovActionId, Vote, Voter, VotingProcedure};

        let mut key_acct = vec![0xe0u8];
        key_acct.extend_from_slice(&[0x11; 28]);
        let mut script_acct = vec![0xf0u8];
        script_acct.extend_from_slice(&[0x99; 28]);

        let key_drep = Voter::DRep(Credential::VerificationKey(Hash28::from_bytes([0x0c; 28])));
        let script_a = Voter::DRep(Credential::Script(Hash28::from_bytes([0xae; 28])));
        let script_d = Voter::DRep(Credential::Script(Hash28::from_bytes([0xd1; 28])));

        let mut body = dugite_primitives::transaction::TransactionBody::default();
        body.withdrawals.insert(key_acct, Lovelace(1));
        body.withdrawals.insert(script_acct.clone(), Lovelace(0));
        for v in [&key_drep, &script_a, &script_d] {
            body.voting_procedures.entry(v.clone()).or_default().insert(
                GovActionId {
                    transaction_id: Hash32::from_bytes([0u8; 32]),
                    action_index: 0,
                },
                VotingProcedure {
                    vote: Vote::Yes,
                    anchor: None,
                },
            );
        }
        let tx = minimal_tx(body);

        let errors = vec![
            VE::MissingRedeemer {
                tag: "Reward".to_string(),
                index: 0,
                script_hash: "99".repeat(28),
            },
            VE::MissingRedeemer {
                tag: "Vote".to_string(),
                index: 1,
                script_hash: "d1".repeat(28),
            },
        ];
        let mapped = enrich_validation_errors(errors, &tx, &EmptyUtxo, 10);
        assert_eq!(mapped.len(), 1, "one aggregated MissingRedeemers frame");
        let TxValidationError::MissingRedeemersUTXOW { entries } = &mapped[0] else {
            panic!("expected MissingRedeemersUTXOW, got {:?}", mapped[0]);
        };
        assert_eq!(entries.len(), 2);
        assert!(
            matches!(&entries[0].0, PlutusPurposeItem::Withdrawing { account }
                if *account == hex::encode(&script_acct)),
            "Reward index 0 is the script account, got {:?}",
            entries[0].0
        );
        assert!(
            matches!(&entries[1].0, PlutusPurposeItem::Voting(v) if **v == script_d),
            "Vote index 1 is the second script DRep, got {:?}",
            entries[1].0
        );
    }

    // ══ UTXOW aggregation: one Haskell failure per predicate ═══════════════

    fn aux_data(raw_cbor: Option<Vec<u8>>) -> dugite_primitives::transaction::AuxiliaryData {
        dugite_primitives::transaction::AuxiliaryData {
            metadata: Default::default(),
            native_scripts: vec![],
            plutus_v1_scripts: vec![],
            plutus_v2_scripts: vec![],
            plutus_v3_scripts: vec![],
            plutus_v4_scripts: Vec::new(),
            raw_cbor,
        }
    }

    fn bad_witness(vkey: u8, sort_key: u8, tiebreak: u8, bootstrap: bool) -> VE {
        VE::InvalidWitnessKey {
            vkey: [vkey; 32],
            sort_key: [sort_key; 28],
            tiebreak: [tiebreak; 32],
            bootstrap,
        }
    }

    /// `validateVerifiedWits` reports `failed <> failedBootstrap`: the vkey witnesses by
    /// `Ord WitVKey` (key hash, then signature hash), then the bootstrap witnesses by
    /// `bootstrapWitKeyHash` — ONE failure, whatever order dugite found them in.
    /// (cardano-ledger 95b369053f, `Shelley/Rules/Utxow.hs:404-418`.)
    #[test]
    fn enrich_invalid_witnesses_is_one_failure_vkeys_then_bootstrap_each_sorted() {
        let tx = minimal_tx(dugite_primitives::transaction::TransactionBody::default());
        let errors = vec![
            bad_witness(0xb0, 0x01, 0, true),
            bad_witness(0xa2, 0x09, 0, false),
            bad_witness(0xa1, 0x02, 0, false),
            // same key hash as 0xa1: ordered by the signature hash
            bad_witness(0xa1, 0x02, 0, false),
        ];
        let mapped = enrich_validation_errors(errors, &tx, &EmptyUtxo, 10);
        assert_eq!(mapped.len(), 1, "one InvalidWitnessesUTXOW: {mapped:?}");
        let TxValidationError::InvalidWitnessesUTXOW { vkeys } = &mapped[0] else {
            panic!("expected InvalidWitnessesUTXOW, got {:?}", mapped[0]);
        };
        assert_eq!(
            vkeys,
            &vec![
                hex::encode([0xa1u8; 32]),
                hex::encode([0xa2u8; 32]),
                hex::encode([0xb0u8; 32])
            ],
            "vkey witnesses by key hash (a duplicate once), then bootstrap"
        );
    }

    /// One `MissingVKeyWitnessesUTXOW` over inputs, certificates, withdrawals and required
    /// signers together (`Set.difference needed provided`,
    /// `Shelley/Rules/Utxow.hs:431-434`); a required signer's 32-byte padded hash is cut to
    /// its 28 bytes.
    #[test]
    fn enrich_missing_vkey_witnesses_merges_every_source_of_need() {
        let tx = minimal_tx(dugite_primitives::transaction::TransactionBody::default());
        let errors = vec![
            VE::MissingInputWitness("22".repeat(28)),
            VE::MissingRequiredSigner(format!("{}{}", "11".repeat(28), "00".repeat(4))),
            VE::MissingCertificateWitness("22".repeat(28)),
            VE::MissingWithdrawalWitness("33".repeat(28)),
            VE::MissingGenesisDelegateWitness("44".repeat(28)),
        ];
        let mapped = enrich_validation_errors(errors, &tx, &EmptyUtxo, 10);
        assert_eq!(mapped.len(), 1, "{mapped:?}");
        let TxValidationError::MissingVKeyWitnessesUTXOW { key_hashes } = &mapped[0] else {
            panic!("expected MissingVKeyWitnessesUTXOW, got {:?}", mapped[0]);
        };
        let mut got = key_hashes.clone();
        got.sort();
        got.dedup();
        assert_eq!(got, ["11", "22", "33", "44"].map(|h| h.repeat(28)));
    }

    /// A Byron-root "unparseable" marker is not a 28-byte hash: the set would be a member
    /// short, so every member stays on its own typed arm instead.
    #[test]
    fn enrich_missing_vkey_witnesses_is_abandoned_when_a_member_is_unparseable() {
        let tx = minimal_tx(dugite_primitives::transaction::TransactionBody::default());
        let errors = vec![
            VE::MissingInputWitness("22".repeat(28)),
            VE::MissingInputWitness("unparseable-byron-address:00".to_string()),
        ];
        let mapped = enrich_validation_errors(errors, &tx, &EmptyUtxo, 10);
        assert_eq!(mapped.len(), 2);
        assert!(mapped
            .iter()
            .all(|m| matches!(m, TxValidationError::MissingInputWitness { .. })));
    }

    #[test]
    fn enrich_missing_script_witnesses_merges_inputs_certificates_and_withdrawals() {
        let tx = minimal_tx(dugite_primitives::transaction::TransactionBody::default());
        let errors = vec![
            VE::MissingScriptWitness("aa".repeat(28)),
            VE::MissingCertificateScriptWitness("bb".repeat(28)),
            VE::MissingWithdrawalScriptWitness("aa".repeat(28)),
        ];
        let mapped = enrich_validation_errors(errors, &tx, &EmptyUtxo, 10);
        assert_eq!(mapped.len(), 1, "{mapped:?}");
        let TxValidationError::MissingScriptWitnessesUTXOW { script_hashes } = &mapped[0] else {
            panic!("expected MissingScriptWitnessesUTXOW, got {:?}", mapped[0]);
        };
        assert_eq!(*script_hashes, ["aa", "bb"].map(|h| h.repeat(28)));
    }

    /// `getConwayScriptsNeeded` lists spending, withdrawing, certifying, minting, voting,
    /// proposing (`Conway/UTxO.hs:62-73`), and `hasExactSetOfRedeemers` keeps that order for
    /// `MissingRedeemers` (`Alonzo/Rules/Utxow.hs:258-274`). dugite raises minting BEFORE
    /// certifying and the spend half as its own error; the one frame must follow Haskell.
    #[test]
    fn enrich_missing_redeemers_puts_the_spend_first_and_certifying_before_minting() {
        use dugite_network::PlutusPurposeItem;
        use dugite_primitives::transaction::{Certificate, TransactionInput};

        let mut body = dugite_primitives::transaction::TransactionBody::default();
        body.certificates.push(Certificate::StakeRegistration(
            dugite_primitives::credentials::Credential::Script(
                dugite_primitives::hash::Hash28::from_bytes([0xc1; 28]),
            ),
        ));
        body.mint.insert(
            dugite_primitives::hash::Hash28::from_bytes([0xa7; 28]),
            Default::default(),
        );
        body.inputs.push(TransactionInput {
            transaction_id: Hash32::from_bytes([0x44; 32]),
            index: 1,
        });
        let tx = minimal_tx(body);
        let errors = vec![
            VE::MissingRedeemer {
                tag: "Mint".into(),
                index: 0,
                script_hash: "a7".repeat(28),
            },
            VE::MissingRedeemer {
                tag: "Cert".into(),
                index: 0,
                script_hash: "c1".repeat(28),
            },
            VE::MissingSpendRedeemer {
                index: 0,
                script_hash: "99".repeat(28),
                input: format!("{}#1", "44".repeat(32)),
            },
        ];
        let mapped = enrich_validation_errors(errors, &tx, &EmptyUtxo, 10);
        assert_eq!(mapped.len(), 1, "{mapped:?}");
        let TxValidationError::MissingRedeemersUTXOW { entries } = &mapped[0] else {
            panic!("expected MissingRedeemersUTXOW, got {:?}", mapped[0]);
        };
        let kinds: Vec<&str> = entries
            .iter()
            .map(|(p, _)| match p {
                PlutusPurposeItem::Spending { .. } => "spend",
                PlutusPurposeItem::Certifying(_) => "cert",
                PlutusPurposeItem::Minting { .. } => "mint",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["spend", "cert", "mint"]);
        assert!(
            matches!(&entries[0].0, PlutusPurposeItem::Spending { tx_in }
            if *tx_in == format!("{}#1", "44".repeat(32)))
        );
        assert_eq!(entries[0].1, "99".repeat(28));
    }

    /// An out-of-range redeemer is just an extra redeemer in Haskell: no separate
    /// predicate exists, so dugite's two checks about the SAME redeemer become ONE
    /// `ExtraRedeemers` list in `Map.keys` order (`Alonzo/Rules/Utxow.hs:251-274`).
    #[test]
    fn enrich_extra_redeemers_merges_out_of_range_and_extra_into_one_ordered_list() {
        let tx = minimal_tx(dugite_primitives::transaction::TransactionBody::default());
        let errors = vec![
            VE::ExtraRedeemer {
                tag: "Mint".into(),
                index: 0,
            },
            VE::RedeemerIndexOutOfRange {
                tag: "Spend".into(),
                index: 5,
                max: 1,
            },
            VE::ExtraRedeemer {
                tag: "Spend".into(),
                index: 5,
            },
            VE::ExtraRedeemer {
                tag: "Spend".into(),
                index: 2,
            },
        ];
        let mapped = enrich_validation_errors(errors, &tx, &EmptyUtxo, 10);
        assert_eq!(mapped.len(), 1, "{mapped:?}");
        let TxValidationError::ExtraRedeemersUTXOW { purposes } = &mapped[0] else {
            panic!("expected ExtraRedeemersUTXOW, got {:?}", mapped[0]);
        };
        // spending (0) by index, then minting (1)
        assert_eq!(purposes, &vec![(0u8, 2u32), (0, 5), (1, 0)]);
    }

    /// `validateMetadata` (`Shelley/Rules/Utxow.hs:438-451`): auxiliary data with no body
    /// hash is `MissingTxBodyMetadataHash (hashTxAuxData md)`; a body hash with no data is
    /// `MissingTxMetadata mdh`.
    #[test]
    fn enrich_metadata_failures_carry_their_hashes() {
        let body = dugite_primitives::transaction::TransactionBody {
            auxiliary_data_hash: Some(Hash32::from_bytes([0x77; 32])),
            ..Default::default()
        };
        let tx = minimal_tx(body);
        let mapped =
            enrich_validation_errors(vec![VE::AuxiliaryDataHashWithoutData], &tx, &EmptyUtxo, 10);
        assert!(matches!(
            &mapped[..],
            [TxValidationError::MissingTxMetadataUTXOW { hash }] if *hash == "77".repeat(32)
        ));

        let mut tx = minimal_tx(dugite_primitives::transaction::TransactionBody::default());
        tx.auxiliary_data = Some(aux_data(Some(vec![0xa0])));
        let mapped =
            enrich_validation_errors(vec![VE::AuxiliaryDataWithoutHash], &tx, &EmptyUtxo, 10);
        let want = dugite_primitives::hash::blake2b_256(&[0xa0]).to_hex();
        assert!(matches!(
            &mapped[..],
            [TxValidationError::MissingTxBodyMetadataHashUTXOW { hash }] if *hash == want
        ));

        // No kept bytes: never hash a re-encoding.
        let mut tx = minimal_tx(dugite_primitives::transaction::TransactionBody::default());
        tx.auxiliary_data = Some(aux_data(None));
        let mapped =
            enrich_validation_errors(vec![VE::AuxiliaryDataWithoutHash], &tx, &EmptyUtxo, 10);
        assert!(matches!(
            &mapped[..],
            [TxValidationError::AuxiliaryDataWithoutHash]
        ));
    }

    /// `validateWithdrawalsDelegated` raises ONE `ConwayWdrlNotDelegatedToDRep` over every
    /// key account; the ledger's padded 32-byte hash becomes the 28-byte key hash.
    #[test]
    fn enrich_wdrl_not_delegated_is_one_failure_of_28_byte_hashes() {
        let tx = minimal_tx(dugite_primitives::transaction::TransactionBody::default());
        let padded = |b: &str| format!("{}{}", b.repeat(28), "00".repeat(4));
        let mapped = enrich_validation_errors(
            vec![
                VE::WdrlNotDelegatedToDRep {
                    credential_hash: padded("11"),
                },
                VE::WdrlNotDelegatedToDRep {
                    credential_hash: padded("22"),
                },
            ],
            &tx,
            &EmptyUtxo,
            10,
        );
        assert!(matches!(
            &mapped[..],
            [TxValidationError::WdrlNotDelegatedToDRep { key_hashes }]
                if *key_hashes == vec!["11".repeat(28), "22".repeat(28)]
        ));
    }

    /// `Ord WitVKey` is (key hash, THEN signature hash): two failing witnesses that share a
    /// key hash are ordered by the signature-hash tie-break, whatever order they were found
    /// in (`Keys/WitVKey.hs:71-80`, cardano-ledger 95b369053f).
    #[test]
    fn enrich_invalid_witnesses_orders_equal_key_hashes_by_signature_hash() {
        let tx = minimal_tx(dugite_primitives::transaction::TransactionBody::default());
        for order in [
            [(0xa1u8, 0x09u8), (0xa2, 0x03)],
            [(0xa2, 0x03), (0xa1, 0x09)],
        ] {
            let errors: Vec<VE> = order
                .iter()
                .map(|(vkey, tie)| bad_witness(*vkey, 0x05, *tie, false))
                .collect();
            let mapped = enrich_validation_errors(errors, &tx, &EmptyUtxo, 10);
            let [TxValidationError::InvalidWitnessesUTXOW { vkeys }] = &mapped[..] else {
                panic!("one InvalidWitnessesUTXOW, got {mapped:?}");
            };
            // tie-break 0x03 sorts before 0x09
            assert_eq!(
                vkeys,
                &vec![hex::encode([0xa2u8; 32]), hex::encode([0xa1u8; 32])]
            );
        }
    }

    /// The script group is abandoned like the vkey group when a member does not parse as a
    /// 28-byte hash: each member keeps its own typed arm, none is dropped.
    #[test]
    fn enrich_missing_script_witnesses_is_abandoned_when_a_member_is_unparseable() {
        let tx = minimal_tx(dugite_primitives::transaction::TransactionBody::default());
        let mapped = enrich_validation_errors(
            vec![
                VE::MissingScriptWitness("aa".repeat(28)),
                VE::MissingCertificateScriptWitness("not-a-hash".to_string()),
            ],
            &tx,
            &EmptyUtxo,
            10,
        );
        assert_eq!(mapped.len(), 2, "{mapped:?}");
        assert!(mapped
            .iter()
            .all(|m| !matches!(m, TxValidationError::MissingScriptWitnessesUTXOW { .. })));
    }

    fn cc_vote_tx(creds: Vec<dugite_primitives::credentials::Credential>) -> Transaction {
        use dugite_primitives::transaction::{GovActionId, Vote, Voter, VotingProcedure};
        let mut body = dugite_primitives::transaction::TransactionBody::default();
        for c in creds {
            body.voting_procedures.insert(
                Voter::ConstitutionalCommittee(c),
                std::collections::BTreeMap::from([(
                    GovActionId {
                        transaction_id: Hash32::from_bytes([0x99; 32]),
                        action_index: 0,
                    },
                    VotingProcedure {
                        vote: Vote::Yes,
                        anchor: None,
                    },
                )]),
            );
        }
        minimal_tx(body)
    }

    fn mempool_text(tx: &Transaction) -> String {
        mempool_unelected_committee_voters(tx, Some(&std::collections::HashSet::new()), 10)
            .expect("the mempool refusal")
    }

    /// A SCRIPT hot credential shows as `ScriptHashObj (ScriptHash "..")`
    /// (the derived `Show`), a key credential as `KeyHashObj (KeyHash {unKeyHash = ".."})`.
    #[test]
    fn mempool_refusal_shows_a_script_credential_as_script_hash_obj() {
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::hash::Hash28;
        let tx = cc_vote_tx(vec![Credential::Script(Hash28::from_bytes([0xab; 28]))]);
        assert_eq!(
            mempool_text(&tx),
            format!(
                "Unelected committee members are not allowed to cast votes: \
                 [ScriptHashObj (ScriptHash \"{}\")]",
                "ab".repeat(28)
            )
        );
    }

    /// Several members are listed in `Set (Credential)` order: script credentials first, then key
    /// credentials, each ascending by hash, comma-separated with no space (`show` of a list).
    #[test]
    fn mempool_refusal_lists_entries_in_set_order() {
        use dugite_primitives::credentials::Credential;
        use dugite_primitives::hash::Hash28;
        let key = |b: u8| Credential::VerificationKey(Hash28::from_bytes([b; 28]));
        let script = |b: u8| Credential::Script(Hash28::from_bytes([b; 28]));
        let tx = cc_vote_tx(vec![key(0x30), script(0x50), key(0x10), script(0x20)]);
        let k = |b: u8| {
            format!(
                "KeyHashObj (KeyHash {{unKeyHash = \"{}\"}})",
                hex::encode([b; 28])
            )
        };
        let s = |b: u8| format!("ScriptHashObj (ScriptHash \"{}\")", hex::encode([b; 28]));
        assert_eq!(
            mempool_text(&tx),
            format!(
                "Unelected committee members are not allowed to cast votes: [{},{},{},{}]",
                s(0x20),
                s(0x50),
                k(0x10),
                k(0x30)
            )
        );
    }
}
