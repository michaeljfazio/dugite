//! CBOR encoding for `ApplyTxErr` — structured rejection reasons matching Haskell cardano-node.
//!
//! When a transaction is rejected via LocalTxSubmission, the Haskell node sends a structured
//! CBOR encoding of `ApplyTxErr` containing era-specific predicate failures. This module
//! encodes `TxValidationError` into the same wire format so that `cardano-cli` and other
//! standard Cardano tools can parse rejection reasons.
//!
//! ## Wire format
//!
//! The `ApplyTxErr` payload (inside `MsgRejectTx = [2, payload]`) is:
//! ```text
//! [[era_id, [failure_0, failure_1, ...]]]
//! ```
//!
//! Each failure is nested three levels deep for Conway UTxO errors:
//! ```text
//! ConwayLedgerPredFailure(tag=1) → ConwayUtxowPredFailure(tag=0) → ConwayUtxoPredFailure(tag=N)
//! ```
//!
//! ## References
//!
//! - `cardano-ledger/eras/conway/impl/src/Cardano/Ledger/Conway/Rules/Utxo.hs`
//! - `cardano-ledger/eras/conway/impl/src/Cardano/Ledger/Conway/Rules/Utxow.hs`
//! - `cardano-ledger/eras/conway/impl/src/Cardano/Ledger/Conway/Rules/Ledger.hs`

use minicbor::Encoder;

use crate::{PlutusPurposeItem, TxValidationError};

/// CBOR tag 258 — marks a CBOR array as a mathematical set (sorted, no duplicates).
/// Required by Conway-era encoding for sets of TxIn, KeyHash, ScriptHash, etc.
const CBOR_TAG_SET: u64 = 258;

/// Encode a `TxValidationError` into the `ApplyTxErr` CBOR payload.
///
/// The returned bytes represent the full `ApplyTxErr` structure:
/// `[[era_id, [failure_0, failure_1, ...]]]`
///
/// This is appended directly after the `[2, ...]` MsgRejectTx tag in the server.
pub fn encode_apply_tx_err(error: &TxValidationError, era_id: u16) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);

    // #1047: a wrong-era rejection is the `Left` branch of
    // `Either (MismatchEraInfo xs) (OneEraApplyTxErr xs)` and has a STRUCTURALLY
    // DIFFERENT top level — `array(2)` of two `encodeNS` values — so it cannot go
    // through the array(1) era-tagged path below. Handled first, before
    // `flatten_errors`, because it is not a ledger predicate failure at all and
    // must never be wrapped as one.
    if let TxValidationError::HardForkApplyTxErrWrongEra {
        tx_era_index,
        tx_era_name,
        ledger_era_index,
        ledger_era_name,
    } = error
    {
        enc.array(2).expect("infallible");
        // era1 = SingleEraInfo = the TRANSACTION's era (Haskell `mkEraMismatch`
        // binds `SingleEraInfo` to `otherEra`, and `encodeEitherMismatch` emits
        // era1 first).
        enc.array(2).expect("infallible");
        enc.u8(*tx_era_index).expect("infallible");
        enc.str(tx_era_name).expect("infallible");
        // era2 = LedgerEraInfo = the LEDGER's era.
        enc.array(2).expect("infallible");
        enc.u8(*ledger_era_index).expect("infallible");
        enc.str(ledger_era_name).expect("infallible");
        return buf;
    }

    // Collect all failures (flatten Multiple variant)
    let errors = flatten_errors(error);

    // Outer HFC wrapper: array(1) containing the era-tagged payload
    enc.array(1).expect("infallible");

    // Era-tagged payload: [era_id, [failure_0, failure_1, ...]]
    enc.array(2).expect("infallible");
    enc.u16(era_id).expect("infallible");

    // Array of ConwayLedgerPredFailure items
    // `[ConwayLedgerPredFailure]` is a plain list: definite up to 23 members, indefinite
    // above (`variableListLenEncoding`), like every other list of failures.
    let mut failures: Vec<Vec<u8>> = errors
        .iter()
        .map(|err| {
            let mut failure = Vec::new();
            encode_conway_ledger_pred_failure(&mut Encoder::new(&mut failure), err);
            failure
        })
        .collect();
    if era_id == CONWAY_ERA_ID {
        failures.sort_by_key(|failure| report_rank(failure, &CONWAY_CHECK_ORDER));
    } else if era_id >= DIJKSTRA_ERA_ID {
        let own = failures.iter().zip(&errors).map(|(conway, err)| {
            let mut own = Vec::new();
            if !encode_dijkstra_failure(&mut Encoder::new(&mut own), err) {
                own = into_dijkstra(conway).unwrap_or_else(|| {
                    let mut text = vec![0x82, 2]; // MempoolFailure
                    let mut enc = Encoder::new(&mut text);
                    enc.str(&err.to_string()).expect("infallible");
                    text
                });
            }
            own
        });
        failures = own.collect();
        failures.sort_by_key(|failure| report_rank(failure, &DIJKSTRA_CHECK_ORDER));
    }
    list_open(&mut enc, failures.len());
    for failure in &failures {
        enc.writer_mut().extend_from_slice(failure);
    }
    list_close(&mut enc, failures.len());

    buf
}

/// The hard-fork combinator's index of Conway.
const CONWAY_ERA_ID: u16 = 6;
/// That of Dijkstra.
const DIJKSTRA_ERA_ID: u16 = 7;

/// The order in which an era's rules check, as the tags of their failures.
struct CheckOrder {
    ledger: &'static [u8],
    utxow: &'static [u8],
    utxo: &'static [u8],
    /// Of Dijkstra's ENTITIES, LEDGER tag 2; empty in Conway, whose CERTS that is.
    entities: &'static [u8],
}

/// Conway's order.
///
/// LEDGER: its own checks, CERTS, GOV, UTXOW (`Conway/Rules/Ledger.hs` L384-462 of cardano-ledger
/// 12.0.1, the two withdrawal failures in `Shelley/Rules/Ledger.hs` L370-388). Our text fallback
/// has MEMPOOL's tag, 7, and goes last.
///
/// UTXOW: `babbageUtxowTransition` (`Babbage/Rules/Utxow.hs` L340-404).
///
/// UTXO: `babbageUtxoValidation` (`Babbage/Rules/Utxo.hs` L345-427) with the collateral group of
/// `validateTotalCollateral` (L223-243) in place, then UTXOS (0).
const CONWAY_CHECK_ORDER: CheckOrder = CheckOrder {
    ledger: &[5, 6, 4, 8, 9, 2, 3, 1, 7],
    utxow: &[
        4, 9, 3, 14, 11, 12, 15, 10, 1, 2, 5, 6, 7, 8, 16, 17, 13, 18,
    ],
    utxo: &[
        22, 2, 17, 4, // disjoint reference inputs, validity interval, forecast, no inputs
        5, 13, 15, 12, 20, 19, // the fee, then the collateral
        1, 6, // bad inputs, value not conserved
        9, 21, 11, 10, 7, 8, 16, // outputs, networks
        3, 14, 18, // tx size, execution units, too many collateral inputs
        0,
    ],
    entities: &[],
};

/// Dijkstra's order, in its own numbers (cardano-ledger 12.0.1 `Dijkstra/Rules/`: `Ledger.hs`
/// L412-482, `Utxow.hs` L262-336, `Utxo.hs` L359-444, `Entities.hs` L276-343).
const DIJKSTRA_CHECK_ORDER: CheckOrder = CheckOrder {
    ledger: &[6, 4, 5, 2, 3, 1],
    utxow: &[
        4, 9, 3, 14, 11, 12, 15, 10, 1, 2, 5, 6, 7, 8, 16, 17, 13, 18, 19, 20,
    ],
    utxo: &[
        21, 2, 16, 4, // disjoint reference inputs, validity interval, forecast, no inputs
        1, 5, 12, 14, 11, 19, 18, // bad inputs, the fee, the collateral
        6, 23, // value not conserved, and not without the sub-transactions
        20, 10, 9, 7, 15, // outputs, networks
        22, // a pointer in the collateral return
        3, 13, 17, // tx size, execution units, too many collateral inputs
        0,
    ],
    entities: &[
        1, 6, // addresses of another network: withdrawals, deposits
        8, 9, 10, 11, 12, 13, // the balance intervals
        3, 5, // withdrawals, against the accounts before the transaction
        2, 4, // and against those that its sub-transactions leave
        0, // CERTS
        7, // deposits to accounts that are not there after it
    ],
};

/// Where a failure stands in the list that cardano-node sends, from its encoding and the order in
/// which the era's rules check.
///
/// The small-steps of cardano-ledger 12.0.1 puts a new failure at the END of the list, a callee's
/// as well (`Control/State/Transition/Extended.hs` L722-738), so every rule of every era reports in
/// the order it checks, and UTXOW calls UTXO last. Up to 11.2 it put them in front, and the order
/// depended on how deep the rule was called.
///
/// Conway's MEMPOOL has one failure that LEDGER's may follow, of the votes of unelected committee
/// members, and tells it first (`Conway/Rules/Mempool.hs` L125-148). Failures with the same rank
/// keep the order they came in; that includes everything inside CERTS and inside GOV. Eras before
/// Conway are not ranked.
fn report_rank(failure: &[u8], order: &CheckOrder) -> (usize, usize, usize) {
    let is_dijkstra = !order.entities.is_empty();
    // MEMPOOL's text, and the LEDGER failure: in Dijkstra the two are one level deeper.
    let (text, ledger) = match failure {
        [0x82, 7, text @ ..] if !is_dijkstra => (text, failure),
        [0x82, 2, text @ ..] if is_dijkstra => (text, &[][..]),
        [0x82, 1, ledger @ ..] if is_dijkstra => (&[][..], ledger),
        _ if is_dijkstra => (&[][..], &[][..]),
        _ => (&[][..], failure),
    };
    let text = minicbor::Decoder::new(text).str();
    if text.is_ok_and(|text| text.starts_with(UNELECTED_VOTERS)) {
        return (0, 0, 0);
    }
    // Every level is `[tag, ..]`; only UTXOW, UTXO and ENTITIES are looked into.
    let mut dec = minicbor::Decoder::new(ledger);
    let mut tag = || {
        dec.array().ok()?;
        dec.u8().ok()
    };
    // From 1: 0 is before all.
    let position = |order: &[u8], tag: Option<u8>| {
        let known = order.iter().position(|t| Some(*t) == tag);
        known.unwrap_or(order.len()) + 1
    };
    let ledger = tag();
    let rank = position(order.ledger, ledger);
    match ledger {
        Some(1) => match tag() {
            Some(0) => (rank, order.utxow.len() + 2, position(order.utxo, tag())),
            utxow => (rank, position(order.utxow, utxow), 0),
        },
        Some(2) if is_dijkstra => (rank, position(order.entities, tag()), 0),
        _ => (rank, 0, 0),
    }
}

/// How the text of MEMPOOL's failure begins that is told beside those of LEDGER.
const UNELECTED_VOTERS: &str = "Unelected committee members";

/// Flatten a `TxValidationError` into a list of individual errors.
/// The `Multiple` variant is recursively expanded.
fn flatten_errors(error: &TxValidationError) -> Vec<&TxValidationError> {
    match error {
        TxValidationError::Multiple(errors) => errors.iter().flat_map(flatten_errors).collect(),
        other => vec![other],
    }
}

/// Encode a single `TxValidationError` as a `ConwayLedgerPredFailure`.
///
/// Most validation errors map to:
///   `ConwayLedgerPredFailure::ConwayUtxowFailure(tag=1)`
///     → `ConwayUtxowPredFailure::UtxoFailure(tag=0)`
///       → `ConwayUtxoPredFailure(tag=N, fields...)`
///
/// Witness-level errors skip the Utxo layer:
///   `ConwayLedgerPredFailure::ConwayUtxowFailure(tag=1)`
///     → `ConwayUtxowPredFailure(tag=N, fields...)`
///
/// Unmapped errors fall back to:
///   `ConwayLedgerPredFailure::ConwayMempoolFailure(tag=7, text)`
fn encode_conway_ledger_pred_failure(enc: &mut Encoder<&mut Vec<u8>>, err: &TxValidationError) {
    match err {
        // ── UTxO-level failures: Ledger(1) → Utxow(0) → Utxo(tag) ──

        // Tag 1: BadInputsUTxO — ONE failure carrying the SET of every missing input
        //
        // Haskell's bad-inputs check covers `spendInputs ∪ collInputs ∪ refInputs` and
        // reports a single `failureOnNonEmptySet` (Shelley `Rules/Utxo.hs:468-476`;
        // Babbage/Conway `validateBadInputsUTxO utxo allInputs`). The payload is a
        // `NonEmptySet TxIn`: `encodeSet` at PV >= 9 is tag 258 over a
        // `variableListLenEncoding` list (definite up to 23 members, indefinite
        // above), members in `Set TxIn` order = `(TxId bytes, index)`.
        TxValidationError::BadInputsUTxO { inputs } => {
            if let Some(set) = parse_tx_input_set(inputs) {
                encode_utxo_failure(enc, 1, |enc| encode_tx_in_set(enc, &set));
            } else {
                tracing::debug!(err = ?err, "LocalTxSubmission: partial encode fallback");
                encode_mempool_fallback(enc, "transaction validation failed");
            }
        }

        // Tag 1: a duplicated spend input at PV >= 9 (single-input set).
        TxValidationError::DuplicateInput { input } => {
            if let Some(set) = parse_tx_input_set(std::slice::from_ref(input)) {
                encode_utxo_failure(enc, 1, |enc| encode_tx_in_set(enc, &set));
            } else {
                tracing::debug!(err = ?err, "LocalTxSubmission: partial encode fallback");
                encode_mempool_fallback(enc, "transaction validation failed");
            }
        }

        // `Sum OutsideForecast 17 !> To a` (cardano-ledger 12.0.1 `Conway/Rules/Utxo.hs` L344).
        TxValidationError::OutsideForecast { slot } => encode_utxo_failure(enc, 17, |enc| {
            enc.u64(*slot).expect("infallible");
        }),

        // Tag 2: OutsideValidityIntervalUTxO — [validity_interval, current_slot]
        // (`Conway/Rules/Utxo.hs` L328; the interval is `array(2)` of two `StrictMaybe`s,
        // `Allegra/Scripts.hs` L155-159, cardano-ledger 8af7a3a915).
        TxValidationError::OutsideValidityInterval {
            invalid_before,
            invalid_hereafter,
            current_slot,
        } => {
            encode_utxo_failure(enc, 2, |enc| {
                enc.array(2).expect("infallible");
                for bound in [invalid_before, invalid_hereafter] {
                    // SNothing = array(0), SJust slot = array(1)[ slot ]
                    enc.array(bound.iter().len() as u64).expect("infallible");
                    if let Some(slot) = bound {
                        enc.u64(*slot).expect("infallible");
                    }
                }
                enc.u64(*current_slot).expect("infallible");
            });
        }

        // Tag 3: MaxTxSizeUTxO — [supplied (actual), expected (max)] (no swap)
        TxValidationError::TxTooLarge { maximum, actual } => {
            encode_utxo_failure(enc, 3, |enc| {
                enc.u64(*actual).expect("infallible");
                enc.u64(*maximum).expect("infallible");
            });
        }

        // Tag 4: InputSetEmptyUTxO — no fields
        TxValidationError::NoInputs => {
            encode_utxo_failure(enc, 4, |_enc| {});
        }

        // Tag 5: FeeTooSmallUTxO — [expected (min), supplied (actual)] (swapped)
        TxValidationError::FeeTooSmall { minimum, actual } => {
            encode_utxo_failure(enc, 5, |enc| {
                enc.u64(*minimum).expect("infallible");
                enc.u64(*actual).expect("infallible");
            });
        }

        // Tag 6: ValueNotConservedUTxO — `[consumed, produced]`, flattened, NOT swapped,
        // each the full `Value` (a bare coin when ADA-only, else `[coin, multiasset]`).
        //
        // `ValueNotConservedUTxO mm -> Sum .. 6 !> ToGroup mm` with
        // `mismatchSupplied = consumedValue`, `mismatchExpected = producedValue`
        // (cardano-ledger 95b369053f, `Conway/Rules/Utxo.hs:332`,
        // `Shelley/Rules/Utxo.hs:520-526`).
        TxValidationError::ValueNotConserved {
            consumed, produced, ..
        } => {
            encode_utxo_failure(enc, 6, |enc| {
                enc.writer_mut()
                    .extend_from_slice(&dugite_serialization::encode_wide_value(consumed));
                enc.writer_mut()
                    .extend_from_slice(&dugite_serialization::encode_wide_value(produced));
            });
        }

        // Tag 14: ExUnitsTooBigUTxO — `[expected (max), supplied (total)]`, each an
        // `ExUnits` = `array(2)[mem, steps]`.
        //
        // `ExUnitsTooBigUTxO mm -> Sum (ExUnitsTooBigUTxO . unswapMismatch) 14 !>
        // ToGroup (swapMismatch mm)` (cardano-ledger 95b369053f,
        // `Conway/Rules/Utxo.hs:340`), with `mismatchSupplied = totalExUnits` and
        // `mismatchExpected = maxTxExUnits` (`Alonzo/Rules/Utxo.hs:469-472`).
        TxValidationError::ExUnitsExceeded {
            total_mem,
            total_steps,
            max_mem,
            max_steps,
        } => {
            encode_utxo_failure(enc, 14, |enc| {
                enc.array(2).expect("infallible");
                enc.u64(*max_mem).expect("infallible");
                enc.u64(*max_steps).expect("infallible");
                enc.array(2).expect("infallible");
                enc.u64(*total_mem).expect("infallible");
                enc.u64(*total_steps).expect("infallible");
            });
        }

        // Tag 12: InsufficientCollateral — [balance (DeltaCoin), required (Coin)]
        //
        // `Sum InsufficientCollateral 12 !> To a !> To b` with `a :: DeltaCoin`
        // (the balance) first, `b :: Coin` (the requirement) second —
        // oracle-verified against `Cardano.Ledger.Babbage.Rules.Utxo` (#1050).
        // `DeltaCoin` is `newtype DeltaCoin = DeltaCoin Integer` with a
        // newtype-derived `EncCBOR`, i.e. a BARE signed CBOR integer — no
        // array/group wrapper, unlike `IncorrectTotalCollateralField` below
        // whose two fields happen to share the same (int, uint) shape but are
        // a DIFFERENT predicate (tag 20).
        TxValidationError::InsufficientCollateral { balance, required } => {
            match i64::try_from(*balance) {
                Ok(balance_i64) => {
                    encode_utxo_failure(enc, 12, |enc| {
                        enc.i64(balance_i64).expect("infallible");
                        enc.u64(*required).expect("infallible");
                    });
                }
                // Practically unreachable (collateral balances never approach
                // i64's range), but an out-of-range value must fall back
                // rather than silently truncate into a WRONG balance (#979
                // rule: an unverified/lossy typed arm can be worse than the
                // generic one).
                Err(_) => partial_fallback(enc, err),
            }
        }

        // Tag 15: CollateralContainsNonADA — the FULL `Value` (Coin +
        // multi-asset) Haskell's `validateCollateralContainsNonADA` reports.
        // `Sum CollateralContainsNonADA 15 !> To a` with `a :: Value era` —
        // oracle-verified (#1050). Re-encoded with
        // `dugite_serialization::encode_value`, the SAME encoder transaction
        // outputs use, so the two paths stay byte-identical by construction.
        TxValidationError::CollateralHasTokens { value } => {
            encode_utxo_failure(enc, 15, |enc| {
                let raw = dugite_serialization::encode_value(value);
                enc.writer_mut().extend_from_slice(&raw);
            });
        }

        // Tag 20: IncorrectTotalCollateralField — `[balance (DeltaCoin), declared (Coin)]`.
        //
        // `IncorrectTotalCollateralField bal tc` (`Babbage/Rules/Utxo.hs:315`,
        // cardano-ledger 95b369053f): the FIRST field is the collateral balance itself,
        // not its difference from the declared amount. `DeltaCoin` is a signed integer.
        TxValidationError::CollateralMismatch { declared, computed } => {
            match i64::try_from(*computed) {
                Ok(balance) => encode_utxo_failure(enc, 20, |enc| {
                    enc.i64(balance).expect("infallible");
                    enc.u64(*declared).expect("infallible");
                }),
                Err(_) => partial_fallback(enc, err),
            }
        }

        // Tag 16: WrongNetworkInTxBody — [expected, supplied] (flattened, swapped).
        //
        // cardano-ledger 95b369053fd3 `Conway/Rules/Utxo.hs` L342:
        //   `WrongNetworkInTxBody mm -> Sum (WrongNetworkInTxBody . unswapMismatch) 16
        //      !> ToGroup (swapMismatch mm)`
        // `Network` encodes as its word8 (0 = Testnet, 1 = Mainnet).
        TxValidationError::WrongNetworkInTxBody { expected, supplied } => {
            encode_utxo_failure(enc, 16, |enc| {
                enc.u8(*expected).expect("infallible");
                enc.u8(*supplied).expect("infallible");
            });
        }

        // Tag 18: TooManyCollateralInputs — [max_allowed, actual_count] (swapped)
        TxValidationError::TooManyCollateralInputs { max, actual } => {
            encode_utxo_failure(enc, 18, |enc| {
                enc.u64(*max).expect("infallible");
                enc.u64(*actual).expect("infallible");
            });
        }

        // Tag 19: NoCollateralInputs — no fields
        // (A collateral input absent from the UTxO is NOT this predicate on its
        // own: it is `BadInputsUTxO`, tag 1, encoded above; Haskell's
        // `null utxoCollateral` is over the inputs that RESOLVE, so a transaction
        // whose every collateral input is missing reports both.)
        // Conway/Rules/Utxo.hs `NoCollateralInputs -> Sum NoCollateralInputs 19`.
        TxValidationError::NoCollateralInputs => {
            encode_utxo_failure(enc, 19, |_enc| {});
        }

        // Conway phase-2 V3 TxInfo translation failure:
        //   Ledger(1) → Utxow(0) → Utxo(0) → Utxos(1) → CollectErrors
        //     [ BadTranslation(3) → ConwayContextError tag 15 (NonEmpty TxIn) ]
        //
        // Introduced by Haskell cardano-ledger PR #5011 at PV >= 11.
        // See `eras/conway/impl/src/Cardano/Ledger/Conway/TxInfo.hs`:
        //   `ReferenceInputsNotDisjointFromInputs common ->`
        //   `  encode $ Sum ReferenceInputsNotDisjointFromInputs 15 !> To common`
        TxValidationError::ReferenceInputsNotDisjointFromInputs { inputs } => {
            let parsed: Vec<([u8; 32], u32)> =
                inputs.iter().filter_map(|s| parse_tx_input(s)).collect();
            if parsed.len() != inputs.len() || parsed.is_empty() {
                partial_fallback(enc, err);
            } else {
                encode_utxo_failure(enc, 0, |enc| {
                    // ConwayUtxosPredFailure: [1, CollectErrors-payload]
                    enc.array(2).expect("infallible");
                    enc.u8(1).expect("infallible");
                    // NonEmpty (CollectError era) → CBOR list of CollectError
                    enc.array(1).expect("infallible");
                    // CollectError::BadTranslation = [3, ContextError]
                    enc.array(2).expect("infallible");
                    enc.u8(3).expect("infallible");
                    // ConwayContextError::ReferenceInputsNotDisjointFromInputs
                    //   = [15, NonEmpty TxIn]
                    enc.array(2).expect("infallible");
                    enc.u8(15).expect("infallible");
                    // `NonEmpty TxIn`: a list of [hash, ix], indefinite above 23.
                    list_open(enc, parsed.len());
                    for (hash, ix) in &parsed {
                        enc.array(2).expect("infallible");
                        enc.bytes(hash).expect("infallible");
                        enc.u32(*ix).expect("infallible");
                    }
                    list_close(enc, parsed.len());
                });
            }
        }

        // PlutusV1 TxInfo translation refused a Byron-address output:
        //   Ledger(1) -> Utxow(0) -> Utxo(0) -> UtxosFailure(0) -> CollectErrors(1)
        //     [ BadTranslation(3) -> ConwayContextError.BabbageContextError(8)
        //         -> ByronTxOutInContext(0) -> TxOutSource ]
        // Tags, each from `Sum C n` at cardano-ledger-conway-1.24.0.1:
        //   Conway/Rules/Utxo.hs:326 `UtxosFailure a -> Sum .. 0`
        //   Conway/Rules/Utxos.hs:120 `CollectErrors cs -> Sum .. 1`
        //   Alonzo/Plutus/Context.hs:416 `BadTranslation x -> Sum .. 3`
        //   Conway/TxInfo.hs:254-255 `BabbageContextError e -> Sum .. 8`
        //   Babbage/TxInfo.hs:299-300 `ByronTxOutInContext s -> Sum .. 0`
        //   core Plutus/TxInfo.hs:101-102 `TxOutFromInput txIn -> Sum .. 0`,
        //                                 `TxOutFromOutput txIx -> Sum .. 1`
        // The `NonEmpty (CollectError era)` is a list; translation stops at the
        // first failing script, so it carries exactly one element.
        TxValidationError::ByronTxOutInContext { source } => {
            encode_utxo_failure(enc, 0, |enc| {
                enc.array(2).expect("infallible");
                enc.u8(1).expect("infallible"); // CollectErrors
                enc.array(1).expect("infallible");
                enc.array(2).expect("infallible");
                enc.u8(3).expect("infallible"); // BadTranslation
                enc.array(2).expect("infallible");
                enc.u8(8).expect("infallible"); // ConwayContextError.BabbageContextError
                enc.array(2).expect("infallible");
                enc.u8(0).expect("infallible"); // ByronTxOutInContext
                match source {
                    crate::ContextTxOutSource::FromInput { tx_id, index } => {
                        enc.array(2).expect("infallible");
                        enc.u8(0).expect("infallible"); // TxOutFromInput
                        enc.array(2).expect("infallible");
                        enc.bytes(tx_id).expect("infallible");
                        enc.u32(*index).expect("infallible");
                    }
                    crate::ContextTxOutSource::FromOutput { index } => {
                        enc.array(2).expect("infallible");
                        enc.u8(1).expect("infallible"); // TxOutFromOutput
                        enc.u32(*index).expect("infallible");
                    }
                }
            });
        }

        // `CollectErrors [BadTranslation ctx]`, for the context errors that are not
        // Byron / not-disjoint (which have their own arms above):
        //   Ledger(1) -> Utxow(0) -> Utxo(0) -> UtxosFailure(0) -> CollectErrors(1)
        //     [ BadTranslation(3) -> ConwayContextError ]
        // `Conway/TxInfo.hs:252-269` (cardano-ledger 95b369053f):
        //   BabbageContextError e (8) wraps `Babbage/TxInfo.hs:294-316`
        //     (InlineDatumsNotSupported 4, AlonzoContextError 8 -> TimeTranslationPastHorizon 7,
        //      the Alonzo constructors being flattened under tag 8 of Babbage's own sum),
        //   CurrentTreasuryFieldNotSupported 11, VotingProceduresFieldNotSupported 12,
        //   ProposalProceduresFieldNotSupported 13, TreasuryDonationFieldNotSupported 14.
        TxValidationError::BadTranslation { error } => {
            let mut own = Vec::new();
            if !encode_conway_context_error(&mut Encoder::new(&mut own), error) {
                return partial_fallback(enc, err);
            }
            encode_utxo_failure(enc, 0, |enc| {
                enc.array(2).expect("infallible");
                enc.u8(1).expect("infallible"); // CollectErrors
                enc.array(1).expect("infallible");
                enc.array(2).expect("infallible");
                enc.u8(3).expect("infallible"); // BadTranslation
                enc.writer_mut().extend_from_slice(&own);
            });
        }

        // ── Conway UTXOS: ValidationTagMismatch (#1053) ──
        //
        // Ledger(1) → Utxow(0) → Utxo(0=UtxosFailure) → Utxos(0=ValidationTagMismatch)
        //
        // Before these two arms existed, EVERY phase-2 script failure — the whole
        // class, for spend/mint/cert/vote/propose — degraded to the generic
        // `ConwayMempoolFailure "transaction validation failed"`, so a client could
        // not tell a script failure from any other rejection. Verdict parity was
        // never affected; only the reason was (#1053, the #979 class).
        TxValidationError::Phase2ScriptsFailedUnexpectedly { messages } => {
            if messages.is_empty() {
                // `FailedUnexpectedly` carries a Haskell `NonEmpty`; an empty
                // list is undecodable, so a truthful generic beats a broken
                // typed frame.
                partial_fallback(enc, err);
            } else {
                encode_validation_tag_mismatch(enc, true, Some(messages));
            }
        }

        // The mirror case: the tx declared `is_valid = false` and every script
        // PASSED (#522's DoS class) → `ValidationTagMismatch Phase2Invalid
        // PassedUnexpectedly`.
        //
        // `phase2_admission_error` only ever raises this polarity — the opposite
        // one becomes `ScriptFailed` and so reaches the arm above — but both are
        // encoded here so the shape cannot silently go wrong if that changes.
        TxValidationError::IsValidTagMismatch {
            declared,
            evaluated,
        } => {
            if *evaluated {
                encode_validation_tag_mismatch(enc, *declared, None);
            } else {
                let synthesized = [String::from(
                    "phase-2 script evaluation failed while the transaction declared is_valid = true",
                )];
                encode_validation_tag_mismatch(enc, *declared, Some(&synthesized));
            }
        }

        // Tag 22: BabbageNonDisjointRefInputs — `NonEmpty TxIn`.
        //
        // #1051: this MUST be a bare list, NOT a `Set` — `Sum
        // BabbageNonDisjointRefInputs 22 !> To x` with `x :: NonEmpty TxIn`,
        // and `EncCBOR (NonEmpty a) = encCBOR . toList` never emits CBOR tag
        // 258 (that tag belongs exclusively to `Set`'s `encodeWithSetTag`).
        // The previous `enc.tag(CBOR_TAG_SET)` here produced a frame
        // cardano-cli's decoder rejects outright (`DeserialiseFailure
        // "expected list len or indef"`), oracle-verified against
        // `Cardano.Ledger.Conway.Rules.Utxo`.
        TxValidationError::ReferenceInputOverlapsInput { input } => {
            if let Some((tx_hash, tx_ix)) = parse_tx_input(input) {
                encode_utxo_failure(enc, 22, |enc| {
                    // NonEmpty TxIn: a bare `variableListLenEncoding` list —
                    // dugite raises one input per occurrence today, so this
                    // is always a 1-element list, but `list_open`/`list_close`
                    // are used (rather than a literal `array(1)`) so the
                    // shape stays correct if a future caller aggregates more
                    // than one overlapping input into a single failure.
                    list_open(enc, 1);
                    enc.array(2).expect("infallible");
                    enc.bytes(&tx_hash).expect("infallible");
                    enc.u32(tx_ix).expect("infallible");
                    list_close(enc, 1);
                });
            } else {
                {
                    tracing::debug!(err = ?err, "LocalTxSubmission: partial encode fallback");
                    encode_mempool_fallback(enc, "transaction validation failed");
                }
            }
        }

        // ── Witness-level failures: Ledger(1) → Utxow(tag) ──

        // Utxow tag 1: InvalidWitnessesUTXOW — [vkey_bytes...]
        TxValidationError::InvalidWitnessSignature { vkey } => {
            if let Some(vkey_bytes) = parse_hex_bytes(vkey) {
                encode_utxow_failure(enc, 1, |enc| {
                    enc.array(1).expect("infallible");
                    enc.bytes(&vkey_bytes).expect("infallible");
                });
            } else {
                {
                    tracing::debug!(err = ?err, "LocalTxSubmission: partial encode fallback");
                    encode_mempool_fallback(enc, "transaction validation failed");
                }
            }
        }

        // Utxow tag 2: MissingVKeyWitnessesUTXOW — tag(258) set of keyhash bytes(28)
        TxValidationError::MissingInputWitness { credential }
        | TxValidationError::MissingCertificateWitness { credential }
        | TxValidationError::MissingWithdrawalWitness { credential } => {
            if let Some(keyhash) = parse_hex_bytes(credential) {
                encode_utxow_failure(enc, 2, |enc| {
                    enc.tag(minicbor::data::Tag::new(CBOR_TAG_SET))
                        .expect("infallible");
                    enc.array(1).expect("infallible");
                    enc.bytes(&keyhash).expect("infallible");
                });
            } else {
                {
                    tracing::debug!(err = ?err, "LocalTxSubmission: partial encode fallback");
                    encode_mempool_fallback(enc, "transaction validation failed");
                }
            }
        }

        // Utxow tag 3: MissingScriptWitnessesUTXOW — tag(258) set of script hashes
        TxValidationError::MissingScriptWitness { credential }
        | TxValidationError::MissingCertificateScriptWitness { credential }
        | TxValidationError::MissingWithdrawalScriptWitness { credential } => {
            if let Some(script_hash) = parse_hex_bytes(credential) {
                encode_utxow_failure(enc, 3, |enc| {
                    enc.tag(minicbor::data::Tag::new(CBOR_TAG_SET))
                        .expect("infallible");
                    enc.array(1).expect("infallible");
                    enc.bytes(&script_hash).expect("infallible");
                });
            } else {
                {
                    tracing::debug!(err = ?err, "LocalTxSubmission: partial encode fallback");
                    encode_mempool_fallback(enc, "transaction validation failed");
                }
            }
        }

        // Utxow tag 5: MissingTxBodyMetadataHash
        TxValidationError::AuxiliaryDataWithoutHash => {
            // We don't have the expected hash, but the tag structure is [5, hash_bytes].
            // Fall back to mempool since we lack the actual metadata hash.
            encode_mempool_fallback(
                enc,
                "AuxiliaryDataWithoutHash: auxiliary data present but no hash in tx body",
            );
        }

        // Utxow tag 6: MissingTxMetadata
        TxValidationError::AuxiliaryDataHashWithoutData => {
            // We don't have the declared hash. Fall back to mempool.
            encode_mempool_fallback(
                enc,
                "AuxiliaryDataHashWithoutData: metadata hash declared but no auxiliary data",
            );
        }

        // Utxow tag 13: PPViewHashesDontMatch — the PV<=10 form (#1058).
        //
        //   PPViewHashesDontMatch mm -> Sum … 13 !> ToGroup mm
        //
        // `ToGroup` FLATTENS the Mismatch into the constructor array, so the two
        // StrictMaybe values sit directly in it. The PV>=11 form is a different
        // constructor with a different tag AND a third field — see
        // `ScriptIntegrityHashMismatchUTXOW` above. `convert_validation_error_at_pv`
        // chooses between them.
        TxValidationError::ScriptDataHashMismatch { expected, actual } => {
            encode_utxow_failure(enc, 13, |enc| {
                // supplied (declared in the tx body), then expected (recomputed).
                encode_strict_maybe_bytes(enc, actual.as_deref());
                encode_strict_maybe_bytes(enc, expected.as_deref());
            });
        }

        // Utxow tag 18: ScriptIntegrityHashMismatch — the PV>=11 form (#1058).
        //
        //   ScriptIntegrityHashMismatch x y -> Sum … 18 !> To x !> To y
        //
        // `To x` puts the `Mismatch` in a NON-group position, so it uses its own
        // `EncCBOR` and is a self-contained array(2) — the opposite of tag 13's
        // `ToGroup mm`, which flattens the same Mismatch into the constructor
        // array. Getting that distinction backwards is #1050's
        // ProposalDepositIncorrect trap (a nested Mismatch where a flattened one
        // was wanted produced `DeserialiseFailure … "expected word"`).
        //
        // `y :: StrictMaybe ByteString` is the script-integrity PREIMAGE.
        TxValidationError::ScriptIntegrityHashMismatchUTXOW {
            supplied,
            expected,
            expected_bytes,
        } => {
            encode_utxow_failure(enc, 18, |enc| {
                // x: the Mismatch as a self-contained array(2).
                enc.array(2).expect("infallible");
                encode_strict_maybe_bytes(enc, supplied.as_deref());
                encode_strict_maybe_bytes(enc, expected.as_deref());
                // y: StrictMaybe ByteString.
                match expected_bytes {
                    Some(bytes) => enc.array(1).and_then(|enc| enc.bytes(&bytes.0)),
                    None => enc.array(0),
                }
                .expect("infallible");
            });
        }

        // ── Ledger-level failures ──

        // Ledger tag 5: ConwayTreasuryValueMismatch (swapped: [expected, supplied])
        // Note: This variant currently maps to ScriptFailed in serve.rs, so it won't
        // reach here. But if TxValidationError is extended, this handles it.

        // Ledger tag 8: ConwayWithdrawalsMissingAccounts(Withdrawals)
        // Wire shape: array(2)[8, { reward_account_bytes => coin, ... }]
        // `Withdrawals` is a newtype around `Map AccountAddress Coin`, which `EncCBOR`
        // encodes with `encodeMap`: definite up to 23 entries, indefinite above
        // (`Sum ConwayWithdrawalsMissingAccounts 8 !> To w`, `Conway/Rules/Ledger.hs:254`,
        // cardano-ledger 95b369053f). A key that is not hex is never shipped as text bytes:
        // the failure falls back to the generic one instead.
        TxValidationError::WithdrawalsMissingAccounts { missing } => {
            let parsed: Option<Vec<(Vec<u8>, u64)>> = sorted_by_account(missing, |(a, _)| a)
                .into_iter()
                .map(|(a, coin)| parse_hex_bytes(a).map(|b| (b, *coin)))
                .collect();
            match parsed {
                Some(entries) if !entries.is_empty() => {
                    enc.array(2).expect("infallible");
                    enc.u8(8).expect("infallible");
                    map_open(enc, entries.len());
                    for (bytes, coin) in &entries {
                        enc.bytes(bytes).expect("infallible");
                        enc.u64(*coin).expect("infallible");
                    }
                    map_close(enc, entries.len());
                }
                _ => partial_fallback(enc, err),
            }
        }

        // Ledger tag 9: ConwayIncompleteWithdrawals(NonEmptyMap AccountAddress (Mismatch RelEQ Coin))
        // Wire shape: array(2)[9, { account_bytes => [supplied, expected], ... }], the same
        // `encodeMap` threshold as tag 8. A `Mismatch` is `array(2)[supplied, expected]`.
        TxValidationError::IncompleteWithdrawals { mismatches } => {
            let parsed: Option<Vec<(Vec<u8>, u64, u64)>> =
                sorted_by_account(mismatches, |(a, _, _)| a)
                    .into_iter()
                    .map(|(a, s, e)| parse_hex_bytes(a).map(|b| (b, *s, *e)))
                    .collect();
            match parsed {
                Some(entries) if !entries.is_empty() => {
                    enc.array(2).expect("infallible");
                    enc.u8(9).expect("infallible");
                    map_open(enc, entries.len());
                    for (bytes, supplied, expected) in &entries {
                        enc.bytes(bytes).expect("infallible");
                        enc.array(2).expect("infallible");
                        enc.u64(*supplied).expect("infallible");
                        enc.u64(*expected).expect("infallible");
                    }
                    map_close(enc, entries.len());
                }
                _ => partial_fallback(enc, err),
            }
        }

        // ── Conway GOV predicate failures: Ledger(3) → ConwayGovPredFailure ──

        // Ledger tag 3 (ConwayGovFailure): array(2)[3, ConwayGovPredFailure]
        //
        // ConwayGovPredFailure inner tags (distinct from Ledger tags 1-9):
        //   0  = GovActionsDoNotExist          [govActionId, ...]
        //   5  = DisallowedVoters               [(voter, govActionId), ...]
        //   8  = InvalidPrevGovActionId         proposalProcedure (single value,
        //        NOT wrapped in an array — see the encoder arm below)
        //   9  = VotingOnExpiredGovAction        [(voter, govActionId), ...]
        //   14 = VotersDoNotExist               [voter, ...]
        //   16 = ProposalReturnAccountDoesNotExist  return_addr_bytes
        //   18 = UnelectedCommitteeVoters        [credential, ...]
        //
        // GovActionId CBOR:   array(2)[txhash_bytes_32, action_index_uint]
        // Voter CBOR:         array(2)[disc, hash28_bytes]
        //   disc 0=CC key, 1=CC script, 2=DRep key, 3=DRep script, 4=SPO
        // Credential CBOR:    array(2)[disc, hash28_bytes]
        //   disc 0=key, 1=script

        // Tag 0: GovActionsDoNotExist
        TxValidationError::GovActionsDoNotExist { action_ids } => {
            let parsed: Vec<([u8; 32], u32)> = action_ids
                .iter()
                .filter_map(|s| parse_tx_input(s))
                .collect();
            if parsed.len() != action_ids.len() || parsed.is_empty() {
                partial_fallback(enc, err);
            } else {
                encode_gov_failure(enc, 0, |enc| {
                    // `NonEmpty GovActionId`: a list in the order given (duplicates kept),
                    // indefinite above 23 members.
                    list_open(enc, parsed.len());
                    for (hash, idx) in &parsed {
                        enc.array(2).expect("infallible");
                        enc.bytes(hash).expect("infallible");
                        enc.u32(*idx).expect("infallible");
                    }
                    list_close(enc, parsed.len());
                });
            }
        }

        // Tag 5: DisallowedVoters
        TxValidationError::DisallowedVoters { violations } => {
            encode_votes_gov(enc, err, 5, violations);
        }

        // Tag 9: VotingOnExpiredGovAction
        TxValidationError::VotingOnExpiredGovAction { expired_votes } => {
            encode_votes_gov(enc, err, 9, expired_votes);
        }

        // Tag 14: VotersDoNotExist
        TxValidationError::VotersDoNotExist { voters } => {
            encode_credentials_gov(enc, err, 14, voters, voter_rank);
        }

        // Tag 16: ProposalReturnAccountDoesNotExist
        // Wire shape: array(2)[16, return_addr_bytes]
        // bad_addrs typically has exactly one entry (one bad return address per proposal).
        TxValidationError::ProposalReturnAccountDoesNotExist { bad_addrs } => {
            if let Some(first_hex) = bad_addrs.first() {
                let addr_bytes =
                    parse_hex_bytes(first_hex).unwrap_or_else(|| first_hex.as_bytes().to_vec());
                encode_gov_failure(enc, 16, |enc| {
                    enc.bytes(&addr_bytes).expect("infallible");
                });
            } else {
                encode_mempool_fallback(
                    enc,
                    "ProposalReturnAccountDoesNotExist: no return address",
                );
            }
        }

        // Tag 18: UnelectedCommitteeVoters
        TxValidationError::UnelectedCommitteeVoters { hot_credentials } => {
            encode_credentials_gov(enc, err, 18, hot_credentials, credential_rank);
        }

        // Tag 8: InvalidPrevGovActionId — [8, <the whole ProposalProcedure>]
        //
        // Haskell (`Cardano.Ledger.Conway.Rules.Gov`):
        //   InvalidPrevGovActionId (ProposalProcedure era)
        // encoded via the `Sum` pattern as a ONE-field constructor: the
        // entire `ProposalProcedure` value is the single payload item, not
        // just its lineage fields. `proposal` was plumbed through from
        // `dugite-ledger::validation::ValidationError` (dugite issue #915)
        // specifically so this frame can be byte-exact instead of the
        // generic `ConwayMempoolFailure` fallback below. Re-encoded with
        // `dugite_serialization::encode_proposal_procedure` — the SAME
        // function used to build `ProposalProcedure`s into transaction
        // bodies for signing, so both paths stay byte-identical.
        //
        // Reference: `eras/conway/impl/src/Cardano/Ledger/Conway/Governance/Procedures.hs`
        // (`EncCBOR ProposalProcedure`) and
        // `eras/conway/impl/src/Cardano/Ledger/Conway/Rules/Gov.hs`
        // (`ConwayGovPredFailure` tag 8).
        // GOV tag 4: ProposalDepositIncorrect (Mismatch 'RelEQ Coin)
        //
        // Wire shape: array(2)[3, array(3)[4, declared, expected]] — the
        // Mismatch is FLATTENED into the constructor, not nested.
        //
        // This is the opposite of how Mismatch appears inside Ledger tag 9
        // IncompleteWithdrawals, where it is a map VALUE and therefore must be
        // a self-contained array(2). In a constructor-field position Haskell
        // encodes it as a GROUP (encodeListLen (1 + groupsize) <> tag <>
        // encCBORGroup), so the two Coins sit directly in the constructor's
        // array.
        //
        // Verified empirically against cardano-cli 11.0.0.0: the nested form
        // produced `DecoderFailure ... DeserialiseFailure 10 "expected word"`
        // — the client could not decode the rejection at all, which is worse
        // than the generic reason it replaced.
        TxValidationError::ProposalDepositIncorrect { declared, expected } => {
            enc.array(2).expect("infallible");
            enc.u8(3).expect("infallible"); // Ledger tag 3: ConwayGovFailure
            enc.array(3).expect("infallible");
            enc.u8(4).expect("infallible"); // GOV tag 4
            enc.u64(*declared).expect("infallible");
            enc.u64(*expected).expect("infallible");
        }

        // GOV tag 1: MalformedProposal (GovAction era) — the whole action is
        // the single payload item, exactly like tag 8's ProposalProcedure.
        // Re-encoded with `dugite_serialization::encode_gov_action`, the SAME
        // encoder used to build governance actions into transaction bodies for
        // signing, so the two paths stay byte-identical by construction.
        //
        // Reference: `Conway/Rules/Gov.hs` (`ConwayGovPredFailure` tag 1).
        TxValidationError::MalformedProposalGOV { action } => {
            let raw = dugite_serialization::encode_gov_action(action);
            encode_gov_failure(enc, 1, |enc| {
                let writer = enc.writer_mut();
                writer.extend_from_slice(&raw);
            });
        }

        TxValidationError::InvalidPrevGovActionId { proposal, .. } => {
            let raw = dugite_serialization::encode_proposal_procedure(proposal);
            encode_gov_failure(enc, 8, |enc| {
                let writer = enc.writer_mut();
                writer.extend_from_slice(&raw);
            });
        }

        // Tag 12: DisallowedProposalDuringBootstrap — [12, <the whole
        // ProposalProcedure>].
        //
        // Haskell (`Cardano.Ledger.Conway.Rules.Gov`):
        //   DisallowedProposalDuringBootstrap (ProposalProcedure era)
        // — the identical one-field `Sum` shape as tag 8, so it re-uses the same
        // `encode_proposal_procedure` (the function that also builds proposals
        // into tx bodies for signing, keeping the two byte-identical).
        //
        // Fires only at PV9, where `checkBootstrapProposal` restricts proposal
        // submission to ParameterChange / HardForkInitiation / InfoAction.
        // Landing the typed arm together with the predicate deliberately: #979
        // and #1050 are both cases where a correct ledger rejection shipped with
        // no encoder arm and degraded to a generic `ConwayMempoolFailure`, and
        // #1053 is still open for the whole phase-2 class. A new predicate
        // should not add to that list (#1026).
        TxValidationError::DisallowedProposalDuringBootstrap { proposal, .. } => {
            let raw = dugite_serialization::encode_proposal_procedure(proposal);
            encode_gov_failure(enc, 12, |enc| {
                let writer = enc.writer_mut();
                writer.extend_from_slice(&raw);
            });
        }

        // Decode-level rejection: the tx failed `decode_transaction` before
        // Phase-1 ever ran (e.g. a Conway duplicate input hard-fails the
        // strict-set decoder, mirroring Haskell `decodeSetEnforceNoDuplicates`).
        // Haskell fails these at the codec layer with a DeserialiseFailure and
        // drops the connection; dugite deliberately answers a structured
        // MsgRejectTx instead. Carry the decoder's reason (#925): the rejected
        // bytes are the client's own submission, so unlike the C8 fallback
        // below there are no ledger internals to leak.
        TxValidationError::DecodeFailed { reason } => {
            encode_mempool_fallback(enc, &format!("transaction decode failed: {reason}"));
        }

        // ══ #979: typed CERT / DELEG failures ═══════════════════════════
        //
        // Ledger 2 -> CERTS 1 -> CERT 1 -> DELEG tag. DELEG tags are 1-BASED.
        TxValidationError::StakeKeyRegisteredDELEG { credential } => {
            match parse_typed_credential(credential) {
                Some((disc, h)) => encode_deleg_failure(enc, 2, |e| encode_credential(e, disc, &h)),
                None => partial_fallback(enc, err),
            }
        }
        TxValidationError::StakeKeyNotRegisteredDELEG { credential } => {
            match parse_typed_credential(credential) {
                Some((disc, h)) => encode_deleg_failure(enc, 3, |e| encode_credential(e, disc, &h)),
                None => partial_fallback(enc, err),
            }
        }
        TxValidationError::StakeKeyHasNonZeroAccountBalanceDELEG { balance } => {
            // The payload is the Coin, not the credential.
            encode_deleg_failure(enc, 4, |e| {
                e.u64(*balance).expect("infallible");
            });
        }
        TxValidationError::DelegateeDRepNotRegisteredDELEG { credential } => {
            match parse_typed_credential(credential) {
                Some((disc, h)) => encode_deleg_failure(enc, 5, |e| encode_credential(e, disc, &h)),
                None => partial_fallback(enc, err),
            }
        }
        TxValidationError::DelegateeStakePoolNotRegisteredDELEG { pool_id } => {
            // `KeyHash StakePool` — a bare bstr(28), no Credential wrapper.
            match parse_hex_28(pool_id) {
                Some(h) => encode_deleg_failure(enc, 6, |e| {
                    e.bytes(&h).expect("infallible");
                }),
                None => partial_fallback(enc, err),
            }
        }
        // PV<=10: one constructor, one field, no Mismatch at all.
        TxValidationError::IncorrectDepositDELEG { supplied } => {
            encode_deleg_failure(enc, 1, |e| {
                e.u64(*supplied).expect("infallible");
            });
        }
        // `To mm` — the Mismatch is NESTED as array(2)[supplied, expected].
        TxValidationError::DepositIncorrectDELEG { supplied, expected } => {
            encode_deleg_failure(enc, 7, |e| {
                e.array(2).expect("infallible");
                e.u64(*supplied).expect("infallible");
                e.u64(*expected).expect("infallible");
            });
        }
        TxValidationError::RefundIncorrectDELEG { supplied, expected } => {
            encode_deleg_failure(enc, 8, |e| {
                e.array(2).expect("infallible");
                e.u64(*supplied).expect("infallible");
                e.u64(*expected).expect("infallible");
            });
        }

        // ══ #979: typed GOVCERT failures (0-based, unlike DELEG) ════════
        TxValidationError::ConwayDRepAlreadyRegistered { credential } => {
            match parse_typed_credential(credential) {
                Some((disc, h)) => {
                    encode_govcert_failure(enc, 0, |e| encode_credential(e, disc, &h))
                }
                None => partial_fallback(enc, err),
            }
        }
        // `ConwayDRepNotRegistered cred -> Sum ConwayDRepNotRegistered 1 !> To cred`
        // (cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5,
        // Conway/Rules/GovCert.hs L132). Raised for `UnRegDRep` and `UpdateDRep`
        // of a DRep that is not registered. The payload is the typed credential,
        // as for tag 0.
        TxValidationError::DRepNotRegistered { credential_hash } => {
            match parse_typed_credential(credential_hash) {
                Some((disc, h)) => {
                    encode_govcert_failure(enc, 1, |e| encode_credential(e, disc, &h))
                }
                None => partial_fallback(enc, err),
            }
        }
        // `ToGroup mm` — the Mismatch is FLATTENED into the constructor's own
        // fields. Contrast DELEG 7/8 above, which nest the same type.
        TxValidationError::ConwayDRepIncorrectDeposit { supplied, expected } => {
            encode_govcert_failure(enc, 2, |e| {
                e.u64(*supplied).expect("infallible");
                e.u64(*expected).expect("infallible");
            });
        }
        TxValidationError::ConwayCommitteeHasPreviouslyResigned { credential } => {
            match parse_typed_credential(credential) {
                Some((disc, h)) => {
                    encode_govcert_failure(enc, 3, |e| encode_credential(e, disc, &h))
                }
                None => partial_fallback(enc, err),
            }
        }
        TxValidationError::ConwayDRepIncorrectRefund { supplied, expected } => {
            encode_govcert_failure(enc, 4, |e| {
                e.u64(*supplied).expect("infallible");
                e.u64(*expected).expect("infallible");
            });
        }
        TxValidationError::ConwayCommitteeIsUnknown { credential } => {
            match parse_typed_credential(credential) {
                Some((disc, h)) => {
                    encode_govcert_failure(enc, 5, |e| encode_credential(e, disc, &h))
                }
                None => partial_fallback(enc, err),
            }
        }

        // ══ #979: typed POOL failures (hand-rolled arities) ═════════════
        TxValidationError::StakePoolNotRegisteredOnKeyPOOL { pool_id } => {
            match parse_hex_28(pool_id) {
                Some(h) => encode_pool_failure(enc, |e| {
                    e.array(2).expect("infallible");
                    e.u8(0).expect("infallible");
                    e.bytes(&h).expect("infallible");
                }),
                None => partial_fallback(enc, err),
            }
        }
        TxValidationError::StakePoolCostTooLowPOOL { supplied, expected } => {
            encode_pool_failure(enc, |e| {
                e.array(3).expect("infallible");
                e.u8(3).expect("infallible");
                e.u64(*supplied).expect("infallible");
                e.u64(*expected).expect("infallible");
            });
        }
        TxValidationError::WrongNetworkPOOL {
            expected,
            supplied,
            pool_id,
        } => match parse_hex_28(pool_id) {
            // NB: expected BEFORE supplied — the reverse of every other
            // Mismatch on this wire.
            Some(h) => encode_pool_failure(enc, |e| {
                e.array(4).expect("infallible");
                e.u8(4).expect("infallible");
                e.u8(*expected).expect("infallible");
                e.u8(*supplied).expect("infallible");
                e.bytes(&h).expect("infallible");
            }),
            None => partial_fallback(enc, err),
        },
        TxValidationError::PoolMedataHashTooBigPOOL { pool_id, size } => {
            match parse_hex_28(pool_id) {
                Some(h) => encode_pool_failure(enc, |e| {
                    e.array(3).expect("infallible");
                    e.u8(5).expect("infallible");
                    e.bytes(&h).expect("infallible");
                    e.u64(*size).expect("infallible");
                }),
                None => partial_fallback(enc, err),
            }
        }
        TxValidationError::VrfKeyHashAlreadyRegisteredPOOL {
            pool_id,
            vrf_key_hash,
        } => match (parse_hex_28(pool_id), hex::decode(vrf_key_hash)) {
            // Pool id FIRST, then the VRF hash.
            (Some(p), Ok(v)) if v.len() == 32 => encode_pool_failure(enc, |e| {
                e.array(3).expect("infallible");
                e.u8(6).expect("infallible");
                e.bytes(&p).expect("infallible");
                e.bytes(&v).expect("infallible");
            }),
            _ => partial_fallback(enc, err),
        },
        TxValidationError::BlsKeyInvalidProofOfPossessionPOOL { pool_id, bls_key } => {
            encode_bls_key_failure(enc, err, 7, pool_id, bls_key)
        }
        TxValidationError::BlsKeyAlreadyRegisteredPOOL { pool_id, bls_key } => {
            encode_bls_key_failure(enc, err, 8, pool_id, bls_key)
        }
        TxValidationError::StakePoolRetirementWrongEpochPOOL {
            gt_expected,
            lt_supplied,
            lt_expected,
        } => {
            // THREE fields, not four: the first Mismatch's `supplied` is
            // discarded by the encoder (`Mismatch _ gtExpected`).
            encode_pool_failure(enc, |e| {
                e.array(4).expect("infallible");
                e.u8(1).expect("infallible");
                e.u64(*gt_expected).expect("infallible");
                e.u64(*lt_supplied).expect("infallible");
                e.u64(*lt_expected).expect("infallible");
            });
        }

        // ══ #979: typed UTXOW failures ══════════════════════════════════
        TxValidationError::InvalidMetadataUTXOW => {
            // No payload upstream: `Sum InvalidMetadata 8` with nothing after.
            encode_utxow_failure(enc, 8, |_| {});
        }
        TxValidationError::NativeScriptFailed { script_hashes } => {
            // `ScriptWitnessNotValidatingUTXOW` — `Sum ... 4 !> To xs`
            // (`eras/conway/impl/src/Cardano/Ledger/Conway/Rules/Utxow.hs:231`).
            encode_script_hash_set_utxow(enc, err, 4, script_hashes);
        }
        TxValidationError::ExtraneousScriptWitnessesUTXOW { script_hashes } => {
            encode_script_hash_set_utxow(enc, err, 9, script_hashes);
        }
        TxValidationError::UnspendableUTxONoDatumHashUTXOW { inputs } => {
            let parsed: Vec<([u8; 32], u32)> =
                inputs.iter().filter_map(|s| parse_tx_input(s)).collect();
            if parsed.len() != inputs.len() {
                partial_fallback(enc, err);
            } else {
                encode_utxow_failure(enc, 14, |e| {
                    set_open(e, parsed.len());
                    for (hash, ix) in &parsed {
                        e.array(2).expect("infallible");
                        e.bytes(hash).expect("infallible");
                        e.u32(*ix).expect("infallible");
                    }
                    set_close(e, parsed.len());
                });
            }
        }
        TxValidationError::ExtraRedeemersUTXOW { purposes } => {
            // `[PlutusPurpose AsIx]` — a plain list, not a set.
            encode_utxow_failure(enc, 15, |e| {
                list_open(e, purposes.len());
                for (tag, ix) in purposes {
                    e.array(2).expect("infallible");
                    e.u8(*tag).expect("infallible");
                    e.u32(*ix).expect("infallible");
                }
                list_close(e, purposes.len());
            });
        }
        TxValidationError::MalformedScriptWitnessesUTXOW { script_hashes } => {
            encode_script_hash_set_utxow(enc, err, 16, script_hashes);
        }
        TxValidationError::MalformedReferenceScriptsUTXOW { script_hashes } => {
            encode_script_hash_set_utxow(enc, err, 17, script_hashes);
        }

        // ══ #1025: further typed UTXOW/UTXO failures ═══════════════════
        // UTXOW tag 10: MissingRedeemers (NonEmpty (PlutusPurpose AsItem era, ScriptHash))
        //
        // Each element is a 2-tuple, so `array(2)[purpose, script_hash]`, and
        // the purpose is itself `array(2)[tag, item]` (EncCBORGroup with
        // `listLen _ = 2`). `AsItem` encodes the ITEM ONLY — it is a newtype
        // over the item with a newtype-derived EncCBOR, and the index is a
        // phantom parameter. Contrast tag 15 ExtraRedeemers above, which is
        // `AsIx` and therefore writes the index.
        //
        // Every item encoder is the SAME one that builds these values into
        // transaction bodies for signing, so the two paths cannot drift.
        TxValidationError::MissingRedeemersUTXOW { entries } => {
            let parsed: Vec<([u8; 28], &PlutusPurposeItem)> = entries
                .iter()
                .filter_map(|(purpose, sh)| parse_hex_28(sh).map(|h| (h, purpose)))
                .collect();
            // A `Withdrawing` account is a 29-byte reward account, not a hash;
            // validate it separately so a malformed one falls back rather than
            // being silently dropped from the list.
            let accounts_ok = entries.iter().all(|(p, _)| match p {
                PlutusPurposeItem::Spending { tx_in } => parse_tx_input(tx_in).is_some(),
                PlutusPurposeItem::Withdrawing { account } => {
                    hex::decode(account).map(|b| b.len() == 29).unwrap_or(false)
                }
                PlutusPurposeItem::Minting { policy_id } => parse_hex_28(policy_id).is_some(),
                _ => true,
            });
            if parsed.len() != entries.len() || parsed.is_empty() || !accounts_ok {
                partial_fallback(enc, err);
            } else {
                encode_utxow_failure(enc, 10, |e| {
                    list_open(e, parsed.len());
                    for (script_hash, purpose) in &parsed {
                        e.array(2).expect("infallible");
                        // PlutusPurpose AsItem = array(2)[tag, item]
                        e.array(2).expect("infallible");
                        match purpose {
                            PlutusPurposeItem::Spending { tx_in } => {
                                e.u8(0).expect("infallible");
                                let (txid, ix) = parse_tx_input(tx_in).expect("validated above");
                                e.array(2).expect("infallible");
                                e.bytes(&txid).expect("infallible");
                                e.u32(ix).expect("infallible");
                            }
                            PlutusPurposeItem::Minting { policy_id } => {
                                e.u8(1).expect("infallible");
                                let h = parse_hex_28(policy_id).expect("validated above");
                                e.bytes(&h).expect("infallible");
                            }
                            PlutusPurposeItem::Certifying(cert) => {
                                e.u8(2).expect("infallible");
                                let raw = dugite_serialization::encode_certificate(cert);
                                e.writer_mut().extend_from_slice(&raw);
                            }
                            PlutusPurposeItem::Withdrawing { account } => {
                                e.u8(3).expect("infallible");
                                let raw = hex::decode(account).expect("validated above");
                                e.bytes(&raw).expect("infallible");
                            }
                            PlutusPurposeItem::Voting(voter) => {
                                e.u8(4).expect("infallible");
                                let raw = dugite_serialization::encode_voter(voter);
                                e.writer_mut().extend_from_slice(&raw);
                            }
                            PlutusPurposeItem::Proposing(proposal) => {
                                e.u8(5).expect("infallible");
                                let raw = dugite_serialization::encode_proposal_procedure(proposal);
                                e.writer_mut().extend_from_slice(&raw);
                            }
                        }
                        e.bytes(script_hash).expect("infallible");
                    }
                    list_close(e, parsed.len());
                });
            }
        }
        TxValidationError::MissingRequiredDatumsUTXOW { missing, provided } => {
            encode_datum_hash_sets_utxow(enc, err, 11, missing, provided);
        }
        TxValidationError::NotAllowedSupplementalDatumsUTXOW { extra, allowed } => {
            encode_datum_hash_sets_utxow(enc, err, 12, extra, allowed);
        }
        TxValidationError::OutputBootAddrAttrsTooBigUTXO { outputs_raw_cbor } => {
            let parsed: Vec<Vec<u8>> = outputs_raw_cbor
                .iter()
                .filter_map(|h| hex::decode(h).ok())
                .collect();
            if parsed.len() != outputs_raw_cbor.len() || parsed.is_empty() {
                partial_fallback(enc, err);
            } else {
                // `NonEmpty (TxOut era)` — a plain LIST, not a set.
                encode_utxo_failure(enc, 10, |e| {
                    list_open(e, parsed.len());
                    for raw in &parsed {
                        e.writer_mut().extend_from_slice(raw);
                    }
                    list_close(e, parsed.len());
                });
            }
        }
        TxValidationError::ScriptsNotPaidUTxOUTXO { inputs_outputs } => {
            let parsed: Vec<([u8; 32], u32, Vec<u8>)> = inputs_outputs
                .iter()
                .filter_map(|(input, out_hex)| {
                    let (hash, ix) = parse_tx_input(input)?;
                    let out = hex::decode(out_hex).ok()?;
                    Some((hash, ix, out))
                })
                .collect();
            if parsed.len() != inputs_outputs.len() || parsed.is_empty() {
                partial_fallback(enc, err);
            } else {
                // `NonEmptyMap TxIn (TxOut era)` — a MAP, not array pairs.
                encode_utxo_failure(enc, 13, |e| {
                    map_open(e, parsed.len());
                    for (hash, ix, out) in &parsed {
                        e.array(2).expect("infallible");
                        e.bytes(hash).expect("infallible");
                        e.u32(*ix).expect("infallible");
                        e.writer_mut().extend_from_slice(out);
                    }
                    map_close(e, parsed.len());
                });
            }
        }
        // Tag 11: OutputTooBigUTxO (NonEmpty (Int, Int, TxOut era)) —
        //   `OutputTooBigUTxO outs -> Sum (OutputTooBigUTxO @era) 11 !> To outs`
        //   (Conway/Rules/Utxo.hs:337). Each element is a 3-tuple, so
        //   array(3)[actualSize, maxValSize, txOut]; the `NonEmpty` is a LIST.
        TxValidationError::OutputTooBigUTxO { outputs } => {
            let parsed: Vec<(u64, u64, Vec<u8>)> = outputs
                .iter()
                .filter_map(|(actual, max, out_hex)| {
                    hex::decode(out_hex).ok().map(|raw| (*actual, *max, raw))
                })
                .collect();
            if parsed.len() != outputs.len() || parsed.is_empty() {
                partial_fallback(enc, err);
            } else {
                encode_utxo_failure(enc, 11, |e| {
                    list_open(e, parsed.len());
                    for (actual, max, raw) in &parsed {
                        e.array(3).expect("infallible");
                        e.u64(*actual).expect("infallible");
                        e.u64(*max).expect("infallible");
                        e.writer_mut().extend_from_slice(raw);
                    }
                    list_close(e, parsed.len());
                });
            }
        }
        TxValidationError::BabbageOutputTooSmallUTxO { outputs } => {
            let parsed: Vec<(Vec<u8>, u64)> = outputs
                .iter()
                .filter_map(|(out_hex, min)| hex::decode(out_hex).ok().map(|raw| (raw, *min)))
                .collect();
            if parsed.len() != outputs.len() || parsed.is_empty() {
                partial_fallback(enc, err);
            } else {
                // `NonEmpty (TxOut era, Coin)` — a LIST of array(2) pairs,
                // NOT a set and NOT a map (the same TxOut could repeat).
                encode_utxo_failure(enc, 21, |e| {
                    list_open(e, parsed.len());
                    for (raw, min) in &parsed {
                        e.array(2).expect("infallible");
                        e.writer_mut().extend_from_slice(raw);
                        e.u64(*min).expect("infallible");
                    }
                    list_close(e, parsed.len());
                });
            }
        }

        // ══ #979: further typed GOV failures ════════════════════════════
        TxValidationError::ProposalProcedureNetworkIdMismatch { account, network } => {
            match hex::decode(account) {
                Ok(bytes) if !bytes.is_empty() => encode_gov_failure(enc, 2, |e| {
                    e.bytes(&bytes).expect("infallible");
                    e.u8(*network).expect("infallible");
                }),
                _ => partial_fallback(enc, err),
            }
        }
        TxValidationError::TreasuryWithdrawalsNetworkIdMismatch { accounts, network } => {
            let parsed: Vec<Vec<u8>> = sorted_by_account(accounts, |a| a)
                .into_iter()
                .filter_map(|a| hex::decode(a).ok())
                .collect();
            if parsed.len() != accounts.len() || parsed.is_empty() {
                partial_fallback(enc, err);
            } else {
                encode_gov_failure(enc, 3, |e| {
                    set_open(e, parsed.len());
                    for a in &parsed {
                        e.bytes(a).expect("infallible");
                    }
                    set_close(e, parsed.len());
                    e.u8(*network).expect("infallible");
                });
            }
        }
        TxValidationError::ConflictingCommitteeUpdate { credentials } => {
            let mut parsed: Vec<(u8, [u8; 28])> = credentials
                .iter()
                .filter_map(|c| parse_typed_credential(c))
                .collect();
            let all_parsed = parsed.len() == credentials.len();
            // `Set (Credential ColdCommitteeRole)`: ledger order.
            parsed.sort_by_key(|a| (credential_rank(a.0), a.1));
            if !all_parsed || parsed.is_empty() {
                partial_fallback(enc, err);
            } else {
                encode_gov_failure(enc, 6, |e| {
                    set_open(e, parsed.len());
                    for (disc, h) in &parsed {
                        encode_credential(e, *disc, h);
                    }
                    set_close(e, parsed.len());
                });
            }
        }
        TxValidationError::ExpirationEpochTooSmall { members } => {
            let mut parsed: Vec<((u8, [u8; 28]), u64)> = members
                .iter()
                .filter_map(|(c, ep)| parse_typed_credential(c).map(|p| (p, *ep)))
                .collect();
            // `Map (Credential ColdCommitteeRole) EpochNo`: ledger order.
            parsed.sort_by(|a, b| {
                (credential_rank((a.0).0), (a.0).1).cmp(&(credential_rank((b.0).0), (b.0).1))
            });
            if parsed.len() != members.len() || parsed.is_empty() {
                partial_fallback(enc, err);
            } else {
                // `NonEmptyMap` derives its EncCBOR newtype-wise from `Map`:
                // encodeMap, same 23-element threshold, no set tag.
                encode_gov_failure(enc, 7, |e| {
                    map_open(e, parsed.len());
                    for ((disc, h), ep) in &parsed {
                        encode_credential(e, *disc, h);
                        e.u64(*ep).expect("infallible");
                    }
                    map_close(e, parsed.len());
                });
            }
        }
        TxValidationError::DisallowedVotesDuringBootstrap { violations } => {
            encode_votes_gov(enc, err, 13, violations);
        }
        TxValidationError::TreasuryWithdrawalReturnAccountsDoNotExist { accounts } => {
            // Built from `Map.keys` of the proposal's withdrawals: ledger order.
            let parsed: Vec<Vec<u8>> = sorted_by_account(accounts, |a| a)
                .into_iter()
                .filter_map(|a| hex::decode(a).ok())
                .collect();
            if parsed.len() != accounts.len() || parsed.is_empty() {
                partial_fallback(enc, err);
            } else {
                // `NonEmpty AccountAddress` — a plain LIST, not a set.
                encode_gov_failure(enc, 17, |e| {
                    list_open(e, parsed.len());
                    for a in &parsed {
                        e.bytes(a).expect("infallible");
                    }
                    list_close(e, parsed.len());
                });
            }
        }
        TxValidationError::InvalidGuardrailsScriptHash { got, expected } => {
            // Two `StrictMaybe ScriptHash`. `encodeStrictMaybe` writes
            // `array(0)` for SNothing and `array(1)[x]` for SJust.
            let g = got.as_ref().map(|h| parse_hex_28(h));
            let x = expected.as_ref().map(|h| parse_hex_28(h));
            if matches!(g, Some(None)) || matches!(x, Some(None)) {
                partial_fallback(enc, err);
            } else {
                encode_gov_failure(enc, 11, |e| {
                    for v in [g.flatten(), x.flatten()] {
                        match v {
                            Some(h) => {
                                e.array(1).expect("infallible");
                                e.bytes(&h).expect("infallible");
                            }
                            None => {
                                e.array(0).expect("infallible");
                            }
                        }
                    }
                });
            }
        }
        TxValidationError::ZeroTreasuryWithdrawalsGOV {
            withdrawals,
            policy_hash,
        } => {
            let parsed: Vec<(Vec<u8>, u64)> = sorted_by_account(withdrawals, |(a, _)| a)
                .into_iter()
                .filter_map(|(a, c)| hex::decode(a).ok().map(|b| (b, *c)))
                .collect();
            let policy = policy_hash.as_ref().map(|h| parse_hex_28(h));
            if parsed.len() != withdrawals.len() || matches!(policy, Some(None)) {
                partial_fallback(enc, err);
            } else {
                // GovAction::TreasuryWithdrawals = array(3)[2, {account: coin}, opt_policy_hash]
                encode_gov_failure(enc, 15, |e| {
                    e.array(3).expect("infallible");
                    e.u32(2).expect("infallible");
                    map_open(e, parsed.len());
                    for (account, coin) in &parsed {
                        e.bytes(account).expect("infallible");
                        e.u64(*coin).expect("infallible");
                    }
                    map_close(e, parsed.len());
                    match policy.flatten() {
                        Some(h) => {
                            e.bytes(&h).expect("infallible");
                        }
                        None => {
                            e.null().expect("infallible");
                        }
                    }
                });
            }
        }

        TxValidationError::ConflictingMetadataHashUTXOW { supplied, expected } => {
            match (hex::decode(supplied), hex::decode(expected)) {
                (Ok(a), Ok(b)) if a.len() == 32 && b.len() == 32 => {
                    // ToGroup: the Mismatch's two fields are spliced directly
                    // into the constructor, so arity is 3 not 2.
                    encode_utxow_failure(enc, 7, |e| {
                        e.bytes(&a).expect("infallible");
                        e.bytes(&b).expect("infallible");
                    });
                }
                _ => partial_fallback(enc, err),
            }
        }
        TxValidationError::WrongNetworkInOutput {
            expected,
            addresses,
        } => {
            let parsed: Vec<Vec<u8>> = addresses
                .iter()
                .filter_map(|a| hex::decode(a).ok())
                .collect();
            if parsed.len() != addresses.len() || parsed.is_empty() {
                partial_fallback(enc, err);
            } else {
                encode_utxo_failure(enc, 7, |e| {
                    e.u8(*expected).expect("infallible");
                    set_open(e, parsed.len());
                    for a in &parsed {
                        e.bytes(a).expect("infallible");
                    }
                    set_close(e, parsed.len());
                });
            }
        }
        TxValidationError::WrongNetworkWithdrawal { expected, accounts } => {
            let parsed: Vec<Vec<u8>> = sorted_by_account(accounts, |a| a)
                .into_iter()
                .filter_map(|a| hex::decode(a).ok())
                .collect();
            if parsed.len() != accounts.len() || parsed.is_empty() {
                partial_fallback(enc, err);
            } else {
                encode_utxo_failure(enc, 8, |e| {
                    e.u8(*expected).expect("infallible");
                    set_open(e, parsed.len());
                    for a in &parsed {
                        e.bytes(a).expect("infallible");
                    }
                    set_close(e, parsed.len());
                });
            }
        }

        // Ledger tag 6: ConwayTxRefScriptsSizeTooBig — `[6, supplied (total), expected (max)]`,
        // flattened, not swapped (`Sum ConwayTxRefScriptsSizeTooBig 6 !> ToGroup mm`,
        // `Conway/Rules/Ledger.hs:252`; `mismatchSupplied = totalRefScriptSize`,
        // `mismatchExpected = maxRefScriptSizePerTx`, `:473-480`; cardano-ledger 95b369053f).
        TxValidationError::ConwayTxRefScriptsSizeTooBig { maximum, actual } => {
            enc.array(3).expect("infallible");
            enc.u8(6).expect("infallible");
            enc.u64(*actual).expect("infallible");
            enc.u64(*maximum).expect("infallible");
        }

        // GOV tag 10: ProposalCantFollow — `[10, prevGovPurposeId, supplied, expected]`.
        //
        // `ProposalCantFollow prevgaid mm -> Sum ProposalCantFollow 10 !> To prevgaid !>
        // ToGroup mm` (`Conway/Rules/Gov.hs:281-282`), `mismatchSupplied = newProtVer`,
        // `mismatchExpected = prevProtVer` (`:494-498`). A `StrictMaybe` is `[]` or `[x]`; a
        // `GovPurposeId` is a `GovActionId` = `[txid, ix]`; a `ProtVer` is `[major, minor]`.
        TxValidationError::ProposalCantFollowGOV {
            prev_action_id,
            supplied,
            expected,
        } => {
            let prev = match prev_action_id {
                None => Some(None),
                Some(s) => parse_tx_input(s).map(Some),
            };
            match prev {
                None => partial_fallback(enc, err),
                Some(prev) => encode_gov_failure(enc, 10, |enc| {
                    match &prev {
                        None => {
                            enc.array(0).expect("infallible");
                        }
                        Some((hash, ix)) => {
                            enc.array(1).expect("infallible");
                            enc.array(2).expect("infallible");
                            enc.bytes(hash).expect("infallible");
                            enc.u32(*ix).expect("infallible");
                        }
                    }
                    for (major, minor) in [supplied, expected] {
                        enc.array(2).expect("infallible");
                        enc.u64(*major).expect("infallible");
                        enc.u64(*minor).expect("infallible");
                    }
                }),
            }
        }

        // ══ #979: Ledger-level ══════════════════════════════════════════
        TxValidationError::WdrlNotDelegatedToDRep { key_hashes } => {
            // `NonEmpty (KeyHash Staking)` — bare bstr(28), NOT a Credential.
            let parsed: Vec<[u8; 28]> = key_hashes.iter().filter_map(|h| parse_hex_28(h)).collect();
            if parsed.len() != key_hashes.len() || parsed.is_empty() {
                partial_fallback(enc, err);
            } else {
                enc.array(2).expect("infallible");
                enc.u8(4).expect("infallible");
                list_open(enc, parsed.len());
                for h in &parsed {
                    enc.bytes(h).expect("infallible");
                }
                list_close(enc, parsed.len());
            }
        }
        TxValidationError::TreasuryValueMismatch { supplied, expected } => {
            // FLATTENED and SWAPPED: `ToGroup (swapMismatch mm)`, which upstream
            // annotates "The serialisation order is in reverse".
            enc.array(3).expect("infallible");
            enc.u8(5).expect("infallible");
            enc.u64(*expected).expect("infallible");
            enc.u64(*supplied).expect("infallible");
        }

        // UTXOW tag 1: InvalidWitnessesUTXOW (NonEmpty (VKey Witness))
        //
        // `Sum InvalidWitnessesUTXOW 1 !> To xs`
        // (`Conway/Rules/Utxow.hs:239`, cardano-ledger 95b369053f). `NonEmpty` is
        // `encCBOR . toList`, a `variableListLenEncoding` list (NOT a set), and a
        // `VKey` is its 32 raw bytes. ONE failure carries every failing key
        // (`Shelley/Rules/Utxow.hs:404`, `failureOnNonEmpty (failed <> failedBootstrap)`).
        TxValidationError::InvalidWitnessesUTXOW { vkeys } => {
            let parsed: Vec<[u8; 32]> = vkeys.iter().filter_map(|k| parse_hex_32(k)).collect();
            if parsed.len() != vkeys.len() || parsed.is_empty() {
                partial_fallback(enc, err);
            } else {
                encode_utxow_failure(enc, 1, |e| {
                    list_open(e, parsed.len());
                    for k in &parsed {
                        e.bytes(k).expect("infallible");
                    }
                    list_close(e, parsed.len());
                });
            }
        }

        // UTXOW tag 2: MissingVKeyWitnessesUTXOW (NonEmptySet (KeyHash Witness))
        // UTXOW tag 3: MissingScriptWitnessesUTXOW (NonEmptySet ScriptHash)
        //
        // `Sum MissingVKeyWitnessesUTXOW 2 !> To xs` /
        // `Sum MissingScriptWitnessesUTXOW 3 !> To xs`
        // (`Conway/Rules/Utxow.hs:240-241`). A `NonEmptySet` is `encodeSet`:
        // tag 258 over a variable-length list, members ascending. Haskell raises ONE
        // failure over `Set.difference needed provided`
        // (`Shelley/Rules/Utxow.hs:434`, `failureOnNonEmptySet`).
        TxValidationError::MissingVKeyWitnessesUTXOW { key_hashes } => {
            encode_sorted_hash28_set_utxow(enc, err, 2, key_hashes);
        }
        TxValidationError::MissingScriptWitnessesUTXOW { script_hashes } => {
            encode_sorted_hash28_set_utxow(enc, err, 3, script_hashes);
        }

        // UTXOW tags 5 and 6: MissingTxBodyMetadataHash / MissingTxMetadata
        // (`TxAuxDataHash`, a 32-byte hash): `Sum .. 5 !> To xs` / `Sum .. 6 !> To xs`
        // (`Conway/Rules/Utxow.hs:243-244`).
        TxValidationError::MissingTxBodyMetadataHashUTXOW { hash }
        | TxValidationError::MissingTxMetadataUTXOW { hash } => {
            let tag = if matches!(
                err,
                TxValidationError::MissingTxBodyMetadataHashUTXOW { .. }
            ) {
                5
            } else {
                6
            };
            match parse_hex_32(hash) {
                Some(h) => encode_utxow_failure(enc, tag, |e| {
                    e.bytes(&h).expect("infallible");
                }),
                None => partial_fallback(enc, err),
            }
        }

        // Ledger tag 7: ConwayMempoolFailure Text — a mempool-only refusal whose text is
        // Haskell's own (`Conway/Rules/Mempool.hs`), sent as is.
        TxValidationError::ConwayMempoolFailure { text } => {
            encode_mempool_fallback(enc, text);
        }
        TxValidationError::AllInputsAreSpent => {
            encode_mempool_fallback(enc, crate::ALL_INPUTS_SPENT_TEXT);
        }
        // Dijkstra's alone: see `encode_dijkstra_only`.
        TxValidationError::DijkstraEntities { .. }
        | TxValidationError::DijkstraGuards { .. }
        | TxValidationError::PtrPresentInCollateralReturn { .. }
        | TxValidationError::ValueNotConservedInLegacyMode { .. } => partial_fallback(enc, err),

        // ── Fallback for all unmapped variants ──
        // ConwayMempoolFailure (Ledger tag 7): [7, "descriptive text"]
        //
        // `CollectErrors [NoCostModel lang, ..]`:
        //   Ledger(1) -> Utxow(0) -> Utxo(0) -> UtxosFailure -> [1, NonEmpty CollectError]
        // `NoCostModel x -> Sum NoCostModel 2 !> To x` (Alonzo/Plutus/Context.hs
        // L415, cardano-ledger 95b369053f); `Language` is `encodeEnum`
        // (Plutus/Language.hs L329-330): PlutusV1..V4 = 0..3.
        TxValidationError::CollectErrorsNoCostModel { languages } => {
            if languages.is_empty() || languages.iter().any(|l| !(1..=4).contains(l)) {
                partial_fallback(enc, err);
            } else {
                encode_utxo_failure(enc, 0, |enc| {
                    enc.array(2).expect("infallible");
                    enc.u8(1).expect("infallible");
                    list_open(enc, languages.len());
                    for lang in languages {
                        enc.array(2).expect("infallible");
                        enc.u8(2).expect("infallible");
                        enc.u8(lang - 1).expect("infallible");
                    }
                    list_close(enc, languages.len());
                });
            }
        }

        // C8 fix: do NOT send internal Rust debug formatting (struct names,
        // field values, hashes) to the client — that leaks pool IDs, stake
        // credential hashes, and other ledger internals. Log the full detail
        // server-side at DEBUG level and send only a generic reason.
        _ => {
            tracing::debug!(
                err = ?err,
                "LocalTxSubmission: unmapped validation error (sending generic rejection)"
            );
            encode_mempool_fallback(enc, "transaction validation failed");
        }
    }
}

/// `ConwayContextError` (`Conway/TxInfo.hs:252-269`), with nothing written and `false` for an error
/// that only Dijkstra has.
fn encode_conway_context_error(
    enc: &mut Encoder<&mut Vec<u8>>,
    error: &crate::ContextTranslationError,
) -> bool {
    use crate::ContextTranslationError as C;
    // `BabbageContextError` is 8.
    let mut one = |head: &[u8], field: &dyn Fn(&mut Encoder<&mut Vec<u8>>)| {
        enc.writer_mut().extend_from_slice(head);
        field(enc);
    };
    match error {
        C::ByronTxOutInContext(source) => one(&[0x82, 8, 0x82, 0], &|e| {
            encode_tx_out_source(e, source);
        }),
        C::InlineDatumsNotSupported(source) => one(&[0x82, 8, 0x82, 4], &|e| {
            encode_tx_out_source(e, source);
        }),
        C::TimeTranslationPastHorizon(text) => one(&[0x82, 8, 0x82, 7], &|e| {
            e.str(text).expect("infallible");
        }),
        C::CurrentTreasuryFieldNotSupported(coin) => one(&[0x82, 11], &|e| {
            e.u64(*coin).expect("infallible");
        }),
        C::VotingProceduresFieldNotSupported { cbor } => one(&[0x82, 12], &|e| {
            e.writer_mut().extend_from_slice(cbor);
        }),
        C::ProposalProceduresFieldNotSupported { cbor } => one(&[0x82, 13], &|e| {
            e.writer_mut().extend_from_slice(cbor);
        }),
        C::TreasuryDonationFieldNotSupported(coin) => one(&[0x82, 14], &|e| {
            e.u64(*coin).expect("infallible");
        }),
        C::ReferenceInputsNotDisjointFromInputs(inputs) => one(&[0x82, 15], &|e| {
            list_open(e, inputs.len());
            for (hash, index) in inputs {
                e.array(2).expect("infallible");
                e.bytes(hash).expect("infallible");
                e.u32(*index).expect("infallible");
            }
            list_close(e, inputs.len());
        }),
        C::SubTx { .. }
        | C::PointerPresentInOutput(_)
        | C::UnsupportedScriptInSubTx { .. }
        | C::DirectDepositsNotSupported { .. }
        | C::AccountBalanceIntervalsNotSupported { .. }
        | C::StartingAccountBalanceIntervalsNotSupported { .. }
        | C::GuardScriptHashesNotSupported(_)
        | C::RequiredTopLevelGuardsNotSupported(_) => {
            return false;
        }
    }
    true
}

/// `TxOutSource`: `TxOutFromInput txIn` = `[0, txIn]`, `TxOutFromOutput txIx` = `[1, ix]`
/// (core `Plutus/TxInfo.hs:101-102`).
fn encode_tx_out_source(enc: &mut Encoder<&mut Vec<u8>>, source: &crate::ContextTxOutSource) {
    match source {
        crate::ContextTxOutSource::FromInput { tx_id, index } => {
            enc.array(2).expect("infallible");
            enc.u8(0).expect("infallible");
            enc.array(2).expect("infallible");
            enc.bytes(tx_id).expect("infallible");
            enc.u32(*index).expect("infallible");
        }
        crate::ContextTxOutSource::FromOutput { index } => {
            enc.array(2).expect("infallible");
            enc.u8(1).expect("infallible");
            enc.u32(*index).expect("infallible");
        }
    }
}

/// Log the full error server-side and send the generic rejection.
///
/// Used when a typed arm exists but the payload cannot be encoded faithfully —
/// a malformed hex field, a hash of the wrong width, an empty `NonEmpty`. An
/// arm that emitted a typed failure with a WRONG or EMPTY payload would be
/// worse than the generic one: cardano-cli would fail to decode it and report
/// `DeserialiseFailure` instead of a rule name. Better a truthful generic
/// error than a confident lie.
fn partial_fallback(enc: &mut Encoder<&mut Vec<u8>>, err: &TxValidationError) {
    tracing::debug!(err = ?err, "LocalTxSubmission: typed arm could not encode payload faithfully");
    encode_mempool_fallback(enc, "transaction validation failed");
}

/// Conway `UtxosFailure (ValidationTagMismatch IsPhase2Valid TagMismatchDescription)`
/// — the phase-2 wire class (#1053).
///
/// `failures = None` encodes `PassedUnexpectedly`; `Some(msgs)` encodes
/// `FailedUnexpectedly` with one `PlutusFailure` per message. **`msgs` must be
/// non-empty** — it becomes a Haskell `NonEmpty`, and an empty list is
/// undecodable; callers use `partial_fallback` instead.
///
/// Oracle-verified against cardano-ledger `master`:
///
/// ```haskell
/// -- eras/conway/impl/src/Cardano/Ledger/Conway/Rules/Utxos.hs
/// ValidationTagMismatch v descr -> Sum ValidationTagMismatch 0 !> To v !> To descr
/// CollectErrors cs              -> Sum (CollectErrors @era) 1 !> To cs
///
/// -- eras/alonzo/impl/src/Cardano/Ledger/Alonzo/Rules/Utxos.hs
/// encCBOR PassedUnexpectedly      = encode (Sum PassedUnexpectedly 0)
/// encCBOR (FailedUnexpectedly fs) = encode (Sum FailedUnexpectedly 1 !> To fs)
/// encCBOR (PlutusFailure s b)     = encode $ Sum PlutusFailure 1 !> To s !> To b
/// ```
///
/// Four details that are easy to get wrong:
///
/// * `IsPhase2Valid` is `encCBOR = encCBOR . isPhase2Valid` — a **bare CBOR
///   bool**, with no array or tag wrapper.
/// * `PlutusFailure` is Sum tag **1**, not 0. Tag 0 belonged to a removed
///   `OnePhaseFailure` and is deliberately absent from the decoder
///   (`1 -> SumD PlutusFailure …; n -> Invalid n`), so emitting 0 is rejected.
/// * `PassedUnexpectedly` has no fields, so it is `array(1) [0]` — not a bare
///   integer.
/// * `NonEmpty FailureDescription` is `encCBOR . toList`, a
///   `variableListLenEncoding` list (definite at <= 23, indefinite above, #938),
///   never a `Set` — no CBOR tag 258 (#1051's mistake).
///
/// **Known non-parity field, deliberate.** Haskell's second `PlutusFailure`
/// component is `B64.encode (Plain.serialize' pwc)` — base64 of the CBOR
/// `PlutusWithContext`, which `plutus debug` can replay. dugite has no
/// byte-exact `PlutusWithContext` encoder, so this emits an EMPTY bytestring:
/// well-formed and decodable, where a fabricated blob under that field name
/// would invite a client to decode garbage. The failure `Text` — the part that
/// carries the diagnostic — is real.
fn encode_validation_tag_mismatch(
    enc: &mut Encoder<&mut Vec<u8>>,
    declared_valid: bool,
    failures: Option<&[String]>,
) {
    encode_utxo_failure(enc, 0, |enc| {
        // ConwayUtxosPredFailure: array(3) [0, IsPhase2Valid, TagMismatchDescription]
        enc.array(3).expect("infallible");
        enc.u8(0).expect("infallible");
        enc.bool(declared_valid).expect("infallible");
        match failures {
            None => {
                // TagMismatchDescription::PassedUnexpectedly = array(1) [0]
                enc.array(1).expect("infallible");
                enc.u8(0).expect("infallible");
            }
            Some(msgs) => {
                debug_assert!(
                    !msgs.is_empty(),
                    "FailedUnexpectedly carries a Haskell NonEmpty; callers must \
                     route the empty case to partial_fallback"
                );
                // TagMismatchDescription::FailedUnexpectedly = array(2) [1, NonEmpty]
                enc.array(2).expect("infallible");
                enc.u8(1).expect("infallible");
                list_open(enc, msgs.len());
                for msg in msgs {
                    // FailureDescription::PlutusFailure = array(3) [1, text, bytes]
                    enc.array(3).expect("infallible");
                    enc.u8(1).expect("infallible");
                    enc.str(msg).expect("infallible");
                    enc.bytes(&[]).expect("infallible");
                }
                list_close(enc, msgs.len());
            }
        }
    });
}

/// A GOV failure whose payload is `NonEmpty (Voter, GovActionId)`: a list of
/// `[[disc, hash28], [tx hash, index]]` in ledger order, indefinite above 23 votes.
fn encode_votes_gov(
    enc: &mut Encoder<&mut Vec<u8>>,
    err: &TxValidationError,
    gov_tag: u8,
    votes: &[(u8, String, String)],
) {
    let parsed: Vec<(u8, [u8; 28], [u8; 32], u32)> = sorted_vote_pairs(votes)
        .into_iter()
        .filter_map(|(disc, voter, action)| {
            let voter = parse_hex_28(voter)?;
            let (hash, ix) = parse_tx_input(action)?;
            Some((*disc, voter, hash, ix))
        })
        .collect();
    if parsed.len() != votes.len() || parsed.is_empty() {
        partial_fallback(enc, err);
        return;
    }
    encode_gov_failure(enc, gov_tag, |e| {
        list_open(e, parsed.len());
        for (disc, voter, hash, ix) in &parsed {
            e.array(2).expect("infallible");
            e.array(2).expect("infallible");
            e.u8(*disc).expect("infallible");
            e.bytes(voter).expect("infallible");
            e.array(2).expect("infallible");
            e.bytes(hash).expect("infallible");
            e.u32(*ix).expect("infallible");
        }
        list_close(e, parsed.len());
    });
}

/// A GOV failure whose payload is a `NonEmpty` of voters or credentials: a list of
/// `[disc, hash28]` in ledger order, which `rank` gives, indefinite above 23.
fn encode_credentials_gov<R: Ord>(
    enc: &mut Encoder<&mut Vec<u8>>,
    err: &TxValidationError,
    gov_tag: u8,
    credentials: &[(u8, String)],
    rank: impl Fn(u8) -> R,
) {
    let mut parsed: Vec<(u8, [u8; 28])> = credentials
        .iter()
        .filter_map(|(disc, hash)| Some((*disc, parse_hex_28(hash)?)))
        .collect();
    if parsed.len() != credentials.len() || parsed.is_empty() {
        partial_fallback(enc, err);
        return;
    }
    parsed.sort_by_key(|(disc, hash)| (rank(*disc), *hash));
    encode_gov_failure(enc, gov_tag, |e| {
        list_open(e, parsed.len());
        for (disc, hash) in &parsed {
            e.array(2).expect("infallible");
            e.u8(*disc).expect("infallible");
            e.bytes(hash).expect("infallible");
        }
        list_close(e, parsed.len());
    });
}

/// The three UTXOW arms whose payload is exactly `Set ScriptHash`.
fn encode_script_hash_set_utxow(
    enc: &mut Encoder<&mut Vec<u8>>,
    err: &TxValidationError,
    utxow_tag: u8,
    hashes: &[String],
) {
    let parsed: Vec<[u8; 28]> = hashes.iter().filter_map(|h| parse_hex_28(h)).collect();
    if parsed.len() != hashes.len() || parsed.is_empty() {
        partial_fallback(enc, err);
        return;
    }
    encode_utxow_failure(enc, utxow_tag, |e| {
        set_open(e, parsed.len());
        for h in &parsed {
            e.bytes(h).expect("infallible");
        }
        set_close(e, parsed.len());
    });
}

/// Like [`encode_script_hash_set_utxow`] for a set the caller collected in no
/// particular order: sorted ascending and deduplicated, as a `Set` of 28-byte
/// hashes is.
fn encode_sorted_hash28_set_utxow(
    enc: &mut Encoder<&mut Vec<u8>>,
    err: &TxValidationError,
    utxow_tag: u8,
    hashes: &[String],
) {
    let mut parsed: Vec<[u8; 28]> = hashes.iter().filter_map(|h| parse_hex_28(h)).collect();
    if parsed.len() != hashes.len() || parsed.is_empty() {
        partial_fallback(enc, err);
        return;
    }
    parsed.sort_unstable();
    parsed.dedup();
    encode_utxow_failure(enc, utxow_tag, |e| {
        set_open(e, parsed.len());
        for h in &parsed {
            e.bytes(h).expect("infallible");
        }
        set_close(e, parsed.len());
    });
}

/// The two UTXOW failures of the shape `(NonEmptySet DataHash) (Set DataHash)`. The hashes come
/// in no particular order and go out as a `Set` holds them: ascending, each once.
fn encode_datum_hash_sets_utxow(
    enc: &mut Encoder<&mut Vec<u8>>,
    err: &TxValidationError,
    utxow_tag: u8,
    offending: &[String],
    others: &[String],
) {
    let as_set = |hashes: &[String]| -> Option<std::collections::BTreeSet<[u8; 32]>> {
        hashes.iter().map(|h| parse_hex_32(h)).collect()
    };
    let (Some(offending), Some(others)) = (as_set(offending), as_set(others)) else {
        partial_fallback(enc, err);
        return;
    };
    if offending.is_empty() {
        partial_fallback(enc, err);
        return;
    }
    encode_utxow_failure(enc, utxow_tag, |e| {
        for set in [&offending, &others] {
            set_open(e, set.len());
            for h in set {
                e.bytes(h).expect("infallible");
            }
            set_close(e, set.len());
        }
    });
}

// ── Container encodings (#979) ──
//
// Haskell `cardano-ledger-binary` `Encoder.hs`:
//
//   lengthThreshold = 23
//   variableListLenEncoding len contents =
//     if len <= lengthThreshold then exactListLenEncoding len contents
//                               else encodeListLenIndef <> contents <> encodeBreak
//
// `EncCBOR [a]` and `EncCBOR (NonEmpty a)` both go through it (`NonEmpty` is
// `encCBOR . toList`), and `encodeSet` prefixes tag 258 at PV>=9 and then
// applies the same rule. `encodeMap` is the same threshold without the tag.
//
// Predicate-failure payloads are usually small, so the definite branch is what
// runs in practice — but "usually small" is not a bound. A tx can carry more
// than 23 extraneous script witnesses, and at 24 the header must change shape
// or cardano-cli's decoder sees a truncated list. Same rule #938 established
// for the tx-body encoders.

/// Haskell `lengthThreshold`.
const LIST_DEFINITE_MAX: usize = 23;

/// Open a `variableListLenEncoding` list. Pair with [`list_close`].
fn list_open(enc: &mut Encoder<&mut Vec<u8>>, len: usize) {
    if len <= LIST_DEFINITE_MAX {
        enc.array(len as u64).expect("infallible");
    } else {
        enc.begin_array().expect("infallible");
    }
}

/// Close a list opened by [`list_open`].
fn list_close(enc: &mut Encoder<&mut Vec<u8>>, len: usize) {
    if len > LIST_DEFINITE_MAX {
        enc.end().expect("infallible");
    }
}

/// Open `encodeSet` at PV>=9: `tag(258)` then a variable-length list.
///
/// `NonEmptySet` derives its `EncCBOR` newtype-wise from `Set`, so it is
/// byte-identical — the non-emptiness is a type-level claim only.
fn set_open(enc: &mut Encoder<&mut Vec<u8>>, len: usize) {
    enc.tag(minicbor::data::Tag::new(CBOR_TAG_SET))
        .expect("infallible");
    list_open(enc, len);
}

fn set_close(enc: &mut Encoder<&mut Vec<u8>>, len: usize) {
    list_close(enc, len);
}

/// Open `encodeMap` — the same threshold as lists, without a tag.
/// `NonEmptyMap` derives newtype-wise from `Map`.
fn map_open(enc: &mut Encoder<&mut Vec<u8>>, len: usize) {
    if len <= LIST_DEFINITE_MAX {
        enc.map(len as u64).expect("infallible");
    } else {
        enc.begin_map().expect("infallible");
    }
}

fn map_close(enc: &mut Encoder<&mut Vec<u8>>, len: usize) {
    if len > LIST_DEFINITE_MAX {
        enc.end().expect("infallible");
    }
}

/// Order reward-account blobs (raw bytes, or the hex the validator reports)
/// the way a ledger `Map AccountAddress _` / `Set AccountAddress` orders them:
/// network first, then script credentials before key credentials, then the
/// hash (`Address.hs:183-187`, `Credential.hs:98-101`). Raw-byte order puts key
/// accounts first and the network last.
fn sorted_by_account<T>(items: &[T], account_hex: impl Fn(&T) -> &str) -> Vec<&T> {
    let bytes = |s: &str| parse_hex_bytes(s).unwrap_or_else(|| s.as_bytes().to_vec());
    let mut v: Vec<&T> = items.iter().collect();
    v.sort_by(|a, b| {
        dugite_primitives::redeemer_order::cmp_reward_account_ledger(
            &bytes(account_hex(a)),
            &bytes(account_hex(b)),
        )
    });
    v
}

/// `(Voter, GovActionId)` pairs in the order the ledger lists them: it builds
/// the list by folding the `Map Voter (Map GovActionId _)` of the transaction,
/// so voters ascend in ledger `Voter` order and each voter's actions ascend.
fn sorted_vote_pairs(pairs: &[(u8, String, String)]) -> Vec<&(u8, String, String)> {
    let mut v: Vec<&(u8, String, String)> = pairs.iter().collect();
    v.sort_by(|a, b| {
        (voter_rank(a.0), parse_hex_28(&a.1), parse_tx_input(&a.2)).cmp(&(
            voter_rank(b.0),
            parse_hex_28(&b.1),
            parse_tx_input(&b.2),
        ))
    });
    v
}

/// A credential discriminator (`0` key, `1` script) as the rank
/// `Credential`'s derived `Ord` gives it: `ScriptHashObj` is declared first,
/// so scripts sort BEFORE keys.
fn credential_rank(disc: u8) -> u8 {
    u8::from(disc != 1)
}

/// A `Voter` wire discriminator (`0` CC key, `1` CC script, `2` DRep key, `3`
/// DRep script, `4` pool) as its ledger `Ord` rank: `CommitteeVoter <
/// DRepVoter < StakePoolVoter`, and inside a voter script before key.
fn voter_rank(disc: u8) -> (u8, u8) {
    match disc {
        0 => (0, 1),
        1 => (0, 0),
        2 => (1, 1),
        3 => (1, 0),
        _ => (2, 0),
    }
}

/// Encode a Haskell `Credential` — `array(2)[disc, bstr(28)]`, `disc` 0 for
/// `KeyHashObj` and 1 for `ScriptHashObj`.
fn encode_credential(enc: &mut Encoder<&mut Vec<u8>>, disc: u8, hash28: &[u8; 28]) {
    enc.array(2).expect("infallible");
    enc.u8(disc).expect("infallible");
    enc.bytes(hash28).expect("infallible");
}

/// Split dugite's "typed-hash32" credential encoding into `(discriminator,
/// hash28)`.
///
/// dugite carries stake/DRep/committee credentials as a 32-byte value whose
/// first 28 bytes are the hash and whose **byte 28 is the credential
/// discriminator** — `0x00` key, `0x01` script (`Credential::to_typed_hash32`).
/// That is what makes a faithful `Credential` encoding possible at all: the
/// wire form needs the discriminator, and a bare 28-byte hash cannot supply
/// it.
fn parse_typed_credential(s: &str) -> Option<(u8, [u8; 28])> {
    let raw = hex::decode(s).ok()?;
    if raw.len() != 32 {
        // Tolerate a bare 28-byte hash by assuming a key credential — some
        // call sites predate the typed form. Never guess for anything else.
        if raw.len() == 28 {
            let mut h = [0u8; 28];
            h.copy_from_slice(&raw);
            return Some((0, h));
        }
        return None;
    }
    let disc = match raw[28] {
        0 => 0u8,
        1 => 1u8,
        _ => return None,
    };
    let mut h = [0u8; 28];
    h.copy_from_slice(&raw[..28]);
    Some((disc, h))
}

/// Encode a `ConwayCertsPredFailure` in the Ledger nesting: `[2, [tag, …]]`.
fn encode_certs_failure(
    enc: &mut Encoder<&mut Vec<u8>>,
    certs_tag: u8,
    encode_fields: impl FnOnce(&mut Encoder<&mut Vec<u8>>),
) {
    let mut field_buf = Vec::new();
    let mut field_enc = Encoder::new(&mut field_buf);
    encode_fields(&mut field_enc);
    let n = count_cbor_items(&field_buf);

    enc.array(2).expect("infallible");
    enc.u8(2).expect("infallible"); // Ledger tag 2: ConwayCertsFailure
    enc.array((n + 1) as u64).expect("infallible");
    enc.u8(certs_tag).expect("infallible");
    enc.writer_mut().extend_from_slice(&field_buf);
}

/// Encode a `ConwayCertPredFailure` under `CertFailure`:
/// `[2, [1, [cert_tag, …]]]`.
///
/// `ConwayCertPredFailure` has **no tag 0** — it starts at 1 (`DelegFailure`),
/// 2 (`PoolFailure`), 3 (`GovCertFailure`).
fn encode_cert_failure(
    enc: &mut Encoder<&mut Vec<u8>>,
    cert_tag: u8,
    encode_body: impl FnOnce(&mut Encoder<&mut Vec<u8>>),
) {
    let mut body = Vec::new();
    let mut body_enc = Encoder::new(&mut body);
    encode_body(&mut body_enc);

    encode_certs_failure(enc, 1, |e| {
        // CERTS tag 1 = CertFailure, whose single field is the CERT failure.
        e.array(2).expect("infallible");
        e.u8(cert_tag).expect("infallible");
        e.writer_mut().extend_from_slice(&body);
    });
}

/// `ConwayDelegPredFailure` — `[2, [1, [1, [deleg_tag, …]]]]`.
///
/// **DELEG tags are 1-based**: `IncorrectDepositDELEG` = 1 …
/// `RefundIncorrectDELEG` = 8. There is no tag 0. Numbering from declaration
/// order (which is correct for GOVCERT) is off by one on every arm.
fn encode_deleg_failure(
    enc: &mut Encoder<&mut Vec<u8>>,
    deleg_tag: u8,
    encode_fields: impl FnOnce(&mut Encoder<&mut Vec<u8>>),
) {
    let mut field_buf = Vec::new();
    let mut field_enc = Encoder::new(&mut field_buf);
    encode_fields(&mut field_enc);
    let n = count_cbor_items(&field_buf);

    encode_cert_failure(enc, 1, |e| {
        // The CERT arm already wrote `[cert_tag, <body>]`'s opening; the body
        // is the DELEG failure array itself.
        e.array((n + 1) as u64).expect("infallible");
        e.u8(deleg_tag).expect("infallible");
        e.writer_mut().extend_from_slice(&field_buf);
    });
}

/// `ConwayGovCertPredFailure` — `[2, [1, [3, [govcert_tag, …]]]]`.
///
/// GOVCERT tags ARE 0-based, unlike DELEG.
fn encode_govcert_failure(
    enc: &mut Encoder<&mut Vec<u8>>,
    govcert_tag: u8,
    encode_fields: impl FnOnce(&mut Encoder<&mut Vec<u8>>),
) {
    let mut field_buf = Vec::new();
    let mut field_enc = Encoder::new(&mut field_buf);
    encode_fields(&mut field_enc);
    let n = count_cbor_items(&field_buf);

    encode_cert_failure(enc, 3, |e| {
        e.array((n + 1) as u64).expect("infallible");
        e.u8(govcert_tag).expect("infallible");
        e.writer_mut().extend_from_slice(&field_buf);
    });
}

/// `ShelleyPoolPredFailure` — `[2, [1, [2, <raw>]]]`.
///
/// POOL is the one rule in this tree whose `EncCBOR` is **hand-rolled** rather
/// than built from the `Sum`/`encode` combinators:
///
/// ```haskell
/// StakePoolCostTooLowPOOL (Mismatch supplied expected) ->
///   encodeListLen 3 <> encCBOR (3 :: Word8) <> encCBOR supplied <> encCBOR expected
/// ```
///
/// So the caller writes the whole `array(n)[tag, …]` itself: the arity is not
/// derivable from a field count, the `Mismatch` fields are spliced in
/// individually, and `StakePoolRetirementWrongEpochPOOL` even DROPS one of
/// them. There is also no tag 2.
fn encode_pool_failure(
    enc: &mut Encoder<&mut Vec<u8>>,
    encode_raw: impl FnOnce(&mut Encoder<&mut Vec<u8>>),
) {
    let mut body = Vec::new();
    let mut body_enc = Encoder::new(&mut body);
    encode_raw(&mut body_enc);

    encode_cert_failure(enc, 2, |e| {
        e.writer_mut().extend_from_slice(&body);
    });
}

/// A failure whose content Dijkstra has in another form, with nothing written and `false` if `err`
/// is not one: that of spent inputs, those that only Dijkstra has, those of its POOL rule and those
/// of a script context.
fn encode_dijkstra_failure(enc: &mut Encoder<&mut Vec<u8>>, err: &TxValidationError) -> bool {
    use crate::ContextTranslationError as C;
    let context = match err {
        // MEMPOOL's own, so without the level of `LedgerFailure` (`Dijkstra/Rules/Mempool.hs`).
        TxValidationError::AllInputsAreSpent => {
            enc.array(1).expect("infallible");
            enc.u8(3).expect("infallible");
            return true;
        }
        TxValidationError::BadTranslation { error } => error.clone(),
        TxValidationError::ByronTxOutInContext { source } => C::ByronTxOutInContext(source.clone()),
        TxValidationError::ReferenceInputsNotDisjointFromInputs { inputs } => {
            let parsed: Option<Vec<_>> = inputs.iter().map(|s| parse_tx_input(s)).collect();
            match parsed {
                Some(inputs) => C::ReferenceInputsNotDisjointFromInputs(inputs),
                None => return false,
            }
        }
        _ => {
            let own = encode_dijkstra_only(err);
            enc.writer_mut()
                .extend_from_slice(own.as_deref().unwrap_or_default());
            return own.is_some() || encode_dijkstra_pool_failure(enc, err);
        }
    };
    // LedgerFailure 1, UTXOW 1, UTXO 0, UTXOS 0, CollectErrors 1, of a list of one, BadTranslation 3.
    let levels = [0x82, 1, 0x82, 1, 0x82, 0, 0x82, 0, 0x82, 1, 0x81, 0x82, 3];
    enc.writer_mut().extend_from_slice(&levels);
    encode_dijkstra_context_error(enc, &context);
    true
}

/// The constructors of `DijkstraEntitiesPredFailure` by their tags (cardano-ledger 12.0.1
/// `Dijkstra/Rules/Entities.hs` L156-169).
const ENTITIES_FAILURES: [&str; 14] = [
    "CertsFailure",
    "WithdrawalAddressesWithWrongNetwork",
    "WithdrawalAccountsMissing",
    "WithdrawalAccountsMissingFromOriginal",
    "WithdrawalPositiveNonDrainingAmountsInLegacyMode",
    "WithdrawalAmountsExceedingOriginalBalance",
    "DirectDepositAddressesWithWrongNetwork",
    "DirectDepositAccountsMissing",
    "WrongNetworkInAccountBalanceIntervals",
    "MissingAccountsInAccountBalanceIntervals",
    "BalancesOutsideAccountBalanceIntervals",
    "WrongNetworkInStartingAccountBalanceIntervals",
    "MissingAccountsInStartingAccountBalanceIntervals",
    "BalancesOutsideStartingAccountBalanceIntervals",
];

/// A failure of ENTITIES, UTXOW or UTXO that Conway has no constructor for. `None` if `err` is
/// another one, or holds what cannot be encoded.
fn encode_dijkstra_only(err: &TxValidationError) -> Option<Vec<u8>> {
    let mut own = Vec::new();
    let mut e = Encoder::new(&mut own);
    // LedgerFailure 1, then the numbers of LEDGER and of the rules below it.
    let levels: &[u8] = match err {
        TxValidationError::DijkstraEntities {
            rule,
            network,
            accounts,
        } => {
            let tag = ENTITIES_FAILURES.iter().position(|name| name == rule)?;
            let accounts = sorted_by_account(accounts, |(account, _)| account);
            e.array(if network.is_some() { 3 } else { 2 }).ok()?;
            e.u8(tag as u8).ok()?;
            match network {
                Some(network) => {
                    e.u8(*network).ok()?;
                    set_open(&mut e, accounts.len());
                }
                None => map_open(&mut e, accounts.len()),
            }
            for (account, value) in &accounts {
                e.bytes(&hex::decode(account).ok()?).ok()?;
                e.writer_mut().extend(hex::decode(value).ok()?);
            }
            match network {
                Some(_) => set_close(&mut e, accounts.len()),
                None => map_close(&mut e, accounts.len()),
            }
            &[0x82, 1, 0x82, 2]
        }
        TxValidationError::DijkstraGuards { rule, guards } => {
            let tag = match *rule {
                "MissingRequiredGuards" => 19,
                "MalformedGuardDatums" => 20,
                _ => return None,
            };
            e.array(2).ok()?;
            e.u8(tag).ok()?;
            set_open(&mut e, guards.len());
            for (kind, hash) in guards {
                encode_credential(&mut e, *kind, hash);
            }
            set_close(&mut e, guards.len());
            &[0x82, 1, 0x82, 1]
        }
        TxValidationError::PtrPresentInCollateralReturn { output_raw_cbor } => {
            e.array(2).ok()?;
            e.u8(22).ok()?;
            e.writer_mut().extend(hex::decode(output_raw_cbor).ok()?);
            &[0x82, 1, 0x82, 1, 0x82, 0]
        }
        TxValidationError::ValueNotConservedInLegacyMode { consumed, produced } => {
            e.array(2).ok()?;
            e.u8(23).ok()?;
            e.array(2).ok()?;
            for value in [consumed, produced] {
                e.writer_mut()
                    .extend(dugite_serialization::encode_wide_value(value));
            }
            &[0x82, 1, 0x82, 1, 0x82, 0]
        }
        _ => return None,
    };
    Some([levels, &own].concat())
}

/// `DijkstraContextError` (cardano-ledger 12.0.1 `Dijkstra/TxInfo.hs` L265-289). Its last,
/// `ScriptHashNotFoundForPurpose` 25, needs a purpose that no script has, and the contexts are made
/// only for the purposes of the scripts.
fn encode_dijkstra_context_error(
    enc: &mut Encoder<&mut Vec<u8>>,
    error: &crate::ContextTranslationError,
) {
    use crate::ContextTranslationError as C;
    let mut one = |tag: u8, field: &[u8]| {
        enc.array(2).expect("infallible");
        enc.u8(tag).expect("infallible");
        enc.writer_mut().extend_from_slice(field);
    };
    match error {
        C::PointerPresentInOutput(source) => {
            let mut field = Vec::new();
            encode_tx_out_source(&mut Encoder::new(&mut field), source);
            one(18, &field);
        }
        C::DirectDepositsNotSupported { cbor } => one(20, cbor),
        C::AccountBalanceIntervalsNotSupported { cbor } => one(21, cbor),
        C::StartingAccountBalanceIntervalsNotSupported { cbor } => one(22, cbor),
        C::GuardScriptHashesNotSupported(hashes) => {
            let mut field = Vec::new();
            let mut e = Encoder::new(&mut field);
            list_open(&mut e, hashes.len());
            for hash in hashes {
                e.bytes(hash).expect("infallible");
            }
            list_close(&mut e, hashes.len());
            one(23, &field);
        }
        C::RequiredTopLevelGuardsNotSupported(guards) => {
            let mut field = Vec::new();
            let mut e = Encoder::new(&mut field);
            set_open(&mut e, guards.len());
            for (kind, hash) in guards {
                e.array(2).expect("infallible");
                e.u8(*kind).expect("infallible");
                e.bytes(hash).expect("infallible");
            }
            set_close(&mut e, guards.len());
            one(24, &field);
        }
        C::SubTx { tx_id, error } => {
            enc.array(3).expect("infallible");
            enc.u8(17).expect("infallible");
            enc.bytes(tx_id).expect("infallible");
            encode_dijkstra_context_error(enc, error);
        }
        C::UnsupportedScriptInSubTx { language, tx_id } => {
            enc.array(3).expect("infallible");
            enc.u8(19).expect("infallible");
            // `Language` counts from 0.
            enc.u8(language.saturating_sub(1)).expect("infallible");
            enc.bytes(tx_id).expect("infallible");
        }
        C::TimeTranslationPastHorizon(text) => {
            // ConwayContextError 16, BabbageContextError 8, AlonzoContextError 8.
            enc.writer_mut()
                .extend_from_slice(&[0x82, 16, 0x82, 8, 0x82, 8, 0x82, 7]);
            enc.str(text).expect("infallible");
        }
        C::ByronTxOutInContext(_)
        | C::ReferenceInputsNotDisjointFromInputs(_)
        | C::InlineDatumsNotSupported(_)
        | C::CurrentTreasuryFieldNotSupported(_)
        | C::VotingProceduresFieldNotSupported { .. }
        | C::ProposalProceduresFieldNotSupported { .. }
        | C::TreasuryDonationFieldNotSupported(_) => {
            enc.array(2).expect("infallible");
            enc.u8(16).expect("infallible");
            encode_conway_context_error(enc, error);
        }
    }
}

/// A failure in Conway's form as Dijkstra has it (cardano-ledger 12.0.1, `Dijkstra/Rules/`
/// `Mempool.hs` L120, `Ledger.hs` L257, `Utxow.hs`, `Utxo.hs`, `Gov.hs`, `Entities.hs` L156-161 and
/// `GovCert.hs` L79-84): one level more, other numbers, and two values that differ as one pair, the
/// supplied one first. The withdrawals and CERTS are in the ENTITIES rule there. `None` for what
/// Dijkstra has no constructor for; its POOL is in [`encode_dijkstra_pool_failure`].
fn into_dijkstra(conway: &[u8]) -> Option<Vec<u8>> {
    let split = |fields: &[u8]| {
        let mut d = minicbor::Decoder::new(fields);
        d.skip().ok()?;
        let (first, rest) = fields.split_at(d.position());
        Some((first.to_vec(), rest.to_vec()))
    };
    let pair = |tag: u8, fields: &[u8]| [&[0x82, tag, 0x82][..], fields].concat();
    let swapped = |tag: u8, fields: &[u8]| {
        let (expected, supplied) = split(fields)?;
        Some(pair(tag, &[supplied, expected].concat()))
    };
    let own: Vec<u8> = match conway {
        [0x82, 7, text @ ..] => return Some([&[0x82, 2], text].concat()),
        // WrongNetworkWithdrawal, ConwayWithdrawalsMissingAccounts, ConwayIncompleteWithdrawals.
        [0x82, 1, 0x82, 0, 0x83, 8, fields @ ..] => [&[0x82, 2, 0x83, 1], fields].concat(),
        [0x82, 8, fields @ ..] => [&[0x82, 2, 0x82, 2], fields].concat(),
        [0x82, 9, fields @ ..] => [&[0x82, 2, 0x82, 4], fields].concat(),
        // DELEG is Conway's. In GOVCERT the deposit and the refund of a DRep are a pair.
        [0x82, 2, cert @ ..] => {
            let cert = match cert {
                [0x82, 1, 0x82, 3, 0x83, tag @ (2 | 4), fields @ ..] => {
                    [&[0x82, 1, 0x82, 3], &pair(*tag, fields)[..]].concat()
                }
                [0x82, 1, 0x82, 1 | 3, ..] => cert.to_vec(),
                _ => return None,
            };
            [&[0x82, 2, 0x82, 0], &cert[..]].concat()
        }
        [0x82, 1, 0x82, 0, head, tag, fields @ ..] => {
            let utxo = match tag {
                0..=2 | 4 | 7 => conway[4..].to_vec(),
                3 | 6 => pair(*tag, fields),
                5 => swapped(5, fields)?,
                14 | 16 | 18 => swapped(tag - 1, fields)?,
                10..=13 | 15 | 17 | 19..=22 => [&[*head, tag - 1], fields].concat(),
                _ => return None,
            };
            [&[0x82, 1, 0x82, 0], &utxo[..]].concat()
        }
        [0x82, 1, _, tag, fields @ ..] => match tag {
            7 | 13 => [&[0x82, 1], &pair(*tag, fields)[..]].concat(),
            _ => conway.to_vec(),
        },
        [0x82, 3, _, 4, fields @ ..] => [&[0x82, 3], &pair(4, fields)[..]].concat(),
        [0x82, 3, _, 10, fields @ ..] => {
            let (previous, mismatch) = split(fields)?;
            [&[0x82, 3, 0x83, 10], &previous[..], &[0x82], &mismatch].concat()
        }
        [0x82, 3, ..] => conway.to_vec(),
        [0x83, 5, fields @ ..] => swapped(4, fields)?,
        [0x83, 6, fields @ ..] => pair(5, fields),
        _ => return None,
    };
    Some([&[0x82, 1], &own[..]].concat())
}

/// A failure of Dijkstra's POOL rule (`DijkstraPoolPredFailure`, cardano-ledger 12.0.1
/// `Dijkstra/Rules/Pool.hs`), with nothing written and `false` if `err` is not one of those that
/// differ from Conway's.
///
/// Two of the failures have another form there: `WrongEpoch` is `[1, gt, lt]` and `WrongNetwork`
/// `[4, network, pool]`, each mismatch `[supplied, expected]`. All of them are deeper in the tree:
/// `LedgerFailure` 1 (`Rules/Mempool.hs` L120), `DijkstraEntitiesFailure` 2 (`Rules/Ledger.hs`
/// L257), `CertsFailure` 0 (`Rules/Entities.hs` L156), `CertFailure` 1, `PoolFailure` 2.
fn encode_dijkstra_pool_failure(enc: &mut Encoder<&mut Vec<u8>>, err: &TxValidationError) -> bool {
    let mut pool = Vec::new();
    let mut e = Encoder::new(&mut pool);
    let mismatch = |e: &mut Encoder<&mut Vec<u8>>, supplied: u64, expected: u64| {
        e.array(2).expect("infallible");
        e.u64(supplied).expect("infallible");
        e.u64(expected).expect("infallible");
    };
    match err {
        TxValidationError::StakePoolRetirementWrongEpochPOOL {
            gt_expected,
            lt_supplied,
            lt_expected,
        } => {
            e.array(3).expect("infallible");
            e.u8(1).expect("infallible");
            // Both are about the epoch of the certificate (`Rules/Pool.hs`).
            mismatch(&mut e, *lt_supplied, *gt_expected);
            mismatch(&mut e, *lt_supplied, *lt_expected);
        }
        TxValidationError::WrongNetworkPOOL {
            expected,
            supplied,
            pool_id,
        } => {
            let Some(id) = parse_hex_28(pool_id) else {
                return false;
            };
            e.array(3).expect("infallible");
            e.u8(4).expect("infallible");
            mismatch(&mut e, u64::from(*supplied), u64::from(*expected));
            e.bytes(&id).expect("infallible");
        }
        TxValidationError::StakePoolNotRegisteredOnKeyPOOL { .. }
        | TxValidationError::PoolMedataHashTooBigPOOL { .. }
        | TxValidationError::VrfKeyHashAlreadyRegisteredPOOL { .. }
        | TxValidationError::BlsKeyInvalidProofOfPossessionPOOL { .. }
        | TxValidationError::BlsKeyAlreadyRegisteredPOOL { .. } => {
            // The same as Conway's, but for the levels above: `[2, [1, [2, <pool>]]]`.
            let mut conway = Vec::new();
            encode_conway_ledger_pred_failure(&mut Encoder::new(&mut conway), err);
            let Some(own) = conway.strip_prefix(&[0x82, 2, 0x82, 1, 0x82, 2]) else {
                return false; // a text in place of the failure
            };
            pool.extend_from_slice(own);
        }
        _ => return false,
    }
    let levels = [0x82, 1, 0x82, 2, 0x82, 0, 0x82, 1, 0x82, 2];
    enc.writer_mut().extend_from_slice(&levels);
    enc.writer_mut().extend_from_slice(&pool);
    true
}

/// `BlsKeyInvalidProofOfPossession` and `BlsKeyAlreadyRegistered` (cardano-ledger 12.0.1,
/// `Dijkstra/Rules/Pool.hs`): the pool, then the key with its proof as registered.
fn encode_bls_key_failure(
    enc: &mut Encoder<&mut Vec<u8>>,
    err: &TxValidationError,
    tag: u8,
    pool_id: &str,
    key: &dugite_primitives::transaction::PoolBlsKey,
) {
    let Some(pool) = parse_hex_28(pool_id) else {
        return partial_fallback(enc, err);
    };
    encode_pool_failure(enc, |e| {
        e.array(3).expect("infallible");
        e.u8(tag).expect("infallible");
        e.bytes(&pool).expect("infallible");
        e.array(2).expect("infallible");
        e.bytes(&key.public_key).expect("infallible");
        e.bytes(&key.possession_proof).expect("infallible");
    });
}

// ── Encoding helpers ──

/// Encode a `ConwayUtxoPredFailure` wrapped in the full three-level nesting:
/// `[1, [0, [tag, fields...]]]`
///
/// The closure `encode_fields` writes the fields for the specific `ConwayUtxoPredFailure`
/// variant. The tag and surrounding arrays are handled by this function.
fn encode_utxo_failure(
    enc: &mut Encoder<&mut Vec<u8>>,
    utxo_tag: u8,
    encode_fields: impl FnOnce(&mut Encoder<&mut Vec<u8>>),
) {
    // Count the fields that will be written by the closure.
    // We use a temporary buffer to determine the count.
    let mut field_buf = Vec::new();
    let mut field_enc = Encoder::new(&mut field_buf);
    encode_fields(&mut field_enc);

    // Count top-level CBOR items in field_buf
    let field_count = count_cbor_items(&field_buf);

    // ConwayLedgerPredFailure: array(2)[1, utxow_payload]
    enc.array(2).expect("infallible");
    enc.u8(1).expect("infallible"); // tag 1: ConwayUtxowFailure

    // ConwayUtxowPredFailure: array(2)[0, utxo_payload]
    enc.array(2).expect("infallible");
    enc.u8(0).expect("infallible"); // tag 0: UtxoFailure

    // ConwayUtxoPredFailure: array(N+1)[utxo_tag, fields...]
    enc.array((field_count + 1) as u64).expect("infallible");
    enc.u8(utxo_tag).expect("infallible");

    // Write the pre-encoded field bytes directly
    let writer = enc.writer_mut();
    writer.extend_from_slice(&field_buf);
}

/// Encode a `ConwayUtxowPredFailure` wrapped in the Ledger nesting:
/// `[1, [tag, fields...]]`
///
/// Used for witness-level errors that don't go through the Utxo layer.
fn encode_utxow_failure(
    enc: &mut Encoder<&mut Vec<u8>>,
    utxow_tag: u8,
    encode_fields: impl FnOnce(&mut Encoder<&mut Vec<u8>>),
) {
    // Count fields via temporary buffer
    let mut field_buf = Vec::new();
    let mut field_enc = Encoder::new(&mut field_buf);
    encode_fields(&mut field_enc);
    let field_count = count_cbor_items(&field_buf);

    // ConwayLedgerPredFailure: array(2)[1, utxow_payload]
    enc.array(2).expect("infallible");
    enc.u8(1).expect("infallible"); // tag 1: ConwayUtxowFailure

    // ConwayUtxowPredFailure: array(N+1)[utxow_tag, fields...]
    enc.array((field_count + 1) as u64).expect("infallible");
    enc.u8(utxow_tag).expect("infallible");

    // Write the pre-encoded field bytes directly
    let writer = enc.writer_mut();
    writer.extend_from_slice(&field_buf);
}

/// Encode a `ConwayMempoolFailure` (Ledger tag 7) with a text description.
/// Used as fallback for error variants that can't be mapped to structured CBOR.
/// Encode a `ConwayMempoolFailure` (tag 7) with a sanitized message.
///
/// C8 fix: the `text` parameter MUST NOT contain internal Rust debug output
/// (struct field names, enum variant names, internal state values). Callers
/// should log the detailed error server-side at `tracing::debug!` level and
/// pass only a sanitized public reason string here.
fn encode_mempool_fallback(enc: &mut Encoder<&mut Vec<u8>>, text: &str) {
    // ConwayLedgerPredFailure: array(2)[7, text]
    enc.array(2).expect("infallible");
    enc.u8(7).expect("infallible"); // tag 7: ConwayMempoolFailure
    enc.str(text).expect("infallible");
}

/// Encode a `ConwayGovPredFailure` wrapped in the Ledger `ConwayGovFailure` nesting:
/// `array(2)[3, array(2)[gov_tag, payload]]`
///
/// Used for governance-level errors that go through Ledger tag 3 rather than
/// the UTxO/Utxow path (Ledger tag 1).
///
/// The closure `encode_payload` writes the payload items for the specific
/// `ConwayGovPredFailure` variant.  The array wrapping and tag are written here.
fn encode_gov_failure(
    enc: &mut Encoder<&mut Vec<u8>>,
    gov_tag: u8,
    encode_payload: impl FnOnce(&mut Encoder<&mut Vec<u8>>),
) {
    // Count the payload items that will be written by the closure.
    let mut payload_buf = Vec::new();
    let mut payload_enc = Encoder::new(&mut payload_buf);
    encode_payload(&mut payload_enc);
    let payload_count = count_cbor_items(&payload_buf);

    // ConwayLedgerPredFailure: array(2)[3, conway_gov_payload]
    enc.array(2).expect("infallible");
    enc.u8(3).expect("infallible"); // Ledger tag 3: ConwayGovFailure

    // ConwayGovPredFailure: array(N+1)[gov_tag, payload_items...]
    enc.array((payload_count + 1) as u64).expect("infallible");
    enc.u8(gov_tag).expect("infallible");

    // Write the pre-encoded payload bytes directly
    let writer = enc.writer_mut();
    writer.extend_from_slice(&payload_buf);
}

// ── Parsing helpers ──

/// Parse a transaction input string in the format `"hex_txhash#index"` into
/// a 32-byte hash and output index.
///
/// Returns `None` if the format is invalid.
/// Parse every `"<txid hex>#<ix>"` string into `Set TxIn` order: ascending by
/// `(TxId bytes, index)`, each input once. `None` if any member does not parse or
/// the set is empty (a `NonEmptySet` cannot be empty).
fn parse_tx_input_set(inputs: &[String]) -> Option<Vec<([u8; 32], u32)>> {
    let mut set = inputs
        .iter()
        .map(|i| parse_tx_input(i))
        .collect::<Option<Vec<_>>>()?;
    set.sort_unstable();
    set.dedup();
    if set.is_empty() {
        None
    } else {
        Some(set)
    }
}

/// Encode a `NonEmptySet TxIn` (already in set order) as `encodeSet` does at PV >= 9.
fn encode_tx_in_set(enc: &mut Encoder<&mut Vec<u8>>, set: &[([u8; 32], u32)]) {
    set_open(enc, set.len());
    for (tx_hash, tx_ix) in set {
        enc.array(2).expect("infallible");
        enc.bytes(tx_hash).expect("infallible");
        enc.u32(*tx_ix).expect("infallible");
    }
    set_close(enc, set.len());
}

fn parse_tx_input(s: &str) -> Option<([u8; 32], u32)> {
    let (hash_hex, idx_str) = s.rsplit_once('#')?;
    let idx: u32 = idx_str.parse().ok()?;
    let hash_bytes = parse_hex_bytes(hash_hex)?;
    if hash_bytes.len() != 32 {
        return None;
    }
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&hash_bytes);
    Some((hash, idx))
}

/// Parse a hex string into raw bytes. Returns `None` if the string has odd length
/// or contains non-hex characters.
fn parse_hex_bytes(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

/// Encode a `StrictMaybe ByteString` from an optional hex string.
///
/// Haskell's `StrictMaybe` encodes as `array(0)` for `SNothing` and
/// `array(1)[value]` for `SJust` — the shape used by every script-integrity and
/// metadata-hash field. Unparseable hex is treated as `SNothing` rather than
/// silently emitting a truncated byte string, so a malformed input cannot
/// produce a frame that decodes to the wrong value (#1058).
fn encode_strict_maybe_bytes(enc: &mut Encoder<&mut Vec<u8>>, hex: Option<&str>) {
    match hex.and_then(parse_hex_bytes) {
        Some(bytes) => {
            enc.array(1).expect("infallible");
            enc.bytes(&bytes).expect("infallible");
        }
        None => {
            enc.array(0).expect("infallible");
        }
    }
}

/// Parse a hex string into exactly 28 raw bytes.
/// Returns `None` if the string does not decode to exactly 28 bytes.
fn parse_hex_28(s: &str) -> Option<[u8; 28]> {
    let bytes = parse_hex_bytes(s)?;
    if bytes.len() != 28 {
        return None;
    }
    let mut arr = [0u8; 28];
    arr.copy_from_slice(&bytes);
    Some(arr)
}

/// Parse a hex string into exactly 32 raw bytes (datum hashes, #1025).
/// Returns `None` if the string does not decode to exactly 32 bytes.
fn parse_hex_32(s: &str) -> Option<[u8; 32]> {
    let bytes = parse_hex_bytes(s)?;
    if bytes.len() != 32 {
        return None;
    }
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&bytes);
    Some(arr)
}

/// Count the number of top-level CBOR data items in a byte buffer.
/// Used to determine array lengths for the `Sum` encoding pattern.
fn count_cbor_items(buf: &[u8]) -> usize {
    if buf.is_empty() {
        return 0;
    }
    let mut dec = minicbor::Decoder::new(buf);
    let mut count = 0;
    while dec.position() < buf.len() {
        if dec.skip().is_err() {
            break;
        }
        count += 1;
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use minicbor::Decoder;

    // ── Helper: decode the outer structure and return the inner failure CBOR ──

    /// Decode `[[era_id, [failure_0, ...]]]` and return era_id + number of failures.
    fn decode_outer(bytes: &[u8]) -> (u16, u64) {
        let mut dec = Decoder::new(bytes);
        let outer_len = dec.array().unwrap().unwrap();
        assert_eq!(outer_len, 1, "outer HFC wrapper must be array(1)");

        let inner_len = dec.array().unwrap().unwrap();
        assert_eq!(inner_len, 2, "inner must be array(2) [era_id, failures]");

        let era_id = dec.u16().unwrap();
        let n_failures = dec.array().unwrap().unwrap();
        (era_id, n_failures)
    }

    /// Decode a ConwayLedgerPredFailure and return (ledger_tag, remaining_decoder_position).
    fn decode_ledger_tag(dec: &mut Decoder<'_>) -> u8 {
        let _arr = dec.array().unwrap();
        dec.u8().unwrap()
    }

    /// Decode ConwayUtxowPredFailure tag from within a Ledger(1) wrapper.
    fn decode_utxow_tag(dec: &mut Decoder<'_>) -> u8 {
        let _arr = dec.array().unwrap();
        dec.u8().unwrap()
    }

    /// Decode ConwayUtxoPredFailure tag from within Utxow(0) wrapper.
    fn decode_utxo_tag(dec: &mut Decoder<'_>) -> u8 {
        let _arr = dec.array().unwrap();
        dec.u8().unwrap()
    }

    // ── PV<=10 withdrawal failure (the only reachable one today) ──

    // ══ #979 golden vectors ═════════════════════════════════════════════
    //
    // Each of these asserts the EXACT payload bytes of the
    // `ConwayLedgerPredFailure`, not merely the tag. An arm that reaches the
    // right tag with the wrong payload shape is worse than the generic
    // failure it replaced: cardano-cli reports `DeserialiseFailure` instead of
    // a rule name, which is what the first `ProposalDepositIncorrect` attempt
    // did.
    //
    // Tags are from cardano-ledger @4f7cb2d6874df70561e32147084ed82cee773e8a.

    /// Strip the HFC + era + failure-list wrappers and return the raw
    /// `ConwayLedgerPredFailure` bytes.
    fn ledger_failure_bytes(err: &TxValidationError) -> Vec<u8> {
        let bytes = encode_apply_tx_err(err, 6);
        let mut dec = Decoder::new(&bytes);
        assert_eq!(dec.array().unwrap(), Some(1), "HFC wrapper");
        assert_eq!(dec.array().unwrap(), Some(2), "[era_id, failures]");
        assert_eq!(dec.u16().unwrap(), 6, "Conway era id");
        assert_eq!(dec.array().unwrap(), Some(1), "exactly one failure");
        bytes[dec.position()..].to_vec()
    }

    fn assert_ledger_bytes(err: &TxValidationError, want: &[u8], what: &str) {
        let got = ledger_failure_bytes(err);
        assert_eq!(
            hex::encode(&got),
            hex::encode(want),
            "{what}: wrong ConwayLedgerPredFailure bytes"
        );
    }

    /// A typed-hash32 credential: 28-byte hash + discriminator byte.
    fn typed_cred(byte: u8, script: bool) -> String {
        let mut v = vec![byte; 28];
        v.push(if script { 1 } else { 0 });
        v.extend_from_slice(&[0u8; 3]);
        hex::encode(v)
    }

    /// `[2, [1, [1, [tag, …]]]]` — Ledger 2 / CERTS 1 / CERT 1 / DELEG.
    fn deleg_prefix() -> Vec<u8> {
        vec![0x82, 0x02, 0x82, 0x01, 0x82, 0x01]
    }

    /// `[2, [1, [3, [tag, …]]]]` — Ledger 2 / CERTS 1 / CERT 3 / GOVCERT.
    fn govcert_prefix() -> Vec<u8> {
        vec![0x82, 0x02, 0x82, 0x01, 0x82, 0x03]
    }

    /// `[2, [1, [2, …]]]` — Ledger 2 / CERTS 1 / CERT 2 / POOL.
    fn pool_prefix() -> Vec<u8> {
        vec![0x82, 0x02, 0x82, 0x01, 0x82, 0x02]
    }

    /// DELEG tags are **1-based**: `StakeKeyRegisteredDELEG` is 2, not 1.
    /// A 0-based reading — correct for GOVCERT — is off by one on every arm.
    #[test]
    fn golden_stake_key_registered_deleg_is_tag_2() {
        let mut want = deleg_prefix();
        // array(2)[2, Credential] where Credential = array(2)[0, bstr28]
        want.extend_from_slice(&[0x82, 0x02, 0x82, 0x00, 0x58, 0x1c]);
        want.extend_from_slice(&[0xAA; 28]);
        assert_ledger_bytes(
            &TxValidationError::StakeKeyRegisteredDELEG {
                credential: typed_cred(0xAA, false),
            },
            &want,
            "StakeKeyRegisteredDELEG",
        );
    }

    /// The script discriminator must survive: dugite carries it in byte 28 of
    /// the typed-hash32, and Haskell's `Credential` needs it on the wire.
    #[test]
    fn golden_script_credential_keeps_its_discriminator() {
        let mut want = deleg_prefix();
        want.extend_from_slice(&[0x82, 0x03, 0x82, 0x01, 0x58, 0x1c]);
        want.extend_from_slice(&[0xBB; 28]);
        assert_ledger_bytes(
            &TxValidationError::StakeKeyNotRegisteredDELEG {
                credential: typed_cred(0xBB, true),
            },
            &want,
            "StakeKeyNotRegisteredDELEG (script)",
        );
    }

    /// The payload is the BALANCE, not the credential.
    #[test]
    fn golden_stake_key_has_non_zero_balance_carries_a_coin() {
        let mut want = deleg_prefix();
        want.extend_from_slice(&[0x82, 0x04, 0x19, 0x03, 0xE8]); // 1000
        assert_ledger_bytes(
            &TxValidationError::StakeKeyHasNonZeroAccountBalanceDELEG { balance: 1000 },
            &want,
            "StakeKeyHasNonZeroAccountBalanceDELEG",
        );
    }

    /// `KeyHash StakePool` — a bare bstr(28), NOT a `Credential` array.
    #[test]
    fn golden_delegatee_stake_pool_not_registered_is_a_bare_key_hash() {
        let mut want = deleg_prefix();
        want.extend_from_slice(&[0x82, 0x06, 0x58, 0x1c]);
        want.extend_from_slice(&[0xCC; 28]);
        assert_ledger_bytes(
            &TxValidationError::DelegateeStakePoolNotRegisteredDELEG {
                pool_id: hex::encode([0xCC; 28]),
            },
            &want,
            "DelegateeStakePoolNotRegisteredDELEG",
        );
    }

    /// **The Mismatch trap.** DELEG writes `To mm` — the Mismatch NESTS as
    /// `array(2)[supplied, expected]`. GOVCERT writes `ToGroup mm` for the
    /// same type, which FLATTENS it. Both are asserted here so neither can
    /// drift onto the other's shape.
    #[test]
    fn golden_deleg_nests_mismatch_but_govcert_flattens_it() {
        // DELEG tag 7: [7, [supplied, expected]] — three items total.
        let mut want = deleg_prefix();
        want.extend_from_slice(&[0x82, 0x07, 0x82, 0x0A, 0x14]); // [7, [10, 20]]
        assert_ledger_bytes(
            &TxValidationError::DepositIncorrectDELEG {
                supplied: 10,
                expected: 20,
            },
            &want,
            "DepositIncorrectDELEG (nested Mismatch)",
        );

        // GOVCERT tag 2: [2, supplied, expected] — FLATTENED, arity 3.
        let mut want = govcert_prefix();
        want.extend_from_slice(&[0x83, 0x02, 0x0A, 0x14]);
        assert_ledger_bytes(
            &TxValidationError::ConwayDRepIncorrectDeposit {
                supplied: 10,
                expected: 20,
            },
            &want,
            "ConwayDRepIncorrectDeposit (flattened Mismatch)",
        );
    }

    #[test]
    fn golden_refund_incorrect_deleg_is_tag_8() {
        let mut want = deleg_prefix();
        want.extend_from_slice(&[0x82, 0x08, 0x82, 0x01, 0x02]);
        assert_ledger_bytes(
            &TxValidationError::RefundIncorrectDELEG {
                supplied: 1,
                expected: 2,
            },
            &want,
            "RefundIncorrectDELEG",
        );
    }

    /// GOVCERT tags ARE 0-based, unlike DELEG.
    #[test]
    fn golden_conway_drep_already_registered_is_govcert_tag_0() {
        let mut want = govcert_prefix();
        want.extend_from_slice(&[0x82, 0x00, 0x82, 0x00, 0x58, 0x1c]);
        want.extend_from_slice(&[0xDD; 28]);
        assert_ledger_bytes(
            &TxValidationError::ConwayDRepAlreadyRegistered {
                credential: typed_cred(0xDD, false),
            },
            &want,
            "ConwayDRepAlreadyRegistered",
        );
    }

    /// `ConwayDRepNotRegistered` is GOVCERT tag 1 (GovCert.hs L132).
    #[test]
    fn golden_conway_drep_not_registered_is_govcert_tag_1() {
        let mut want = govcert_prefix();
        want.extend_from_slice(&[0x82, 0x01, 0x82, 0x00, 0x58, 0x1c]);
        want.extend_from_slice(&[0xEE; 28]);
        assert_ledger_bytes(
            &TxValidationError::DRepNotRegistered {
                credential_hash: typed_cred(0xEE, false),
            },
            &want,
            "ConwayDRepNotRegistered",
        );
    }

    #[test]
    fn golden_committee_govcert_tags() {
        let mut want = govcert_prefix();
        want.extend_from_slice(&[0x82, 0x03, 0x82, 0x00, 0x58, 0x1c]);
        want.extend_from_slice(&[0x11; 28]);
        assert_ledger_bytes(
            &TxValidationError::ConwayCommitteeHasPreviouslyResigned {
                credential: typed_cred(0x11, false),
            },
            &want,
            "ConwayCommitteeHasPreviouslyResigned",
        );

        let mut want = govcert_prefix();
        want.extend_from_slice(&[0x82, 0x05, 0x82, 0x00, 0x58, 0x1c]);
        want.extend_from_slice(&[0x22; 28]);
        assert_ledger_bytes(
            &TxValidationError::ConwayCommitteeIsUnknown {
                credential: typed_cred(0x22, false),
            },
            &want,
            "ConwayCommitteeIsUnknown",
        );
    }

    /// `StakePoolNotRegisteredOnKeyPOOL` — POOL tag 0, ONE field, a bare
    /// `KeyHash StakePool` bstr(28). Raised by `PoolRetirement` of an
    /// unregistered pool (dugite #1023-class issue: distinct from
    /// `DelegateeStakePoolNotRegisteredDELEG`, which is DELEG tag 6 above —
    /// same "unregistered pool" condition, different rule, different wire
    /// nesting).
    #[test]
    fn golden_stake_pool_not_registered_on_key_pool_is_pool_tag_0() {
        let mut want = pool_prefix();
        want.extend_from_slice(&[0x82, 0x00, 0x58, 0x1c]);
        want.extend_from_slice(&[0x77; 28]);
        assert_ledger_bytes(
            &TxValidationError::StakePoolNotRegisteredOnKeyPOOL {
                pool_id: hex::encode([0x77; 28]),
            },
            &want,
            "StakePoolNotRegisteredOnKeyPOOL",
        );
    }

    /// Malformed pool-id hex must fall back to the generic mempool failure
    /// rather than emit a wrong-shaped typed frame.
    #[test]
    fn golden_stake_pool_not_registered_on_key_pool_falls_back_on_malformed_hex() {
        let got = ledger_failure_bytes(&TxValidationError::StakePoolNotRegisteredOnKeyPOOL {
            pool_id: "not-hex".to_string(),
        });
        // ConwayMempoolFailure: [7, text]
        assert_eq!(got[0], 0x82);
        assert_eq!(got[1], 0x07);
    }

    /// POOL's `EncCBOR` is hand-rolled: `encodeListLen 3 <> 3 <> supplied <>
    /// expected`. There is no tag 2 in this rule.
    #[test]
    fn golden_stake_pool_cost_too_low_is_pool_tag_3() {
        let mut want = pool_prefix();
        want.extend_from_slice(&[0x83, 0x03, 0x18, 0x64, 0x18, 0xC8]); // [3, 100, 200]
        assert_ledger_bytes(
            &TxValidationError::StakePoolCostTooLowPOOL {
                supplied: 100,
                expected: 200,
            },
            &want,
            "StakePoolCostTooLowPOOL",
        );
    }

    /// `WrongNetworkPOOL` writes **expected before supplied** — the reverse of
    /// every other Mismatch on this wire.
    #[test]
    fn golden_wrong_network_pool_writes_expected_first() {
        let mut want = pool_prefix();
        want.extend_from_slice(&[0x84, 0x04, 0x01, 0x00, 0x58, 0x1c]);
        want.extend_from_slice(&[0x33; 28]);
        assert_ledger_bytes(
            &TxValidationError::WrongNetworkPOOL {
                expected: 1,
                supplied: 0,
                pool_id: hex::encode([0x33; 28]),
            },
            &want,
            "WrongNetworkPOOL",
        );
    }

    /// `PoolMedataHashTooBig (KeyHash StakePool) Int`: tag 5, the pool id, then the size in
    /// bytes (`Shelley/Rules/Pool.hs` L167-168).
    #[test]
    fn golden_pool_metadata_hash_too_big() {
        for (size, size_cbor) in [(33u64, vec![0x18, 0x21]), (300, vec![0x19, 0x01, 0x2c])] {
            let mut want = pool_prefix();
            want.extend_from_slice(&[0x83, 0x05, 0x58, 0x1c]);
            want.extend_from_slice(&[0x33; 28]);
            want.extend(size_cbor);
            assert_ledger_bytes(
                &TxValidationError::PoolMedataHashTooBigPOOL {
                    pool_id: hex::encode([0x33; 28]),
                    size,
                },
                &want,
                "PoolMedataHashTooBig",
            );
        }
    }

    /// Pool id FIRST, then the VRF hash — `VRFKeyHashAlreadyRegistered
    /// (KeyHash StakePool) (VRFVerKeyHash StakePoolVRF)`.
    #[test]
    fn golden_vrf_key_hash_already_registered_orders_pool_then_vrf() {
        let mut want = pool_prefix();
        want.extend_from_slice(&[0x83, 0x06, 0x58, 0x1c]);
        want.extend_from_slice(&[0x44; 28]);
        want.extend_from_slice(&[0x58, 0x20]);
        want.extend_from_slice(&[0x55; 32]);
        assert_ledger_bytes(
            &TxValidationError::VrfKeyHashAlreadyRegisteredPOOL {
                pool_id: hex::encode([0x44; 28]),
                vrf_key_hash: hex::encode([0x55; 32]),
            },
            &want,
            "VRFKeyHashAlreadyRegistered",
        );
    }

    /// `encodeListLen 3 <> encCBOR (7 :: Word8) <> encCBOR a <> encCBOR b`, 8 for the other.
    #[test]
    fn golden_bls_key_failures() {
        let bls_key = Box::new(dugite_primitives::transaction::PoolBlsKey {
            public_key: vec![0x66; 192],
            possession_proof: vec![0x77; 96],
        });
        let pool_id = hex::encode([0x44; 28]);
        for (tag, err) in [
            (
                7,
                TxValidationError::BlsKeyInvalidProofOfPossessionPOOL {
                    pool_id: pool_id.clone(),
                    bls_key: bls_key.clone(),
                },
            ),
            (
                8,
                TxValidationError::BlsKeyAlreadyRegisteredPOOL { pool_id, bls_key },
            ),
        ] {
            let mut want = pool_prefix();
            want.extend_from_slice(&[0x83, tag, 0x58, 0x1c]);
            want.extend_from_slice(&[0x44; 28]);
            want.extend_from_slice(&[0x82, 0x58, 0xc0]);
            want.extend_from_slice(&[0x66; 192]);
            want.extend_from_slice(&[0x58, 0x60]);
            want.extend_from_slice(&[0x77; 96]);
            assert_ledger_bytes(&err, &want, "a BLS key failure");
        }
    }

    /// THREE fields, not four: the first Mismatch's `supplied` is discarded
    /// by the encoder (`Mismatch _ gtExpected`).
    #[test]
    fn golden_pool_retirement_wrong_epoch_drops_one_mismatch_field() {
        let mut want = pool_prefix();
        // [1, 5, 99, 10] — 99 needs the 0x18 uint8 prefix (CBOR inlines 0..23 only).
        want.extend_from_slice(&[0x84, 0x01, 0x05, 0x18, 0x63, 0x0A]);
        assert_ledger_bytes(
            &TxValidationError::StakePoolRetirementWrongEpochPOOL {
                gt_expected: 5,
                lt_supplied: 99,
                lt_expected: 10,
            },
            &want,
            "StakePoolRetirementWrongEpochPOOL",
        );
    }

    /// Dijkstra's POOL failures: other levels above, two failures of another form, the rest as
    /// Conway has it.
    #[test]
    fn golden_dijkstra_pool_failures() {
        let pool_id = hex::encode([0x44; 28]);
        let id = [&[0x58, 0x1c][..], &[0x44; 28]].concat();
        for (err, own) in [
            (
                TxValidationError::StakePoolRetirementWrongEpochPOOL {
                    gt_expected: 5,
                    lt_supplied: 99,
                    lt_expected: 10,
                },
                // [1, [99, 5], [99, 10]]
                vec![0x83, 1, 0x82, 0x18, 99, 5, 0x82, 0x18, 99, 10],
            ),
            (
                TxValidationError::WrongNetworkPOOL {
                    expected: 1,
                    supplied: 0,
                    pool_id: pool_id.clone(),
                },
                // [4, [0, 1], pool]
                [&[0x83, 4, 0x82, 0, 1][..], &id].concat(),
            ),
            (
                TxValidationError::StakePoolNotRegisteredOnKeyPOOL {
                    pool_id: pool_id.clone(),
                },
                [&[0x82, 0][..], &id].concat(),
            ),
            (
                TxValidationError::PoolMedataHashTooBigPOOL { pool_id, size: 64 },
                [&[0x83, 5][..], &id, &[0x18, 64]].concat(),
            ),
        ] {
            let head = [0x81, 0x82, 7, 0x81];
            let levels = [0x82, 1, 0x82, 2, 0x82, 0, 0x82, 1, 0x82, 2];
            assert_eq!(
                hex::encode(encode_apply_tx_err(&err, DIJKSTRA_ERA_ID)),
                hex::encode([&head[..], &levels, &own].concat()),
                "{err:?}"
            );
        }
    }

    /// What a Dijkstra script context cannot hold: the replies are those of cardano-node 12.0.1 to
    /// such transactions on a test network, without the `[2, ..]` around them.
    #[test]
    fn golden_dijkstra_context_errors_are_cardano_nodes() {
        use crate::{ContextTranslationError as C, ContextTxOutSource as Out};
        const ACCOUNT: &str = "e0aa90e8cb40a343748236c59235e3abf7bafc71e9920cc784d390f29e";
        let hex = |text: &str| hex::decode(text).unwrap();
        let hash28 = |text: &str| <[u8; 28]>::try_from(hex(text)).unwrap();
        let hash32 = |text: &str| <[u8; 32]>::try_from(hex(text)).unwrap();
        for (error, reply) in [
            (
                C::DirectDepositsNotSupported { cbor: hex(&format!("a1581d{ACCOUNT}05")) },
                "820281820781820182018200820082018182038214a1581de0aa90e8cb40a343748236c59235e3abf7bafc71e9920cc784d390f29e05",
            ),
            (
                C::AccountBalanceIntervalsNotSupported { cbor: hex(&format!("a1581d{ACCOUNT}8200f6")) },
                "820281820781820182018200820082018182038215a1581de0aa90e8cb40a343748236c59235e3abf7bafc71e9920cc784d390f29e8200f6",
            ),
            (
                C::StartingAccountBalanceIntervalsNotSupported { cbor: hex(&format!("a1581d{ACCOUNT}8200f6")) },
                "820281820781820182018200820082018182038216a1581de0aa90e8cb40a343748236c59235e3abf7bafc71e9920cc784d390f29e8200f6",
            ),
            (
                C::GuardScriptHashesNotSupported(vec![hash28("976f1a9f29dda263980a123ace47ca607c50640c5e89bba75f195c23")]),
                "82028182078182018201820082008201818203821781581c976f1a9f29dda263980a123ace47ca607c50640c5e89bba75f195c23",
            ),
            (
                C::RequiredTopLevelGuardsNotSupported(vec![(0, hash28("d1a55cba6d9f3d6415665996d2ff1c9cee7e5d64e081b98e180110c7"))]),
                "82028182078182018201820082008201818203821818d90102818200581cd1a55cba6d9f3d6415665996d2ff1c9cee7e5d64e081b98e180110c7",
            ),
            (
                C::PointerPresentInOutput(Out::FromOutput { index: 1 }),
                "820281820781820182018200820082018182038212820101",
            ),
            (
                C::UnsupportedScriptInSubTx { language: 3, tx_id: hash32("dfdb7db94fa6b79eeed42fec50e317ef4a7b20acbcf545f53d707bb81b7940ba") },
                "820281820781820182018200820082018182038313025820dfdb7db94fa6b79eeed42fec50e317ef4a7b20acbcf545f53d707bb81b7940ba",
            ),
            (
                C::SubTx { tx_id: hash32("93a32175af7aeda66ff29f00fdf9328add0e96fe8bf42d17b15224b13e7f960a"), error: Box::new(C::ReferenceInputsNotDisjointFromInputs(vec![(hash32("62902ecf9383a366f4f6491cb3f862e4476a42e5894e76bab0bb8db9ef59a3f8"), 11)])) },
                "820281820781820182018200820082018182038311582093a32175af7aeda66ff29f00fdf9328add0e96fe8bf42d17b15224b13e7f960a8210820f8182582062902ecf9383a366f4f6491cb3f862e4476a42e5894e76bab0bb8db9ef59a3f80b",
            ),
            (
                C::SubTx { tx_id: hash32("fea6ce08d927f5de645d2b6ab5747da6ff70bab1aafa86c0014c2475d3f71526"), error: Box::new(C::PointerPresentInOutput(Out::FromOutput { index: 1 })) },
                "8202818207818201820182008200820181820383115820fea6ce08d927f5de645d2b6ab5747da6ff70bab1aafa86c0014c2475d3f715268212820101",
            ),
        ] {
            let err = TxValidationError::BadTranslation { error };
            let ours = hex::encode(encode_apply_tx_err(&err, DIJKSTRA_ERA_ID));
            assert_eq!(format!("8202{ours}"), reply, "{err:?}");
        }
    }

    /// The errors that Conway has too are one level deeper, and a time past the horizon two
    /// (`isPreDijkstraEra` of `Babbage/TxInfo.hs`), as cardano-node 12.0.1 writes them.
    #[test]
    fn golden_dijkstra_wraps_the_context_errors_of_conway() {
        use crate::ContextTranslationError as C;
        let levels = "82018201820082008201818203";
        for (error, own) in [
            (C::TreasuryDonationFieldNotSupported(5), "8210820e05"),
            (
                C::TimeTranslationPastHorizon("x".into()),
                "82108208820882076178",
            ),
        ] {
            let err = TxValidationError::BadTranslation { error };
            assert_eq!(
                hex::encode(encode_apply_tx_err(&err, DIJKSTRA_ERA_ID)),
                format!("81820781{levels}{own}"),
                "{err:?}"
            );
        }
    }

    /// The order in which cardano-node 12.0.1 told the failures of one transaction that breaks 16
    /// rules. Sorting any other order gives this one.
    #[test]
    fn a_dijkstra_refusal_lists_its_failures_in_cardano_nodes_order() {
        let told: Vec<Vec<u8>> = [
            "8201820400", // the treasury value
            "8201820300", // GOV
            "82018201820900",
            "82018201820f00",
            "82018201820200",
            "82018201820600",
            "82018201821200", // UTXOW
            "820182018200820200",
            "820182018200820100",
            "820182018200820500", // UTXO: validity, inputs, fee
            "820182018200821300",
            "820182018200820600", // collateral, value
            "820182018200821400",
            "820182018200820700",
            "820182018200820f00", // outputs, networks
            "820182018200821100", // too many collateral inputs
        ]
        .map(|text| hex::decode(text).unwrap())
        .to_vec();
        let mut sorted = told.clone();
        sorted.reverse();
        sorted.sort_by_key(|failure| report_rank(failure, &DIJKSTRA_CHECK_ORDER));
        assert_eq!(sorted, told);
    }

    /// The failures of UTXOW, UTXO, GOV and LEDGER have other numbers and pairs in Dijkstra
    /// (cardano-ledger 12.0.1, `Dijkstra/Rules/{Utxo,Utxow,Gov,Ledger,Mempool}.hs`).
    #[test]
    fn dijkstra_renumbers_the_failures_of_conway() {
        for (conway, dijkstra) in [
            // UTXO: FeeTooSmall, supplied first here; ValueNotConserved.
            ("82018200830501 02", "8201820182008205820201"),
            ("82018200830601 02", "8201820182008206820102"),
            // InsufficientCollateral 12 -> 11, ExUnitsTooBig 14 -> 13, NoCollateralInputs 19 -> 18.
            ("82018200830c01 02", "820182018200830b0102"),
            ("82018200830e820102820304", "820182018200820d82820304820102"),
            ("820182008113", "82018201820081 12"),
            ("8201820082158101", "820182018200821481 01"),
            // UTXOW: MissingVKeyWitnesses, InvalidMetadata, PPViewHashesDontMatch.
            ("8201820281 01", "820182018202 8101"),
            ("82018108", "820182018108"),
            ("8201830d01 02", "82018201820d820102"),
            // GOV: ProposalDepositIncorrect, ProposalCantFollow, VotersDoNotExist.
            ("8203830401 02", "820182038204820102"),
            ("8203840a8001 02", "82018203830a80820102"),
            ("8203820e8101", "82018203820e8101"),
            // LEDGER: the treasury value 5 -> 4, the size of the reference scripts 6 -> 5.
            ("83050102", "82018204820201"),
            ("83060102", "82018205820102"),
            // ENTITIES: three failures of withdrawals, and CERTS with the DRep's deposit and refund.
            ("82018200830800 80", "820182028301 0080"),
            ("8208a0", "820182028202a0"),
            ("8209a0", "820182028204a0"),
            ("820282018201820780", "82018202820082018201820780"),
            ("8202820182038201 80", "82018202820082018203820180"),
            ("820282018203830201 02", "820182028200820182038202820102"),
            ("820282018203830401 02", "820182028200820182038204820102"),
            // The mempool's own text.
            ("82076178", "82026178"),
        ] {
            let bytes = |text: &str| hex::decode(text.replace(' ', "")).unwrap();
            assert_eq!(
                into_dijkstra(&bytes(conway)).map(hex::encode),
                Some(hex::encode(bytes(dijkstra))),
                "{conway}"
            );
        }
        // A withdrawal needs no DRep there, and POOL has a form of its own.
        for conway in ["82048101", "820282018202820080"] {
            let bytes = hex::decode(conway.replace(' ', "")).unwrap();
            assert_eq!(into_dijkstra(&bytes), None, "{conway}");
        }
        // What has no form gives its reason as text, never a failure of another era.
        let err = TxValidationError::ScriptFailed {
            reason: "why".into(),
        };
        let reply = encode_apply_tx_err(&err, DIJKSTRA_ERA_ID);
        assert!(hex::encode(&reply).starts_with("818207818202"), "{reply:?}");
    }

    /// The failures of ENTITIES and UTXO that only Dijkstra has, from cardano-ledger 12.0.1
    /// `Dijkstra/Rules/{Entities,Utxo,Utxow}.hs`; accounts and credentials in the order of their
    /// sets, a script before a key. Conway can only say that the transaction is not valid.
    #[test]
    fn the_failures_that_only_dijkstra_has_are_told_as_such() {
        let account = |header: u8, byte| hex::encode([vec![header], vec![byte; 28]].concat());
        let (key, script) = (account(0xe0, 1), account(0xf0, 2));
        let entities = |rule, network, of_key: &str, of_script: &str| {
            let of = |account: &String, value: &str| (account.clone(), value.to_string());
            TxValidationError::DijkstraEntities {
                rule,
                network,
                accounts: vec![of(&key, of_key), of(&script, of_script)],
            }
        };
        let wide = |coin| dugite_primitives::value::WideValue {
            coin,
            multi_asset: Default::default(),
        };
        let guards = vec![(1, [2; 28]), (0, [1; 28])];
        let set = format!("8201581c{}8200581c{}", "02".repeat(28), "01".repeat(28));
        for (err, own) in [
            (
                entities("DirectDepositAccountsMissing", None, "05", "06"),
                format!("82028207a2581d{script}06581d{key}05"),
            ),
            (
                entities("WrongNetworkInAccountBalanceIntervals", Some(1), "", ""),
                format!("8202830801d9010282581d{script}581d{key}"),
            ),
            (
                TxValidationError::DijkstraGuards {
                    rule: "MissingRequiredGuards",
                    guards: guards.clone(),
                },
                format!("82018213d9010282{set}"),
            ),
            (
                TxValidationError::DijkstraGuards {
                    rule: "MalformedGuardDatums",
                    guards,
                },
                format!("82018214d9010282{set}"),
            ),
            (
                TxValidationError::PtrPresentInCollateralReturn {
                    output_raw_cbor: "a0".into(),
                },
                "820182008216a0".into(),
            ),
            (
                TxValidationError::ValueNotConservedInLegacyMode {
                    consumed: wide(5),
                    produced: wide(6),
                },
                "820182008217820506".into(),
            ),
        ] {
            let reply = |era| hex::encode(encode_apply_tx_err(&err, era));
            assert_eq!(reply(DIJKSTRA_ERA_ID), format!("818207818201{own}"));
            assert!(reply(CONWAY_ERA_ID).starts_with("818206818207"), "{err:?}");
        }
    }

    /// The names by which the failures of ENTITIES come have the numbers that ENTITIES gives them,
    /// and go in the order in which it checks.
    #[test]
    fn a_refusal_lists_the_failures_of_entities_in_their_order() {
        let entities = |rule| TxValidationError::DijkstraEntities {
            rule,
            network: None,
            accounts: vec![],
        };
        // All but CERTS, by number, with one failure of LEDGER that is checked before them.
        let mut failures: Vec<_> = ENTITIES_FAILURES[1..]
            .iter()
            .copied()
            .map(entities)
            .collect();
        failures.push(TxValidationError::StakeKeyHasNonZeroAccountBalanceDELEG { balance: 1 });
        failures.push(TxValidationError::TreasuryValueMismatch {
            supplied: 1,
            expected: 2,
        });
        let reply = encode_apply_tx_err(&TxValidationError::Multiple(failures), 7);
        let mut dec = minicbor::Decoder::new(&reply);
        dec.array().unwrap();
        dec.array().unwrap();
        dec.u8().unwrap();
        let tags = (0..dec.array().unwrap().unwrap()).map(|_| {
            let start = dec.position();
            dec.skip().unwrap();
            let failure = &reply[start..dec.position()];
            assert_eq!(failure[..2], [0x82, 1]);
            (failure[3], failure[5])
        });
        let order = [1, 6, 8, 9, 10, 11, 12, 13, 3, 5, 2, 4, 0, 7];
        let expected = [(4, 1)].into_iter().chain(order.map(|tag| (2, tag)));
        let tags: Vec<_> = tags.collect();
        // The fields of the treasury's failure are a pair of 1 and 2.
        assert_eq!(tags, expected.collect::<Vec<_>>());
    }

    /// What cardano-node 12.0.1 answers in Dijkstra to a transaction whose inputs are all spent,
    /// after the tag of `MsgRejectTx`; and Conway's answer, which has the text.
    #[test]
    fn the_refusal_of_spent_inputs_has_the_form_of_its_era() {
        let reply = |era| {
            hex::encode(encode_apply_tx_err(
                &TxValidationError::AllInputsAreSpent,
                era,
            ))
        };
        assert_eq!(reply(DIJKSTRA_ERA_ID), "818207818103");
        let text = "All inputs are spent. Transaction has probably already been included";
        assert_eq!(
            reply(CONWAY_ERA_ID),
            format!("8182068182077844{}", hex::encode(text))
        );
    }

    /// `InvalidMetadata` carries NO payload upstream — `Sum InvalidMetadata 8`
    /// with nothing after it. dugite's own error has a `labels` field, which
    /// must NOT be emitted.
    #[test]
    fn golden_invalid_metadata_has_no_payload() {
        assert_ledger_bytes(
            &TxValidationError::InvalidMetadataUTXOW,
            &[0x82, 0x01, 0x81, 0x08],
            "InvalidMetadata",
        );
    }

    #[test]
    fn golden_script_hash_set_utxow_arms() {
        for (err, tag, what) in [
            (
                TxValidationError::NativeScriptFailed {
                    script_hashes: vec![hex::encode([0x66; 28])],
                },
                4u8,
                "ScriptWitnessNotValidatingUTXOW",
            ),
            (
                TxValidationError::ExtraneousScriptWitnessesUTXOW {
                    script_hashes: vec![hex::encode([0x66; 28])],
                },
                9,
                "ExtraneousScriptWitnessesUTXOW",
            ),
            (
                TxValidationError::MalformedScriptWitnessesUTXOW {
                    script_hashes: vec![hex::encode([0x66; 28])],
                },
                16,
                "MalformedScriptWitnesses",
            ),
            (
                TxValidationError::MalformedReferenceScriptsUTXOW {
                    script_hashes: vec![hex::encode([0x66; 28])],
                },
                17,
                "MalformedReferenceScripts",
            ),
        ] {
            // [1, [tag, 258([bstr28])]]
            let mut want = vec![0x82, 0x01, 0x82, tag, 0xD9, 0x01, 0x02, 0x81, 0x58, 0x1c];
            want.extend_from_slice(&[0x66; 28]);
            assert_ledger_bytes(&err, &want, what);
        }
    }

    // ══ #1025 golden vectors ════════════════════════════════════════════
    //
    // Tags oracle-verified against cardano-ledger
    // `a88b60bdcf3248dfe5a2f9372c188c399233f479` (pinned in
    // `tests/conformance/upstream/sources.toml`): `ConwayUtxowPredFailure`
    // tags 11/12 (`Conway/Rules/Utxow.hs:84`, wraps Alonzo's tags 2/3
    // unmodified), `ConwayUtxoPredFailure` tags 10/13
    // (`Conway/Rules/Utxo.hs`), `ConwayGovPredFailure` tag 15
    // (`Conway/Rules/Gov.hs:179`).

    /// `MissingRequiredDatums (NonEmptySet DataHash) (Set DataHash)` —
    /// UTXOW tag 11. The hashes are given out of order, one of them twice:
    /// a Haskell `Set` goes out ascending, each member once.
    #[test]
    fn golden_missing_required_datums_utxow() {
        let missing = hex::encode([0x11u8; 32]);
        let provided = [0x22u8, 0x11, 0x22].map(|b| hex::encode([b; 32])).to_vec();
        let mut want = vec![0x82, 0x01, 0x83, 0x0B];
        // missing: tag(258) array(1)[bstr32]
        want.extend_from_slice(&[0xD9, 0x01, 0x02, 0x81, 0x58, 0x20]);
        want.extend_from_slice(&[0x11; 32]);
        // provided: tag(258) array(2)[bstr32, bstr32]
        want.extend_from_slice(&[0xD9, 0x01, 0x02, 0x82, 0x58, 0x20]);
        want.extend_from_slice(&[0x11; 32]);
        want.extend_from_slice(&[0x58, 0x20]);
        want.extend_from_slice(&[0x22; 32]);
        assert_ledger_bytes(
            &TxValidationError::MissingRequiredDatumsUTXOW {
                missing: vec![missing],
                provided,
            },
            &want,
            "MissingRequiredDatumsUTXOW",
        );
    }

    /// `NotAllowedSupplementalDatums (NonEmptySet DataHash) (Set DataHash)`
    /// — UTXOW tag 12.
    #[test]
    fn golden_not_allowed_supplemental_datums_utxow() {
        let hashes = |bs: [u8; 2]| bs.map(|b| hex::encode([b; 32])).to_vec();
        let mut want = vec![0x82, 0x01, 0x83, 0x0C];
        for set in [[0x33, 0x44], [0x55, 0x66]] {
            want.extend_from_slice(&[0xD9, 0x01, 0x02, 0x82]);
            for b in set {
                want.extend_from_slice(&[0x58, 0x20]);
                want.extend_from_slice(&[b; 32]);
            }
        }
        assert_ledger_bytes(
            &TxValidationError::NotAllowedSupplementalDatumsUTXOW {
                extra: hashes([0x44, 0x33]),
                allowed: hashes([0x66, 0x55]),
            },
            &want,
            "NotAllowedSupplementalDatumsUTXOW",
        );
    }

    /// `OutputBootAddrAttrsTooBig (NonEmpty (TxOut era))` — UTXO tag 10. A
    /// plain LIST (no set tag), full three-level `[1,[0,[10, list]]]`
    /// nesting since it's a `ConwayUtxoPredFailure`, not a
    /// `ConwayUtxowPredFailure`. The raw bytes stand in for "some encoded
    /// TxOut" — this test only pins the WRAPPER shape, not a real output's
    /// contents.
    #[test]
    fn golden_output_boot_addr_attrs_too_big_utxo() {
        let raw = vec![0x82u8, 0x01, 0x02];
        let want = vec![
            0x82, 0x01, // Ledger: [1, ...]
            0x82, 0x00, // Utxow: [0, ...]
            0x82, 0x0A, // Utxo: [10, list]
            0x81, // list(1)
            0x82, 0x01, 0x02, // the raw "TxOut" bytes, embedded verbatim
        ];
        assert_ledger_bytes(
            &TxValidationError::OutputBootAddrAttrsTooBigUTXO {
                outputs_raw_cbor: vec![hex::encode(&raw)],
            },
            &want,
            "OutputBootAddrAttrsTooBigUTXO",
        );
    }

    /// `ScriptsNotPaidUTxO (NonEmptyMap TxIn (TxOut era))` — UTXO tag 13. A
    /// MAP (`TxIn -> TxOut`), not array pairs.
    #[test]
    fn golden_scripts_not_paid_utxo() {
        let raw = vec![0x82u8, 0x01, 0x02];
        let mut want = vec![
            0x82, 0x01, // Ledger: [1, ...]
            0x82, 0x00, // Utxow: [0, ...]
            0x82, 0x0D, // Utxo: [13, map]
            0xA1, // map(1)
        ];
        // key: TxIn = array(2)[bstr32, u32]
        want.extend_from_slice(&[0x82, 0x58, 0x20]);
        want.extend_from_slice(&[0x44; 32]);
        want.push(0x00);
        // value: raw TxOut bytes, embedded verbatim
        want.extend_from_slice(&raw);
        assert_ledger_bytes(
            &TxValidationError::ScriptsNotPaidUTxOUTXO {
                inputs_outputs: vec![(
                    format!("{}#0", hex::encode([0x44u8; 32])),
                    hex::encode(&raw),
                )],
            },
            &want,
            "ScriptsNotPaidUTxOUTXO",
        );
    }

    /// `BabbageOutputTooSmallUTxO (NonEmpty (TxOut era, Coin))` — Conway
    /// UTXO tag 21. A LIST of `array(2)[txout, min_coin]` pairs — neither a
    /// set nor a map, unlike its UTXO-tag-13/10 neighbors above.
    #[test]
    fn golden_babbage_output_too_small_utxo() {
        let raw = vec![0x82u8, 0x01, 0x02];
        let mut want = vec![
            0x82, 0x01, // Ledger: [1, ...]
            0x82, 0x00, // Utxow: [0, ...]
            0x82, 0x15, // Utxo: [21, list]  (0x15 = 21)
            0x81, // list(1)
            0x82, // pair: array(2)
        ];
        want.extend_from_slice(&raw); // the raw "TxOut" bytes, embedded verbatim
        want.extend_from_slice(&[0x1A, 0x00, 0x0F, 0x42, 0x40]); // min_coin = 1_000_000
        assert_ledger_bytes(
            &TxValidationError::BabbageOutputTooSmallUTxO {
                outputs: vec![(hex::encode(&raw), 1_000_000)],
            },
            &want,
            "BabbageOutputTooSmallUTxO",
        );
    }

    /// Multiple offending outputs aggregate into ONE `NonEmpty` list —
    /// mirroring Haskell's per-tx (not per-output) predicate failure.
    #[test]
    fn golden_babbage_output_too_small_utxo_aggregates_multiple_outputs() {
        let raw_a = vec![0x82u8, 0x0A, 0x0B];
        let raw_b = vec![0x82u8, 0x0C, 0x0D];
        let mut want = vec![
            0x82, 0x01, 0x82, 0x00, 0x82, 0x15, // Ledger/Utxow/Utxo[21]
            0x82, // list(2)
            0x82, // pair 1: array(2)
        ];
        want.extend_from_slice(&raw_a);
        want.push(0x01); // min_coin = 1
        want.push(0x82); // pair 2: array(2)
        want.extend_from_slice(&raw_b);
        want.push(0x02); // min_coin = 2
        assert_ledger_bytes(
            &TxValidationError::BabbageOutputTooSmallUTxO {
                outputs: vec![(hex::encode(&raw_a), 1), (hex::encode(&raw_b), 2)],
            },
            &want,
            "BabbageOutputTooSmallUTxO (multiple outputs)",
        );
    }

    /// `CollectErrors [BadTranslation (BabbageContextError ByronTxOutInContext src)]`.
    /// Bytes derived by hand from the quoted `Sum C n` tags (see the encoder),
    /// not from the encoder: Ledger 1 / Utxow 0 / Utxo 0 (UtxosFailure) /
    /// CollectErrors 1 / BadTranslation 3 / BabbageContextError 8 /
    /// ByronTxOutInContext 0 / TxOutFromInput 0 or TxOutFromOutput 1.
    #[test]
    fn golden_byron_tx_out_in_context() {
        let mut want = vec![
            0x82, 0x01, // Ledger [1, ..]  (ConwayUtxowFailure)
            0x82, 0x00, // Utxow  [0, ..]  (UtxoFailure)
            0x82, 0x00, // Utxo   [0, ..]  (UtxosFailure)
            0x82, 0x01, // Utxos  [1, ..]  (CollectErrors)
            0x81, // NonEmpty list(1)
            0x82, 0x03, // BadTranslation [3, ..]
            0x82, 0x08, // ConwayContextError.BabbageContextError [8, ..]
            0x82, 0x00, // ByronTxOutInContext [0, ..]
            0x82, 0x00, // TxOutFromInput [0, ..]
            0x82, // TxIn array(2)
            0x58, 0x20, // bstr(32)
        ];
        want.extend_from_slice(&[0xAB; 32]);
        want.push(0x07); // index 7
        assert_ledger_bytes(
            &TxValidationError::ByronTxOutInContext {
                source: crate::ContextTxOutSource::FromInput {
                    tx_id: [0xAB; 32],
                    index: 7,
                },
            },
            &want,
            "ByronTxOutInContext (TxOutFromInput)",
        );

        let want = vec![
            0x82, 0x01, 0x82, 0x00, 0x82, 0x00, 0x82, 0x01, 0x81, 0x82, 0x03, 0x82, 0x08, 0x82,
            0x00, // .. ByronTxOutInContext
            0x82, 0x01, 0x02, // TxOutFromOutput [1, 2]
        ];
        assert_ledger_bytes(
            &TxValidationError::ByronTxOutInContext {
                source: crate::ContextTxOutSource::FromOutput { index: 2 },
            },
            &want,
            "ByronTxOutInContext (TxOutFromOutput)",
        );
    }

    /// `OutputTooBigUTxO (NonEmpty (Int, Int, TxOut era))` - Conway UTXO tag 11:
    /// a LIST of `array(3)[actualSize, maxValSize, txOut]`.
    #[test]
    fn golden_output_too_big_utxo() {
        let raw_a = vec![0x82u8, 0x0A, 0x0B];
        let raw_b = vec![0x82u8, 0x0C, 0x0D];
        let mut want = vec![
            0x82, 0x01, 0x82, 0x00, 0x82, 0x0B, // Ledger / Utxow / Utxo[11]
            0x82, // list(2)
            0x83, 0x05, 0x01, // triple 1: actual = 5, max = 1
        ];
        want.extend_from_slice(&raw_a);
        want.extend_from_slice(&[0x83, 0x09, 0x01]); // triple 2: actual = 9, max = 1
        want.extend_from_slice(&raw_b);
        assert_ledger_bytes(
            &TxValidationError::OutputTooBigUTxO {
                outputs: vec![(5, 1, hex::encode(&raw_a)), (9, 1, hex::encode(&raw_b))],
            },
            &want,
            "OutputTooBigUTxO",
        );
    }

    /// Malformed output hex must fall back to the generic mempool failure
    /// rather than emit a wrong-shaped typed frame.
    #[test]
    fn golden_babbage_output_too_small_utxo_falls_back_on_malformed_hex() {
        let got = ledger_failure_bytes(&TxValidationError::BabbageOutputTooSmallUTxO {
            outputs: vec![("not-hex".to_string(), 1_000_000)],
        });
        // ConwayMempoolFailure: [7, text]
        assert_eq!(got[0], 0x82);
        assert_eq!(got[1], 0x07);
    }

    /// `ZeroTreasuryWithdrawals (GovAction era)` — GOV tag 15. The field is
    /// the WHOLE `GovAction`, which for `TreasuryWithdrawals` is itself
    /// `array(3)[2, {account: coin}, opt_policy_hash]` — this is a `GovAction`
    /// nested one level inside the `ConwayGovPredFailure` payload, not a
    /// bespoke shape.
    #[test]
    fn golden_zero_treasury_withdrawals_gov() {
        let account = hex::encode([0x55u8; 29]);
        let want = vec![
            0x82, 0x03, // Ledger: [3, ...] (ConwayGovFailure)
            0x82, 0x0F, // GovPredFailure: [15, GovAction]
            0x83, 0x02, // GovAction: [2, ...] (TreasuryWithdrawals)
            0xA1, // withdrawals map(1)
            0x58, 0x1D, // bstr(29)
            0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55,
            0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55, 0x55,
            0x55, // 29 bytes
            0x1A, 0x00, 0x0F, 0x42, 0x40, // 1_000_000 as u32-width uint
            0xF6, // policy_hash = null (SNothing)
        ];
        assert_ledger_bytes(
            &TxValidationError::ZeroTreasuryWithdrawalsGOV {
                withdrawals: vec![(account, 1_000_000)],
                policy_hash: None,
            },
            &want,
            "ZeroTreasuryWithdrawalsGOV",
        );
    }

    /// A malformed payload (odd-length hex) must fall back to the generic
    /// mempool failure rather than emit a wrong-shaped typed frame — same
    /// safety net every other arm in this file relies on
    /// (`partial_fallback`).
    #[test]
    fn golden_missing_required_datums_utxow_falls_back_on_malformed_hex() {
        let got = ledger_failure_bytes(&TxValidationError::MissingRequiredDatumsUTXOW {
            missing: vec!["not-hex".to_string()],
            provided: vec![],
        });
        // ConwayMempoolFailure: [7, text]
        assert_eq!(got[0], 0x82);
        assert_eq!(got[1], 0x07);
    }

    /// `encodeSet` uses `variableListLenEncoding`: definite up to 23 elements,
    /// INDEFINITE above. Predicate-failure payloads are usually small, but
    /// "usually" is not a bound — a tx can carry more than 23 extraneous
    /// witnesses, and at 24 the header must change shape.
    #[test]
    fn golden_set_crosses_the_23_element_threshold() {
        let mk = |n: usize| TxValidationError::MalformedScriptWitnessesUTXOW {
            script_hashes: (0..n).map(|i| hex::encode([i as u8; 28])).collect(),
        };

        let at23 = ledger_failure_bytes(&mk(23));
        // 258( array(23) ) -> d9 0102 97
        assert_eq!(
            &at23[4..8],
            &[0xD9, 0x01, 0x02, 0x97],
            "23 elements must use a DEFINITE header"
        );

        let at24 = ledger_failure_bytes(&mk(24));
        // 258( indefinite array ) -> d9 0102 9f ... ff
        assert_eq!(
            &at24[4..8],
            &[0xD9, 0x01, 0x02, 0x9F],
            "24 elements must switch to the INDEFINITE header"
        );
        assert_eq!(
            *at24.last().unwrap(),
            0xFF,
            "an indefinite array must be terminated by a break"
        );
    }

    /// `ExtraRedeemers` is `[PlutusPurpose AsIx]` — a plain LIST, with no set
    /// tag. Emitting 258(...) here would be a decode failure upstream.
    #[test]
    fn golden_extra_redeemers_is_a_list_not_a_set() {
        let want = vec![0x82, 0x01, 0x82, 0x0F, 0x81, 0x82, 0x01, 0x03];
        assert_ledger_bytes(
            &TxValidationError::ExtraRedeemersUTXOW {
                purposes: vec![(1, 3)],
            },
            &want,
            "ExtraRedeemers",
        );
    }

    #[test]
    fn golden_unspendable_utxo_no_datum_hash_is_a_txin_set() {
        let mut want = vec![
            0x82, 0x01, 0x82, 0x0E, 0xD9, 0x01, 0x02, 0x81, 0x82, 0x58, 0x20,
        ];
        want.extend_from_slice(&[0x77; 32]);
        want.push(0x05);
        assert_ledger_bytes(
            &TxValidationError::UnspendableUTxONoDatumHashUTXOW {
                inputs: vec![format!("{}#5", hex::encode([0x77; 32]))],
            },
            &want,
            "UnspendableUTxONoDatumHash",
        );
    }

    /// `ConwayWdrlNotDelegatedToDRep (NonEmpty (KeyHash Staking))` — bare
    /// bstr(28) elements in a plain list. NOT `Credential`, so no
    /// discriminator array, and NOT a set, so no tag 258.
    #[test]
    fn golden_wdrl_not_delegated_to_drep_is_a_bare_key_hash_list() {
        let mut want = vec![0x82, 0x04, 0x81, 0x58, 0x1c];
        want.extend_from_slice(&[0x88; 28]);
        assert_ledger_bytes(
            &TxValidationError::WdrlNotDelegatedToDRep {
                key_hashes: vec![hex::encode([0x88; 28])],
            },
            &want,
            "ConwayWdrlNotDelegatedToDRep",
        );
    }

    /// `ConwayTreasuryValueMismatch` is BOTH flattened and SWAPPED —
    /// `Sum (… . unswapMismatch) 5 !> ToGroup (swapMismatch mm)`, which
    /// upstream annotates "The serialisation order is in reverse".
    #[test]
    fn golden_treasury_value_mismatch_is_flattened_and_swapped() {
        assert_ledger_bytes(
            &TxValidationError::TreasuryValueMismatch {
                supplied: 1,
                expected: 2,
            },
            // [5, expected, supplied] — NOT [5, supplied, expected]
            &[0x83, 0x05, 0x02, 0x01],
            "ConwayTreasuryValueMismatch",
        );
    }

    /// `NonEmptyMap` derives its `EncCBOR` newtype-wise from `Map`, so
    /// `encodeMap`: no set tag, same 23-element threshold.
    #[test]
    fn golden_expiration_epoch_too_small_is_a_map() {
        let mut want = vec![0x82, 0x03, 0x82, 0x07, 0xA1, 0x82, 0x00, 0x58, 0x1c];
        want.extend_from_slice(&[0x99; 28]);
        want.extend_from_slice(&[0x18, 0x64]); // epoch 100
        assert_ledger_bytes(
            &TxValidationError::ExpirationEpochTooSmall {
                members: vec![(typed_cred(0x99, false), 100)],
            },
            &want,
            "ExpirationEpochTooSmall",
        );
    }

    /// `NonEmptySet` derives newtype-wise from `Set`, so it DOES carry tag 258
    /// — unlike `NonEmpty`, which does not.
    #[test]
    fn golden_conflicting_committee_update_is_a_tagged_set() {
        let mut want = vec![
            0x82, 0x03, 0x82, 0x06, 0xD9, 0x01, 0x02, 0x81, 0x82, 0x00, 0x58, 0x1c,
        ];
        want.extend_from_slice(&[0xAB; 28]);
        assert_ledger_bytes(
            &TxValidationError::ConflictingCommitteeUpdate {
                credentials: vec![typed_cred(0xAB, false)],
            },
            &want,
            "ConflictingCommitteeUpdate",
        );
    }

    /// `TreasuryWithdrawalReturnAccountsDoNotExist (NonEmpty AccountAddress)`
    /// — a plain list of account-address BYTE STRINGS, no set tag.
    #[test]
    fn golden_treasury_withdrawal_return_accounts_is_an_untagged_list() {
        let acct = format!("e0{}", hex::encode([0x01; 28]));
        let mut want = vec![0x82, 0x03, 0x82, 0x11, 0x81, 0x58, 0x1d, 0xe0];
        want.extend_from_slice(&[0x01; 28]);
        assert_ledger_bytes(
            &TxValidationError::TreasuryWithdrawalReturnAccountsDoNotExist {
                accounts: vec![acct],
            },
            &want,
            "TreasuryWithdrawalReturnAccountsDoNotExist",
        );
    }

    /// Two `StrictMaybe ScriptHash`: `array(0)` for SNothing, `array(1)[x]`
    /// for SJust.
    #[test]
    fn golden_invalid_guardrails_script_hash_uses_strict_maybe() {
        let mut want = vec![0x82, 0x03, 0x83, 0x0B, 0x81, 0x58, 0x1c];
        want.extend_from_slice(&[0xCD; 28]);
        want.push(0x80); // SNothing
        assert_ledger_bytes(
            &TxValidationError::InvalidGuardrailsScriptHash {
                got: Some(hex::encode([0xCD; 28])),
                expected: None,
            },
            &want,
            "InvalidGuardrailsScriptHash",
        );
    }

    /// `ConflictingMetadataHash` is `ToGroup mm` — flattened, arity 3 — and
    /// the DECLARED hash comes first: `Mismatch { mismatchSupplied = mdh,
    /// mismatchExpected = hashTxAuxData md' }`.
    #[test]
    fn golden_conflicting_metadata_hash_is_flattened_declared_first() {
        let mut want = vec![0x82, 0x01, 0x83, 0x07, 0x58, 0x20];
        want.extend_from_slice(&[0xA1; 32]);
        want.extend_from_slice(&[0x58, 0x20]);
        want.extend_from_slice(&[0xB2; 32]);
        assert_ledger_bytes(
            &TxValidationError::ConflictingMetadataHashUTXOW {
                supplied: hex::encode([0xA1; 32]),
                expected: hex::encode([0xB2; 32]),
            },
            &want,
            "ConflictingMetadataHash",
        );
    }

    /// `WrongNetwork Network (Set Addr)` — the EXPECTED network then the set
    /// of offending addresses. There is no "actual network" field on this
    /// wire, and the set carries EVERY offender, not just the first.
    #[test]
    fn golden_wrong_network_in_output_carries_the_whole_address_set() {
        let a1 = vec![0x01u8; 29];
        let a2 = vec![0x02u8; 29];
        // [1, [0, [7, network, 258([addr, addr])]]]
        let mut want = vec![
            0x82, 0x01, 0x82, 0x00, 0x83, 0x07, 0x01, 0xD9, 0x01, 0x02, 0x82,
        ];
        want.extend_from_slice(&[0x58, 0x1d]);
        want.extend_from_slice(&a1);
        want.extend_from_slice(&[0x58, 0x1d]);
        want.extend_from_slice(&a2);
        assert_ledger_bytes(
            &TxValidationError::WrongNetworkInOutput {
                expected: 1,
                addresses: vec![hex::encode(&a1), hex::encode(&a2)],
            },
            &want,
            "WrongNetwork",
        );
    }

    /// `WrongNetworkInTxBody` is Conway UTXO tag 16, `ToGroup (swapMismatch
    /// mm)`: flattened, arity 3, the ledger's (expected) network FIRST and the
    /// body's (supplied) network second.
    #[test]
    fn golden_wrong_network_in_tx_body_is_utxo_tag_16_expected_first() {
        // Preprod ledger (0), body declares mainnet (1):
        // [1, [0, [16, 0, 1]]]
        assert_ledger_bytes(
            &TxValidationError::WrongNetworkInTxBody {
                expected: 0,
                supplied: 1,
            },
            &[0x82, 0x01, 0x82, 0x00, 0x83, 0x10, 0x00, 0x01],
            "WrongNetworkInTxBody",
        );
    }

    #[test]
    fn golden_wrong_network_withdrawal_is_utxo_tag_8() {
        let acct = vec![0xE0u8; 29];
        let mut want = vec![
            0x82, 0x01, 0x82, 0x00, 0x83, 0x08, 0x00, 0xD9, 0x01, 0x02, 0x81,
        ];
        want.extend_from_slice(&[0x58, 0x1d]);
        want.extend_from_slice(&acct);
        assert_ledger_bytes(
            &TxValidationError::WrongNetworkWithdrawal {
                expected: 0,
                accounts: vec![hex::encode(&acct)],
            },
            &want,
            "WrongNetworkWithdrawal",
        );
    }

    /// **The PV inversion (#978's shape, acceptance criterion 4).**
    ///
    /// `hardforkConwayDELEGIncorrectDepositsAndRefunds pv = pvMajor pv > 10`.
    /// Below PV 11 an incorrect stake-key deposit OR refund is
    /// `IncorrectDepositDELEG Coin` — DELEG tag **1**, one field, no
    /// `Mismatch`. From PV 11 they split into tags 7 and 8, each carrying a
    /// full `Mismatch`.
    ///
    /// Every real network runs PV 10 today, so an implementation carrying only
    /// tags 7/8 would have the reachable case degrade to a generic failure
    /// while the implemented arms sat dead — which is precisely what #978
    /// found in the withdrawal path.
    #[test]
    fn golden_deleg_deposit_is_tag_1_pre_pv11_and_tag_7_after() {
        // PV<=10: [1, supplied] — no Mismatch.
        let mut want = deleg_prefix();
        want.extend_from_slice(&[0x82, 0x01, 0x18, 0x64]);
        assert_ledger_bytes(
            &TxValidationError::IncorrectDepositDELEG { supplied: 100 },
            &want,
            "IncorrectDepositDELEG (PV<=10)",
        );

        // PV>=11: [7, [supplied, expected]] — nested Mismatch.
        let mut want = deleg_prefix();
        want.extend_from_slice(&[0x82, 0x07, 0x82, 0x18, 0x64, 0x18, 0xC8]);
        assert_ledger_bytes(
            &TxValidationError::DepositIncorrectDELEG {
                supplied: 100,
                expected: 200,
            },
            &want,
            "DepositIncorrectDELEG (PV>=11)",
        );
    }

    /// A payload that cannot be encoded faithfully must fall back to the
    /// generic failure rather than emit a typed frame with a wrong or empty
    /// body — the latter reaches cardano-cli as `DeserialiseFailure`, which is
    /// strictly less useful than the generic error it replaced.
    #[test]
    fn malformed_payloads_fall_back_instead_of_emitting_a_broken_frame() {
        for err in [
            TxValidationError::StakeKeyRegisteredDELEG {
                credential: "not-hex".into(),
            },
            TxValidationError::DelegateeStakePoolNotRegisteredDELEG {
                pool_id: hex::encode([0u8; 31]),
            },
            TxValidationError::MalformedScriptWitnessesUTXOW {
                script_hashes: vec![],
            },
            TxValidationError::WdrlNotDelegatedToDRep { key_hashes: vec![] },
            TxValidationError::VrfKeyHashAlreadyRegisteredPOOL {
                pool_id: hex::encode([0x44; 28]),
                vrf_key_hash: hex::encode([0x55; 28]), // must be 32
            },
        ] {
            let got = ledger_failure_bytes(&err);
            assert_eq!(
                got[0..2],
                [0x82, 0x07],
                "{err:?} must fall back to ConwayMempoolFailure (Ledger tag 7)"
            );
        }
    }

    /// GOLDEN: a withdrawal from an account that is missing or wrong-network encodes as
    /// `[8, {account => coin}]` — Ledger tag 8 (`ConwayWithdrawalsMissingAccounts`) —
    /// at EVERY protocol version, and a wrong amount as Ledger tag 9, never as the
    /// `ConwayCertsFailure` / `WithdrawalsNotInRewardsCERTS` (CERTS tag 0), which
    /// cardano-cli 11.7 cannot decode ("not a valid key: 0"). At cardano-ledger
    /// 95b369053f `Conway/Rules/Certs.hs` has no withdrawal predicate and
    /// `Conway/Rules/Ledger.hs:397-398` runs `testIncompleteAndMissingWithdrawals`
    /// with no protocol-version gate.
    #[test]
    fn withdrawal_failures_are_ledger_tags_8_and_9_not_certs_tag_0() {
        let acct = "e0".to_string() + &"11".repeat(28);
        let err = TxValidationError::WithdrawalsMissingAccounts {
            missing: vec![(acct.clone(), 1_107_046_523)],
        };
        let got = ledger_failure_bytes(&err);
        let mut dec = Decoder::new(&got);
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 8, "Ledger tag 8");
        assert_eq!(dec.map().unwrap(), Some(1));
        assert_eq!(dec.bytes().unwrap().len(), 29);
        assert_eq!(dec.u64().unwrap(), 1_107_046_523);

        let err = TxValidationError::IncompleteWithdrawals {
            mismatches: vec![(acct, 5, 7)],
        };
        let got = ledger_failure_bytes(&err);
        let mut dec = Decoder::new(&got);
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 9, "Ledger tag 9");
    }

    // ── Parsing tests ──

    #[test]
    fn test_parse_tx_input_valid() {
        let hash_hex = "a".repeat(64); // 32 bytes of 0xaa
        let input = format!("{hash_hex}#42");
        let (hash, idx) = parse_tx_input(&input).unwrap();
        assert_eq!(idx, 42);
        assert_eq!(hash, [0xaa; 32]);
    }

    #[test]
    fn test_parse_tx_input_invalid_no_hash() {
        assert!(parse_tx_input("#3").is_none());
    }

    #[test]
    fn test_parse_tx_input_invalid_no_index() {
        let hash_hex = "a".repeat(64);
        assert!(parse_tx_input(&hash_hex).is_none());
    }

    #[test]
    fn test_parse_tx_input_invalid_index() {
        let hash_hex = "a".repeat(64);
        let input = format!("{hash_hex}#abc");
        assert!(parse_tx_input(&input).is_none());
    }

    #[test]
    fn test_parse_tx_input_wrong_hash_length() {
        let input = "abcd#0"; // 2 bytes, not 32
        assert!(parse_tx_input(input).is_none());
    }

    #[test]
    fn test_parse_hex_bytes_valid() {
        let bytes = parse_hex_bytes("deadbeef").unwrap();
        assert_eq!(bytes, vec![0xde, 0xad, 0xbe, 0xef]);
    }

    #[test]
    fn test_parse_hex_bytes_odd_length() {
        assert!(parse_hex_bytes("abc").is_none());
    }

    #[test]
    fn test_parse_hex_bytes_invalid_chars() {
        assert!(parse_hex_bytes("zzzz").is_none());
    }

    // ── Encoding tests ──

    #[test]
    fn test_encode_no_inputs() {
        let err = TxValidationError::NoInputs;
        let bytes = encode_apply_tx_err(&err, 6);
        let (era_id, n_failures) = decode_outer(&bytes);
        assert_eq!(era_id, 6);
        assert_eq!(n_failures, 1);

        // Navigate into the failure
        let mut dec = Decoder::new(&bytes);
        dec.array().unwrap(); // outer [[...]]
        dec.array().unwrap(); // [era_id, [...]]
        dec.u16().unwrap(); // era_id
        dec.array().unwrap(); // failures array

        let ledger_tag = decode_ledger_tag(&mut dec);
        assert_eq!(ledger_tag, 1, "ConwayUtxowFailure");

        let utxow_tag = decode_utxow_tag(&mut dec);
        assert_eq!(utxow_tag, 0, "UtxoFailure");

        let utxo_tag = decode_utxo_tag(&mut dec);
        assert_eq!(utxo_tag, 4, "InputSetEmptyUTxO");
    }

    #[test]
    fn test_encode_fee_too_small() {
        let err = TxValidationError::FeeTooSmall {
            minimum: 200_000,
            actual: 170_000,
        };
        let bytes = encode_apply_tx_err(&err, 6);
        let (era_id, n_failures) = decode_outer(&bytes);
        assert_eq!(era_id, 6);
        assert_eq!(n_failures, 1);

        let mut dec = Decoder::new(&bytes);
        dec.array().unwrap();
        dec.array().unwrap();
        dec.u16().unwrap();
        dec.array().unwrap();

        assert_eq!(decode_ledger_tag(&mut dec), 1);
        assert_eq!(decode_utxow_tag(&mut dec), 0);

        // ConwayUtxoPredFailure: array(3)[5, min_fee, actual_fee]
        let arr_len = dec.array().unwrap().unwrap();
        assert_eq!(arr_len, 3);
        let tag = dec.u8().unwrap();
        assert_eq!(tag, 5, "FeeTooSmallUTxO");
        let min_fee = dec.u64().unwrap();
        let actual_fee = dec.u64().unwrap();
        assert_eq!(min_fee, 200_000, "minimum fee first (swapped)");
        assert_eq!(actual_fee, 170_000, "actual fee second");
    }

    #[test]
    fn test_encode_value_not_conserved() {
        let err = TxValidationError::ValueNotConserved {
            inputs: 5_000_000,
            outputs: 4_500_000,
            fee: 200_000,
            consumed: dugite_primitives::value::WideValue {
                coin: 5_000_000,
                multi_asset: Default::default(),
            },
            // outputs + fee + a 300_000 deposit: the deposit is part of `produced`
            produced: dugite_primitives::value::WideValue {
                coin: 5_000_000 - 100_000,
                multi_asset: Default::default(),
            },
        };
        let bytes = encode_apply_tx_err(&err, 6);

        let mut dec = Decoder::new(&bytes);
        dec.array().unwrap();
        dec.array().unwrap();
        dec.u16().unwrap();
        dec.array().unwrap();

        assert_eq!(decode_ledger_tag(&mut dec), 1);
        assert_eq!(decode_utxow_tag(&mut dec), 0);

        let arr_len = dec.array().unwrap().unwrap();
        assert_eq!(arr_len, 3);
        let tag = dec.u8().unwrap();
        assert_eq!(tag, 6, "ValueNotConservedUTxO");
        let consumed = dec.u64().unwrap();
        let produced = dec.u64().unwrap();
        assert_eq!(consumed, 5_000_000, "consumed = inputs");
        assert_eq!(produced, 4_900_000, "produced is the whole produced Value");
    }

    #[test]
    fn test_encode_tx_too_large() {
        let err = TxValidationError::TxTooLarge {
            maximum: 16_384,
            actual: 20_000,
        };
        let bytes = encode_apply_tx_err(&err, 6);

        let mut dec = Decoder::new(&bytes);
        dec.array().unwrap();
        dec.array().unwrap();
        dec.u16().unwrap();
        dec.array().unwrap();
        assert_eq!(decode_ledger_tag(&mut dec), 1);
        assert_eq!(decode_utxow_tag(&mut dec), 0);

        let arr_len = dec.array().unwrap().unwrap();
        assert_eq!(arr_len, 3);
        let tag = dec.u8().unwrap();
        assert_eq!(tag, 3, "MaxTxSizeUTxO");
        let supplied = dec.u64().unwrap();
        let expected = dec.u64().unwrap();
        assert_eq!(supplied, 20_000, "actual (supplied) first");
        assert_eq!(expected, 16_384, "maximum (expected) second");
    }

    /// cardano-node's bytes for `OutsideValidityIntervalUTxO`: always the tx's two bounds,
    /// whichever was violated, then the slot.
    #[test]
    fn outside_validity_interval_carries_both_bounds() {
        let utxo_failure = |invalid_before, invalid_hereafter| {
            let bytes = encode_apply_tx_err(
                &TxValidationError::OutsideValidityInterval {
                    invalid_before,
                    invalid_hereafter,
                    current_slot: 300,
                },
                6,
            );
            let mut dec = Decoder::new(&bytes);
            dec.array().unwrap();
            dec.array().unwrap();
            dec.u16().unwrap();
            dec.array().unwrap();
            assert_eq!(decode_ledger_tag(&mut dec), 1);
            assert_eq!(decode_utxow_tag(&mut dec), 0);
            hex::encode(&bytes[dec.position()..])
        };
        // [2, [[100], [200]], 300]
        assert_eq!(
            utxo_failure(Some(100), Some(200)),
            "8302828118648118c819012c"
        );
        // [2, [[], [200]], 300]
        assert_eq!(utxo_failure(None, Some(200)), "830282808118c819012c");
        // [2, [[400], []], 300]
        assert_eq!(utxo_failure(Some(400), None), "830282811901908019012c");
    }

    #[test]
    fn test_encode_bad_inputs() {
        let hash_hex = "ab".repeat(32); // 32 bytes
        let input = format!("{hash_hex}#7");
        let err = TxValidationError::BadInputsUTxO {
            inputs: vec![input],
        };
        let bytes = encode_apply_tx_err(&err, 6);

        let mut dec = Decoder::new(&bytes);
        dec.array().unwrap();
        dec.array().unwrap();
        dec.u16().unwrap();
        dec.array().unwrap();
        assert_eq!(decode_ledger_tag(&mut dec), 1);
        assert_eq!(decode_utxow_tag(&mut dec), 0);

        let arr_len = dec.array().unwrap().unwrap();
        assert_eq!(arr_len, 2);
        let tag = dec.u8().unwrap();
        assert_eq!(tag, 1, "BadInputsUTxO");

        // tag(258) followed by array(1)[ [hash, idx] ]
        let cbor_tag = dec.tag().unwrap();
        assert_eq!(cbor_tag.as_u64(), 258);
        let set_len = dec.array().unwrap().unwrap();
        assert_eq!(set_len, 1);
        let txin_len = dec.array().unwrap().unwrap();
        assert_eq!(txin_len, 2);
        let tx_hash = dec.bytes().unwrap();
        assert_eq!(tx_hash, vec![0xab; 32]);
        let tx_ix = dec.u32().unwrap();
        assert_eq!(tx_ix, 7);
    }

    // ── BadInputsUTxO golden wire bytes ──────────────────────────────────────
    //
    // The expected bytes below are DERIVED from the encoder rules, not captured from
    // a Haskell node (no cardano-node was run for this test):
    //
    //   ApplyTxErr  = array(1) [ array(2) [ era_id, array(n) [ failure.. ] ] ]
    //   failure     = ConwayLedgerPredFailure ConwayUtxowFailure (tag 1)
    //                   -> ConwayUtxowPredFailure UtxoFailure (tag 0)
    //                   -> ConwayUtxoPredFailure BadInputsUTxO (tag 1) set
    //                 i.e. 82 01 | 82 00 | 82 01 | set
    //   set         = `encodeSet` at PV >= 9 (Binary/Encoding/Encoder.hs:479-489):
    //                 tag(258) = d9 0102, then `variableListLenEncoding`
    //                 (definite array up to 23 members, indefinite 9f..ff above)
    //   TxIn        = array(2) [ bytes(32) (58 20 ..), index ]; `Set TxIn` order is
    //                 TxId bytes, then index.
    // The failure constructor tag 1 is Conway/Rules/Utxo.hs:327.

    /// `81 82 <era 06> 81` + `82 01 82 00 82 01` (UTXOW -> UTXO -> BadInputsUTxO).
    const BAD_INPUTS_PREFIX: &str = "81820681820182008201";

    fn txin_str(byte: u8, ix: u32) -> String {
        format!("{}#{ix}", hex::encode([byte; 32]))
    }

    /// One `TxIn` as the wire carries it: `82 5820 <32 bytes> <ix as 1-byte uint>`.
    fn txin_wire(byte: u8, ix: u8) -> String {
        assert!(ix < 24, "single-byte uint form only");
        format!("825820{}{:02x}", hex::encode([byte; 32]), ix)
    }

    /// Several missing spend inputs: ONE failure, members in `(TxId, index)` order
    /// whatever order the producer listed them in.
    #[test]
    fn golden_bad_inputs_several_missing_inputs_one_sorted_set() {
        let bytes = encode_apply_tx_err(
            &TxValidationError::BadInputsUTxO {
                inputs: vec![txin_str(0x90, 1), txin_str(0x20, 7), txin_str(0x90, 0)],
            },
            6,
        );
        let expected = format!(
            "{BAD_INPUTS_PREFIX}d9010283{}{}{}",
            txin_wire(0x20, 7),
            txin_wire(0x90, 0),
            txin_wire(0x90, 1)
        );
        assert_eq!(hex::encode(&bytes), expected);
    }

    /// A missing REFERENCE input rides the same failure (a one-member set).
    #[test]
    fn golden_bad_inputs_missing_reference_input() {
        let bytes = encode_apply_tx_err(
            &TxValidationError::BadInputsUTxO {
                inputs: vec![txin_str(0x66, 2)],
            },
            6,
        );
        let expected = format!("{BAD_INPUTS_PREFIX}d9010281{}", txin_wire(0x66, 2));
        assert_eq!(hex::encode(&bytes), expected);
    }

    /// An input that is both spent and collateral reaches the encoder twice; a
    /// `Set` holds it once.
    #[test]
    fn golden_bad_inputs_spend_and_collateral_input_listed_once() {
        let bytes = encode_apply_tx_err(
            &TxValidationError::BadInputsUTxO {
                inputs: vec![txin_str(0x50, 0), txin_str(0x50, 0)],
            },
            6,
        );
        let expected = format!("{BAD_INPUTS_PREFIX}d9010281{}", txin_wire(0x50, 0));
        assert_eq!(hex::encode(&bytes), expected);
    }

    /// `variableListLenEncoding`: a set of 24 members is an INDEFINITE array
    /// (`9f .. ff`), 23 is still definite (`97`).
    #[test]
    fn golden_bad_inputs_set_length_threshold() {
        let members = |n: u8| -> Vec<String> { (0..n).map(|i| txin_str(i, 0)).collect() };
        let wire = |n: u8| -> String { (0..n).map(|i| txin_wire(i, 0)).collect() };

        let bytes = encode_apply_tx_err(
            &TxValidationError::BadInputsUTxO {
                inputs: members(23),
            },
            6,
        );
        assert_eq!(
            hex::encode(&bytes),
            format!("{BAD_INPUTS_PREFIX}d9010297{}", wire(23))
        );

        let bytes = encode_apply_tx_err(
            &TxValidationError::BadInputsUTxO {
                inputs: members(24),
            },
            6,
        );
        assert_eq!(
            hex::encode(&bytes),
            format!("{BAD_INPUTS_PREFIX}d901029f{}ff", wire(24))
        );
    }

    /// A set that cannot be encoded faithfully degrades to the generic failure
    /// rather than a malformed `BadInputsUTxO`.
    #[test]
    fn bad_inputs_unparseable_or_empty_falls_back() {
        for inputs in [vec![], vec!["not-an-input".to_string()]] {
            let bytes = encode_apply_tx_err(&TxValidationError::BadInputsUTxO { inputs }, 6);
            assert!(
                !hex::encode(&bytes).starts_with(&format!("{BAD_INPUTS_PREFIX}d90102")),
                "must fall back, got {}",
                hex::encode(&bytes)
            );
        }
    }

    #[test]
    fn test_encode_missing_vkey_witness() {
        let credential_hex = "cd".repeat(28); // 28-byte keyhash
        let err = TxValidationError::MissingInputWitness {
            credential: credential_hex,
        };
        let bytes = encode_apply_tx_err(&err, 6);

        let mut dec = Decoder::new(&bytes);
        dec.array().unwrap();
        dec.array().unwrap();
        dec.u16().unwrap();
        dec.array().unwrap();

        // Ledger tag 1: ConwayUtxowFailure
        assert_eq!(decode_ledger_tag(&mut dec), 1);

        // Utxow tag 2: MissingVKeyWitnessesUTXOW (NOT Utxo tag 0)
        let arr_len = dec.array().unwrap().unwrap();
        assert_eq!(arr_len, 2);
        let utxow_tag = dec.u8().unwrap();
        assert_eq!(utxow_tag, 2, "MissingVKeyWitnessesUTXOW");

        // tag(258) set of keyhash bytes
        let cbor_tag = dec.tag().unwrap();
        assert_eq!(cbor_tag.as_u64(), 258);
        let set_len = dec.array().unwrap().unwrap();
        assert_eq!(set_len, 1);
        let keyhash = dec.bytes().unwrap();
        assert_eq!(keyhash, vec![0xcd; 28]);
    }

    #[test]
    fn test_encode_too_many_collateral_inputs() {
        let err = TxValidationError::TooManyCollateralInputs { max: 3, actual: 5 };
        let bytes = encode_apply_tx_err(&err, 6);

        let mut dec = Decoder::new(&bytes);
        dec.array().unwrap();
        dec.array().unwrap();
        dec.u16().unwrap();
        dec.array().unwrap();
        assert_eq!(decode_ledger_tag(&mut dec), 1);
        assert_eq!(decode_utxow_tag(&mut dec), 0);

        let arr_len = dec.array().unwrap().unwrap();
        assert_eq!(arr_len, 3);
        let tag = dec.u8().unwrap();
        assert_eq!(tag, 18, "TooManyCollateralInputs");
        let max_allowed = dec.u64().unwrap();
        let actual_count = dec.u64().unwrap();
        assert_eq!(max_allowed, 3, "max first (swapped)");
        assert_eq!(actual_count, 5, "actual second");
    }

    #[test]
    fn test_encode_multiple_errors() {
        let err = TxValidationError::Multiple(vec![
            TxValidationError::NoInputs,
            TxValidationError::FeeTooSmall {
                minimum: 200_000,
                actual: 100_000,
            },
        ]);
        let bytes = encode_apply_tx_err(&err, 6);
        let (era_id, n_failures) = decode_outer(&bytes);
        assert_eq!(era_id, 6);
        assert_eq!(n_failures, 2, "two flattened failures");
    }

    /// The `(ledger, utxow, utxo)` tags of every failure in an encoded reply, in order.
    fn failure_tags(err: &TxValidationError, era_id: u16) -> Vec<(u8, Option<u8>, Option<u8>)> {
        let bytes = encode_apply_tx_err(err, era_id);
        let mut dec = Decoder::new(&bytes);
        dec.array().unwrap();
        dec.array().unwrap();
        assert_eq!(dec.u16().unwrap(), era_id);
        let n = dec.array().unwrap().unwrap();
        (0..n)
            .map(|_| {
                let mut one = Decoder::new(&bytes[dec.position()..]);
                dec.skip().unwrap();
                one.array().unwrap();
                let ledger = one.u8().unwrap();
                if ledger != 1 {
                    return (ledger, None, None);
                }
                one.array().unwrap();
                let utxow = one.u8().unwrap();
                if utxow != 0 {
                    return (ledger, Some(utxow), None);
                }
                one.array().unwrap();
                (ledger, Some(utxow), Some(one.u8().unwrap()))
            })
            .collect()
    }

    /// A transaction that fails many rules at once is refused with the failures in the order of
    /// Conway's rules, as cardano-node 12.0.1 has it: MEMPOOL's for unelected voters, LEDGER's own,
    /// UTXOW's, then UTXO's (the collateral group straight after the fee and before the bad
    /// inputs). Our text for a failure without a form goes last. The expected order is read from
    /// the Haskell rules, not captured from a node.
    #[test]
    fn a_conway_refusal_lists_its_failures_in_cardano_nodes_order() {
        let hash = |b: u8| hex::encode([b; 28]);
        let expected = [
            (
                TxValidationError::ConwayMempoolFailure {
                    text: "Unelected committee members are not allowed to cast votes: []"
                        .to_string(),
                },
                (7, None, None),
            ),
            (
                TxValidationError::TreasuryValueMismatch {
                    supplied: 1,
                    expected: 2,
                },
                (5, None, None),
            ),
            (
                TxValidationError::ConwayTxRefScriptsSizeTooBig {
                    maximum: 1,
                    actual: 2,
                },
                (6, None, None),
            ),
            (
                TxValidationError::WdrlNotDelegatedToDRep {
                    key_hashes: vec![hash(1)],
                },
                (4, None, None),
            ),
            (
                TxValidationError::NativeScriptFailed {
                    script_hashes: vec![hash(4)],
                },
                (1, Some(4), None),
            ),
            (
                TxValidationError::ExtraneousScriptWitnessesUTXOW {
                    script_hashes: vec![hash(3)],
                },
                (1, Some(9), None),
            ),
            (
                TxValidationError::ExtraRedeemersUTXOW {
                    purposes: vec![(0, 0)],
                },
                (1, Some(15), None),
            ),
            (
                TxValidationError::MissingVKeyWitnessesUTXOW {
                    key_hashes: vec![hash(2)],
                },
                (1, Some(2), None),
            ),
            (TxValidationError::InvalidMetadataUTXOW, (1, Some(8), None)),
            (
                TxValidationError::OutsideValidityInterval {
                    invalid_before: None,
                    invalid_hereafter: Some(5),
                    current_slot: 9,
                },
                (1, Some(0), Some(2)),
            ),
            (TxValidationError::NoInputs, (1, Some(0), Some(4))),
            (
                TxValidationError::FeeTooSmall {
                    minimum: 2,
                    actual: 1,
                },
                (1, Some(0), Some(5)),
            ),
            (
                TxValidationError::CollateralHasTokens {
                    value: dugite_primitives::value::Value::lovelace(7),
                },
                (1, Some(0), Some(15)),
            ),
            (
                TxValidationError::InsufficientCollateral {
                    balance: 0,
                    required: 3,
                },
                (1, Some(0), Some(12)),
            ),
            (
                TxValidationError::CollateralMismatch {
                    declared: 4,
                    computed: 0,
                },
                (1, Some(0), Some(20)),
            ),
            (
                TxValidationError::NoCollateralInputs,
                (1, Some(0), Some(19)),
            ),
            (
                TxValidationError::BadInputsUTxO {
                    inputs: vec![format!("{}#0", hex::encode([9u8; 32]))],
                },
                (1, Some(0), Some(1)),
            ),
            (
                TxValidationError::TxTooLarge {
                    maximum: 1,
                    actual: 2,
                },
                (1, Some(0), Some(3)),
            ),
            (
                TxValidationError::ExUnitsExceeded {
                    total_mem: 2,
                    total_steps: 2,
                    max_mem: 1,
                    max_steps: 1,
                },
                (1, Some(0), Some(14)),
            ),
            (
                TxValidationError::TooManyCollateralInputs { max: 3, actual: 4 },
                (1, Some(0), Some(18)),
            ),
            (
                TxValidationError::ConwayMempoolFailure {
                    text: "refused by the mempool rule".to_string(),
                },
                (7, None, None),
            ),
        ];
        let want: Vec<_> = expected.iter().map(|(_, tags)| *tags).collect();
        let failures: Vec<_> = expected.iter().map(|(err, _)| err.clone()).collect();

        let mut reversed = failures.clone();
        reversed.reverse();
        let mut turned = failures.clone();
        turned.rotate_left(7);
        for order in [failures, reversed.clone(), turned] {
            assert_eq!(failure_tags(&TxValidationError::Multiple(order), 6), want);
        }

        // An older era's rules have another order, so its list is left as it comes.
        let mut as_given = want;
        as_given.reverse();
        assert_eq!(
            failure_tags(&TxValidationError::Multiple(reversed), 5),
            as_given
        );
    }

    /// Failures of one constructor keep the order they came in.
    #[test]
    fn failures_of_the_same_kind_keep_their_order() {
        let deposit = |supplied| TxValidationError::IncorrectDepositDELEG { supplied };
        let one = encode_apply_tx_err(
            &TxValidationError::Multiple(vec![TxValidationError::NoInputs, deposit(1), deposit(2)]),
            6,
        );
        let other = encode_apply_tx_err(
            &TxValidationError::Multiple(vec![deposit(1), deposit(2), TxValidationError::NoInputs]),
            6,
        );
        let swapped = encode_apply_tx_err(
            &TxValidationError::Multiple(vec![deposit(2), deposit(1), TxValidationError::NoInputs]),
            6,
        );
        assert_eq!(one, other);
        assert_ne!(one, swapped);
    }

    #[test]
    fn test_encode_fallback() {
        // C8 fix: the fallback arm must NOT expose internal Rust debug details.
        // The error variant "Other" with a detailed message must produce a sanitized
        // wire message ("transaction validation failed") rather than the raw debug string.
        let err = TxValidationError::Other("something unexpected".to_string());
        let bytes = encode_apply_tx_err(&err, 6);

        let mut dec = Decoder::new(&bytes);
        dec.array().unwrap();
        dec.array().unwrap();
        dec.u16().unwrap();
        dec.array().unwrap();

        // Ledger tag 7: ConwayMempoolFailure
        let arr_len = dec.array().unwrap().unwrap();
        assert_eq!(arr_len, 2);
        let tag = dec.u8().unwrap();
        assert_eq!(tag, 7, "ConwayMempoolFailure");
        let text = dec.str().unwrap();
        // C8: must NOT contain the internal error string or Rust debug formatting.
        assert!(
            !text.contains("something unexpected"),
            "internal error text must not reach the wire: got {text:?}"
        );
        assert!(
            !text.contains('{') && !text.contains('}'),
            "Rust struct formatting must not reach the wire: got {text:?}"
        );
        // Must be the sanitized generic message.
        assert_eq!(text, "transaction validation failed");
    }

    #[test]
    fn test_encode_decode_failed_carries_reason() {
        // #925: a Conway duplicate-input tx fails `decode_transaction` at the
        // strict-set layer ("set: duplicate element") — Phase-1's
        // DuplicateInput arm never runs, so the rejection reaches the encoder
        // as DecodeFailed. It must carry the decoder's reason instead of the
        // generic "transaction validation failed": the submitted bytes are the
        // client's own, so echoing the decode reason leaks no ledger
        // internals (C8).
        let err = TxValidationError::DecodeFailed {
            reason: "set: duplicate element".to_string(),
        };
        let bytes = encode_apply_tx_err(&err, 6);

        let mut dec = Decoder::new(&bytes);
        dec.array().unwrap();
        dec.array().unwrap();
        dec.u16().unwrap();
        dec.array().unwrap();

        // Ledger tag 7: ConwayMempoolFailure
        let arr_len = dec.array().unwrap().unwrap();
        assert_eq!(arr_len, 2);
        let tag = dec.u8().unwrap();
        assert_eq!(tag, 7, "ConwayMempoolFailure");
        let text = dec.str().unwrap();
        assert_eq!(
            text, "transaction decode failed: set: duplicate element",
            "DecodeFailed must surface the decoder's reason (#925)"
        );
    }

    #[test]
    fn test_encode_script_data_hash_mismatch() {
        let expected_hex = "aa".repeat(32);
        let actual_hex = "bb".repeat(32);
        let err = TxValidationError::ScriptDataHashMismatch {
            expected: Some(expected_hex),
            actual: Some(actual_hex),
        };
        let bytes = encode_apply_tx_err(&err, 6);

        let mut dec = Decoder::new(&bytes);
        dec.array().unwrap();
        dec.array().unwrap();
        dec.u16().unwrap();
        dec.array().unwrap();
        assert_eq!(decode_ledger_tag(&mut dec), 1);

        // Utxow tag 13: ScriptIntegrityHashMismatch (formerly PPViewHashesDontMatch pre-PV11)
        let arr_len = dec.array().unwrap().unwrap();
        assert_eq!(arr_len, 3);
        let utxow_tag = dec.u8().unwrap();
        assert_eq!(utxow_tag, 13, "ScriptIntegrityHashMismatch");

        // supplied (actual): SJust(hash)
        let s_len = dec.array().unwrap().unwrap();
        assert_eq!(s_len, 1);
        let actual_bytes = dec.bytes().unwrap();
        assert_eq!(actual_bytes, vec![0xbb; 32]);

        // expected: SJust(hash)
        let e_len = dec.array().unwrap().unwrap();
        assert_eq!(e_len, 1);
        let expected_bytes = dec.bytes().unwrap();
        assert_eq!(expected_bytes, vec![0xaa; 32]);
    }

    #[test]
    fn test_encode_collateral_mismatch() {
        let err = TxValidationError::CollateralMismatch {
            declared: 5_000_000,
            computed: 4_800_000,
        };
        let bytes = encode_apply_tx_err(&err, 6);

        let mut dec = Decoder::new(&bytes);
        dec.array().unwrap();
        dec.array().unwrap();
        dec.u16().unwrap();
        dec.array().unwrap();
        assert_eq!(decode_ledger_tag(&mut dec), 1);
        assert_eq!(decode_utxow_tag(&mut dec), 0);

        let arr_len = dec.array().unwrap().unwrap();
        assert_eq!(arr_len, 3);
        let tag = dec.u8().unwrap();
        assert_eq!(tag, 20, "IncorrectTotalCollateralField");

        // the balance itself, not its difference from the declared amount
        let balance = dec.i64().unwrap();
        assert_eq!(balance, 4_800_000);
        let declared = dec.u64().unwrap();
        assert_eq!(declared, 5_000_000);
    }

    /// CBOR golden: `CollectErrors [NoCostModel PlutusV3]`
    /// = `[1,[0,[0,[1,[[2,2]]]]]]` (Utxow 0 / Utxo 0 / Utxos 1): inner list
    /// `81 82 02 02`.
    #[test]
    fn test_encode_collect_errors_no_cost_model_golden() {
        let want = vec![
            0x82, 0x01, 0x82, 0x00, // Ledger 1 / Utxow 0
            0x82, 0x00, // Utxo: [0 UtxosFailure, ...]
            0x82, 0x01, // Utxos: [1 CollectErrors, list]
            0x81, // list of 1
            0x82, 0x02, 0x02, // NoCostModel PlutusV3
        ];
        assert_ledger_bytes(
            &TxValidationError::CollectErrorsNoCostModel { languages: vec![3] },
            &want,
            "CollectErrors NoCostModel",
        );
    }

    // ── #1050: `InsufficientCollateral` (Ledger tag 1, UTXOW tag 0, UTXO tag 12) ──

    /// CBOR golden: `InsufficientCollateral DeltaCoin Coin` = `array(3)[12,
    /// balance_int, required_uint]`. `DeltaCoin` is a BARE signed CBOR
    /// integer (newtype-derived `EncCBOR`, no wrapper) — this pins that the
    /// balance is emitted as a plain negative int, not an array or a
    /// `Mismatch`-shaped pair.
    #[test]
    fn test_encode_insufficient_collateral_golden() {
        let err = TxValidationError::InsufficientCollateral {
            balance: -500_000,
            required: 1_500_000,
        };
        let want = vec![
            0x82, 0x01, // Ledger: [1, ...]
            0x82, 0x00, // Utxow: [0, ...]
            0x83, 0x0c, // Utxo: [12, balance, required]  (0x0c = 12)
            0x3a, 0x00, 0x07, 0xa1, 0x1f, // balance = -500_000 (CBOR negative int)
            0x1a, 0x00, 0x16, 0xe3, 0x60, // required = 1_500_000 (CBOR uint)
        ];
        assert_ledger_bytes(&err, &want, "InsufficientCollateral");
    }

    /// CBOR golden: `NoCollateralInputs` has no fields, so it is `array(1)[19]`
    /// under Ledger 1 / Utxow 0 (Conway/Rules/Utxo.hs `NoCollateralInputs ->
    /// Sum NoCollateralInputs 19`; cardano-ledger 95b369053f).
    #[test]
    fn test_encode_no_collateral_inputs_golden() {
        let want = vec![
            0x82, 0x01, // Ledger: [1, ...]
            0x82, 0x00, // Utxow: [0, ...]
            0x81, 0x13, // Utxo: [19]
        ];
        assert_ledger_bytes(
            &TxValidationError::NoCollateralInputs,
            &want,
            "NoCollateralInputs",
        );
    }

    /// A positive balance (sufficient-looking collateral that still fails
    /// some OTHER check upstream of this rule, or a boundary value) must
    /// still encode as a plain non-negative CBOR int through the same path —
    /// `DeltaCoin`'s sign is not special-cased.
    #[test]
    fn test_encode_insufficient_collateral_positive_balance() {
        let err = TxValidationError::InsufficientCollateral {
            balance: 151,
            required: 152,
        };
        let want = vec![
            0x82, 0x01, 0x82, 0x00, 0x83, 0x0c, // Ledger/Utxow/Utxo[12]
            0x18, 0x97, // balance = 151
            0x18, 0x98, // required = 152
        ];
        assert_ledger_bytes(&err, &want, "InsufficientCollateral (positive balance)");
    }

    /// A `balance` outside `i64`'s range must fall back to the generic
    /// mempool failure rather than silently truncate into a WRONG value —
    /// the standing #979 rule that an unverified/lossy typed arm can be
    /// worse than the generic one. Collateral balances never approach this
    /// range in practice; this only pins the defensive path.
    #[test]
    fn insufficient_collateral_falls_back_on_out_of_range_balance() {
        let err = TxValidationError::InsufficientCollateral {
            balance: i128::MAX,
            required: 1,
        };
        let got = ledger_failure_bytes(&err);
        // ConwayMempoolFailure: [7, text]
        assert_eq!(got[0], 0x82);
        assert_eq!(got[1], 0x07);
    }

    // ── #1050: `CollateralHasTokens` → `CollateralContainsNonADA` (UTXO tag 15) ──

    /// CBOR golden: `CollateralContainsNonADA (Value era)` = `array(2)[15,
    /// value]` where `value` is the FULL multi-asset `Value` (coin +
    /// multi-asset map), re-encoded with the SAME `dugite_serialization::
    /// encode_value` transaction outputs use — never the netted balance.
    #[test]
    fn test_encode_collateral_has_tokens_golden() {
        use dugite_primitives::hash::Hash28;
        use dugite_primitives::value::{AssetName, Lovelace, Value};
        use std::collections::BTreeMap;

        let mut assets = BTreeMap::new();
        assets.insert(AssetName(b"tok".to_vec()), 100u64);
        let mut multi_asset = BTreeMap::new();
        multi_asset.insert(Hash28::from_bytes([0xAB; 28]), assets);
        let value = Value {
            coin: Lovelace(5_000_000),
            multi_asset,
        };

        let err = TxValidationError::CollateralHasTokens {
            value: value.clone(),
        };

        let mut want = vec![
            0x82, 0x01, // Ledger: [1, ...]
            0x82, 0x00, // Utxow: [0, ...]
            0x82, 0x0f, // Utxo: [15, value]  (0x0f = 15)
        ];
        want.extend_from_slice(&dugite_serialization::encode_value(&value));
        assert_ledger_bytes(&err, &want, "CollateralHasTokens");

        // The embedded payload must be byte-identical to what the ordinary
        // tx-output Value encoder produces for the same value — the two
        // paths must stay in lockstep by construction, not by review (the
        // #932/#938 lesson).
        let raw = dugite_serialization::encode_value(&value);
        let got = ledger_failure_bytes(&err);
        assert_eq!(
            &got[6..],
            &raw[..],
            "payload must reuse encode_value verbatim"
        );
    }

    /// An ada-only `Value` (the degenerate/unreachable-in-practice case,
    /// since this predicate only fires when there ARE tokens) must still
    /// encode via the same bare-uint `encode_value` path, not an array —
    /// pins that no special-casing was added for the collateral call site.
    #[test]
    fn test_encode_collateral_has_tokens_ada_only_value_shape() {
        use dugite_primitives::value::{Lovelace, Value};

        let value = Value {
            coin: Lovelace(42),
            multi_asset: Default::default(),
        };
        let err = TxValidationError::CollateralHasTokens { value };
        let got = ledger_failure_bytes(&err);
        // Ledger[1,...] / Utxow[0,...] / Utxo[15, 42] — the value is a bare
        // uint, not array(2).
        assert_eq!(&got, &[0x82, 0x01, 0x82, 0x00, 0x82, 0x0f, 0x18, 0x2a]);
    }

    // ── #1051: `ReferenceInputOverlapsInput` → `BabbageNonDisjointRefInputs` (UTXO tag 22) ──

    /// CBOR golden pinning the FULL byte shape — including that the payload
    /// is a BARE list, NOT wrapped in CBOR tag 258. The previous
    /// implementation wrapped a `NonEmpty TxIn` in a spurious `Set` tag,
    /// producing bytes cardano-cli's decoder rejects outright
    /// (`DeserialiseFailure "expected list len or indef"`) — this test would
    /// have caught that: the prior version of this test only asserted the
    /// tag number (22) and never inspected the payload bytes, so it PINNED
    /// the bug rather than catching it (the #948-class "test pinned the
    /// bug" trap).
    #[test]
    fn test_encode_reference_input_overlaps_golden() {
        let hash_hex = "ff".repeat(32);
        let input = format!("{hash_hex}#0");
        let err = TxValidationError::ReferenceInputOverlapsInput { input };

        let mut want = vec![
            0x82, 0x01, // Ledger: [1, ...]
            0x82, 0x00, // Utxow: [0, ...]
            0x82, 0x16, // Utxo: [22, list]  (0x16 = 22)
            0x81, // list(1) — NOT tag(258) + list(1)
            0x82, // pair: array(2)
            0x58, 0x20, // bstr(32) header
        ];
        want.extend_from_slice(&[0xff; 32]);
        want.push(0x00); // tx_ix = 0
        assert_ledger_bytes(&err, &want, "ReferenceInputOverlapsInput");
    }

    /// Explicitly assert the ABSENCE of CBOR tag 258 (`0xd9, 0x01, 0x02`)
    /// anywhere in the encoded failure — the direct regression pin for
    /// #1051 (`Set` tag on a `NonEmpty` payload).
    #[test]
    fn reference_input_overlaps_never_emits_set_tag() {
        let hash_hex = "ab".repeat(32);
        let input = format!("{hash_hex}#3");
        let err = TxValidationError::ReferenceInputOverlapsInput { input };
        let got = ledger_failure_bytes(&err);
        let set_tag_bytes = [0xd9u8, 0x01, 0x02]; // tag(258), 2-byte form
        assert!(
            !got.windows(3).any(|w| w == set_tag_bytes),
            "BabbageNonDisjointRefInputs must never emit CBOR tag 258 (Set): {got:02x?}"
        );
    }

    // ── #1050/#1051: round-trip through dugite's OWN N2C decoder ──
    //
    // A same-process round-trip is necessary but NOT sufficient (a shared
    // wrong shape on both halves still passes — the standing caveat on
    // every golden test in this file); the oracle-verified byte-exact
    // goldens above are the real check. This is the encoder/decoder
    // AGREEMENT check the task calls for: dugite's own `n2c_client`
    // `decode_reject_reason` must not choke on what this encoder now
    // produces (previously it wouldn't have reached these arms at all —
    // they fell back to the generic `ConwayMempoolFailure` text).
    #[test]
    fn insufficient_collateral_round_trips_through_n2c_client_decoder() {
        let err = TxValidationError::InsufficientCollateral {
            balance: -500_000,
            required: 1_500_000,
        };
        let bytes = encode_apply_tx_err(&err, 6);
        let mut dec = Decoder::new(&bytes);
        let reason = crate::n2c_client::decode_reject_reason(&mut dec)
            .expect("dugite's own decoder must parse its own encoder's output");
        assert!(reason.contains("InsufficientCollateral"), "got: {reason}");
        assert!(reason.contains("-500000"), "got: {reason}");
        assert!(reason.contains("1500000"), "got: {reason}");
    }

    #[test]
    fn collateral_has_tokens_round_trips_through_n2c_client_decoder() {
        use dugite_primitives::hash::Hash28;
        use dugite_primitives::value::{AssetName, Lovelace, Value};
        use std::collections::BTreeMap;

        let mut assets = BTreeMap::new();
        assets.insert(AssetName(b"tok".to_vec()), 100u64);
        let mut multi_asset = BTreeMap::new();
        multi_asset.insert(Hash28::from_bytes([0xAB; 28]), assets);
        let value = Value {
            coin: Lovelace(5_000_000),
            multi_asset,
        };
        let err = TxValidationError::CollateralHasTokens { value };
        let bytes = encode_apply_tx_err(&err, 6);
        let mut dec = Decoder::new(&bytes);
        let reason = crate::n2c_client::decode_reject_reason(&mut dec)
            .expect("dugite's own decoder must parse its own encoder's output");
        assert!(reason.contains("CollateralContainsNonADA"), "got: {reason}");
    }

    #[test]
    fn reference_input_overlaps_round_trips_through_n2c_client_decoder() {
        let hash_hex = "ff".repeat(32);
        let input = format!("{hash_hex}#0");
        let err = TxValidationError::ReferenceInputOverlapsInput { input };
        let bytes = encode_apply_tx_err(&err, 6);
        let mut dec = Decoder::new(&bytes);
        let reason = crate::n2c_client::decode_reject_reason(&mut dec)
            .expect("dugite's own decoder must parse its own encoder's output");
        assert!(
            reason.contains("BabbageNonDisjointRefInputs"),
            "got: {reason}"
        );
    }

    /// dugite #470 wire test: round-trip
    /// `ReferenceInputsNotDisjointFromInputs` through the N2C encoder and
    /// verify the produced CBOR has the full nested tag path expected by
    /// Haskell cardano-ledger:
    ///   Ledger(1) → Utxow(0) → Utxo(0=UtxosFailure) →
    ///   Utxos(1=CollectErrors) → NonEmpty[ CollectError(3=BadTranslation) →
    ///   ConwayContextError(15) → NonEmpty TxIn ].
    #[test]
    fn test_encode_conway_context_error_tag_15() {
        let hash_hex = "ab".repeat(32);
        let input = format!("{hash_hex}#3");
        let err = TxValidationError::ReferenceInputsNotDisjointFromInputs {
            inputs: vec![input],
        };
        let bytes = encode_apply_tx_err(&err, 6);

        // Walk the CBOR explicitly to assert every nested tag matches the
        // Haskell wire layout.
        let mut dec = Decoder::new(&bytes);
        // Outer HFC wrapper array(1)
        assert_eq!(dec.array().unwrap(), Some(1));
        // [era_id, failures]
        assert_eq!(dec.array().unwrap(), Some(2));
        let _era = dec.u16().unwrap();
        // failure list of length 1
        assert_eq!(dec.array().unwrap(), Some(1));
        // ConwayLedgerPredFailure: [1, ...]
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 1, "Ledger tag = ConwayUtxowFailure");
        // ConwayUtxowPredFailure: [0, ...]
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 0, "Utxow tag = UtxoFailure");
        // ConwayUtxoPredFailure: array(2) [0=UtxosFailure, payload]
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 0, "Utxo tag = UtxosFailure");
        // ConwayUtxosPredFailure: [1=CollectErrors, NonEmpty(CollectError)]
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 1, "Utxos tag = CollectErrors");
        // NonEmpty list of CollectError, length 1
        assert_eq!(dec.array().unwrap(), Some(1));
        // CollectError = [3=BadTranslation, ContextError]
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 3, "CollectError tag = BadTranslation");
        // ConwayContextError = [15, NonEmpty TxIn]
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(
            dec.u8().unwrap(),
            15,
            "ConwayContextError tag = ReferenceInputsNotDisjointFromInputs"
        );
        // NonEmpty TxIn: array(1) [ [hash, ix] ]
        assert_eq!(dec.array().unwrap(), Some(1));
        assert_eq!(dec.array().unwrap(), Some(2));
        let hash_bytes = dec.bytes().unwrap();
        assert_eq!(hash_bytes, &[0xABu8; 32][..]);
        assert_eq!(dec.u32().unwrap(), 3);
    }

    /// #1053: a phase-2 script failure must reach the client as the TYPED
    /// `ValidationTagMismatch … FailedUnexpectedly`, walking every nested tag:
    ///   Ledger(1) → Utxow(0) → Utxo(0=UtxosFailure) →
    ///   Utxos(0=ValidationTagMismatch) → [IsPhase2Valid bool,
    ///   TagMismatchDescription(1=FailedUnexpectedly) →
    ///   NonEmpty[ FailureDescription(1=PlutusFailure) → text, bytes ]].
    ///
    /// Before the fix this whole class encoded as the generic
    /// `ConwayMempoolFailure "transaction validation failed"` (Ledger tag 7), so
    /// disarming the arm turns the very first assertion RED on the Ledger tag.
    #[test]
    fn test_encode_phase2_scripts_failed_unexpectedly_typed() {
        let err = TxValidationError::Phase2ScriptsFailedUnexpectedly {
            messages: vec!["script returned Error term".to_string()],
        };
        let bytes = encode_apply_tx_err(&err, 6);

        let mut dec = Decoder::new(&bytes);
        assert_eq!(dec.array().unwrap(), Some(1)); // HFC wrapper
        assert_eq!(dec.array().unwrap(), Some(2)); // [era_id, failures]
        let _era = dec.u16().unwrap();
        assert_eq!(dec.array().unwrap(), Some(1)); // one failure
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 1, "Ledger tag = ConwayUtxowFailure");
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 0, "Utxow tag = UtxoFailure");
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 0, "Utxo tag = UtxosFailure");
        // ConwayUtxosPredFailure: array(3) [0, IsPhase2Valid, descr]
        assert_eq!(dec.array().unwrap(), Some(3));
        assert_eq!(dec.u8().unwrap(), 0, "Utxos tag = ValidationTagMismatch");
        // `IsPhase2Valid` is a BARE bool — not an array, not an int.
        assert!(
            dec.bool().unwrap(),
            "the tx declared is_valid = true, so IsPhase2Valid = Phase2Valid"
        );
        // TagMismatchDescription: array(2) [1=FailedUnexpectedly, NonEmpty]
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 1, "descr tag = FailedUnexpectedly");
        // NonEmpty FailureDescription — a bare list, NEVER a Set (no tag 258).
        assert_eq!(dec.array().unwrap(), Some(1));
        // FailureDescription: array(3) [1=PlutusFailure, text, bytes]
        assert_eq!(dec.array().unwrap(), Some(3));
        assert_eq!(
            dec.u8().unwrap(),
            1,
            "FailureDescription tag = PlutusFailure — tag 0 belonged to the \
             removed OnePhaseFailure and the Haskell decoder rejects it"
        );
        assert_eq!(dec.str().unwrap(), "script returned Error term");
        assert!(
            dec.bytes().unwrap().is_empty(),
            "the base64 PlutusWithContext blob is deliberately empty — dugite \
             has no byte-exact PlutusWithContext encoder"
        );
    }

    /// #1053 mirror case: `is_valid = false` while every script PASSED must
    /// encode `PassedUnexpectedly`, which is `array(1) [0]` — a Sum with no
    /// fields, not a bare integer.
    #[test]
    fn test_encode_is_valid_tag_mismatch_passed_unexpectedly() {
        let err = TxValidationError::IsValidTagMismatch {
            declared: false,
            evaluated: true,
        };
        let bytes = encode_apply_tx_err(&err, 6);

        let mut dec = Decoder::new(&bytes);
        assert_eq!(dec.array().unwrap(), Some(1));
        assert_eq!(dec.array().unwrap(), Some(2));
        let _era = dec.u16().unwrap();
        assert_eq!(dec.array().unwrap(), Some(1));
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 1, "Ledger tag = ConwayUtxowFailure");
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 0, "Utxow tag = UtxoFailure");
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 0, "Utxo tag = UtxosFailure");
        assert_eq!(dec.array().unwrap(), Some(3));
        assert_eq!(dec.u8().unwrap(), 0, "Utxos tag = ValidationTagMismatch");
        assert!(
            !dec.bool().unwrap(),
            "the tx declared is_valid = false, so IsPhase2Valid = Phase2Invalid"
        );
        assert_eq!(
            dec.array().unwrap(),
            Some(1),
            "PassedUnexpectedly is a no-field Sum: array(1), not a bare int"
        );
        assert_eq!(dec.u8().unwrap(), 0, "descr tag = PassedUnexpectedly");
    }

    /// #1053: the two frames must survive dugite's OWN decoder and surface the
    /// script message, since the failure text is the whole diagnostic value.
    ///
    /// A same-process round-trip cannot catch a wrong shape shared by both
    /// halves — the tag walk above is what pins the shape against Haskell.
    #[test]
    fn test_roundtrip_validation_tag_mismatch() {
        let failed = TxValidationError::Phase2ScriptsFailedUnexpectedly {
            messages: vec!["eval_phase_two_raw error: script returned Error term".to_string()],
        };
        let bytes = encode_apply_tx_err(&failed, 6);
        let mut dec = Decoder::new(&bytes);
        let reason = crate::n2c_client::decode_reject_reason(&mut dec)
            .expect("dugite's own decoder must parse its own encoder's output");
        assert!(
            reason.contains("ValidationTagMismatch") && reason.contains("script returned Error"),
            "the failure text must survive to the client; got: {reason}"
        );

        let passed = TxValidationError::IsValidTagMismatch {
            declared: false,
            evaluated: true,
        };
        let bytes = encode_apply_tx_err(&passed, 6);
        let mut dec = Decoder::new(&bytes);
        let reason = crate::n2c_client::decode_reject_reason(&mut dec)
            .expect("dugite's own decoder must parse its own encoder's output");
        assert!(reason.contains("PassedUnexpectedly"), "got: {reason}");
    }

    /// #1053: the SPLIT is the point. `TxValidationError::ScriptFailed` is the
    /// free-text catch-all for ~20 unrelated rejections, so it must KEEP the
    /// generic `ConwayMempoolFailure` (Ledger tag 7) — giving it the phase-2
    /// typed class would mislabel most of what flows through it (#979).
    ///
    /// This test fails if someone later "completes" the fix by pointing the
    /// catch-all at `encode_validation_tag_mismatch`.
    #[test]
    fn test_script_failed_catchall_stays_generic() {
        let err = TxValidationError::ScriptFailed {
            reason: "ConwayTxRefScriptsSizeTooBig: total ref-script size 300000 exceeds 204800"
                .to_string(),
        };
        let bytes = encode_apply_tx_err(&err, 6);
        let mut dec = Decoder::new(&bytes);
        assert_eq!(dec.array().unwrap(), Some(1));
        assert_eq!(dec.array().unwrap(), Some(2));
        let _era = dec.u16().unwrap();
        assert_eq!(dec.array().unwrap(), Some(1));
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(
            dec.u8().unwrap(),
            7,
            "the catch-all must stay ConwayMempoolFailure, NOT a typed phase-2 class"
        );
    }

    /// #1053: an empty message list would produce an empty Haskell `NonEmpty`,
    /// which is undecodable — so it must fall back to the generic rejection
    /// rather than emit a typed frame cardano-cli would reject with
    /// `DeserialiseFailure`.
    #[test]
    fn test_phase2_empty_messages_falls_back_to_generic() {
        let err = TxValidationError::Phase2ScriptsFailedUnexpectedly { messages: vec![] };
        let bytes = encode_apply_tx_err(&err, 6);
        let mut dec = Decoder::new(&bytes);
        assert_eq!(dec.array().unwrap(), Some(1));
        assert_eq!(dec.array().unwrap(), Some(2));
        let _era = dec.u16().unwrap();
        assert_eq!(dec.array().unwrap(), Some(1));
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(
            dec.u8().unwrap(),
            7,
            "empty NonEmpty must degrade to ConwayMempoolFailure"
        );
    }

    /// dugite #470: encoder↔decoder round-trip — the produced bytes must
    /// be parsed by the n2c_client decoder and surface
    /// `ReferenceInputsNotDisjointFromInputs` (with the offending TxIn).
    #[test]
    fn test_roundtrip_conway_context_error_tag_15() {
        use crate::n2c_client::decode_reject_reason;

        let hash_hex = "cd".repeat(32);
        let input = format!("{hash_hex}#7");
        let err = TxValidationError::ReferenceInputsNotDisjointFromInputs {
            inputs: vec![input.clone()],
        };
        let bytes = encode_apply_tx_err(&err, 6);

        // `decode_reject_reason` expects to read the ApplyTxErr payload
        // directly (outer array(1) wrapper).
        let mut dec = Decoder::new(&bytes);
        let reason = decode_reject_reason(&mut dec).expect("decoder must return a reason string");
        assert!(
            reason.contains("ReferenceInputsNotDisjointFromInputs"),
            "decoded reason should name the variant, got: {reason}"
        );
        assert!(
            reason.contains(&hash_hex) || reason.contains("cdcdcd"),
            "decoded reason should include the offending TxIn, got: {reason}"
        );
    }

    /// Test that the encoder output can be decoded by the existing client decoder.
    /// This validates encoder↔decoder compatibility.
    #[test]
    fn test_roundtrip_through_decoder() {
        let err = TxValidationError::FeeTooSmall {
            minimum: 200_000,
            actual: 170_000,
        };
        let apply_tx_err = encode_apply_tx_err(&err, 6);

        // Wrap in MsgRejectTx-like structure that decode_reject_reason expects.
        // The decoder expects to start AFTER the [2, ...] tag, at the ApplyTxErr payload.
        // Looking at n2c_client.rs:1155, it calls array() twice then reads era_idx.
        // The first array() enters the outer [[...]], the second enters [era_id, [...]].
        let mut dec = Decoder::new(&apply_tx_err);

        // Replicate decode_reject_reason logic
        let _ = dec.array().unwrap(); // outer array(1)
        let _ = dec.array().unwrap(); // [era_id, failures]
        let era_idx = dec.u8().unwrap();
        assert_eq!(era_idx, 6);

        let n_errors = dec.array().unwrap().unwrap();
        assert_eq!(n_errors, 1);

        // Decode the ConwayLedgerPredFailure
        let _ = dec.array().unwrap(); // failure array
        let ledger_tag = dec.u8().unwrap();
        assert_eq!(ledger_tag, 1); // ConwayUtxowFailure

        let _ = dec.array().unwrap(); // Utxow array
        let utxow_tag = dec.u8().unwrap();
        assert_eq!(utxow_tag, 0); // UtxoFailure

        let _ = dec.array().unwrap(); // Utxo array
        let utxo_tag = dec.u8().unwrap();
        assert_eq!(utxo_tag, 5); // FeeTooSmallUTxO

        let min_fee = dec.u64().unwrap();
        let actual_fee = dec.u64().unwrap();
        assert_eq!(min_fee, 200_000);
        assert_eq!(actual_fee, 170_000);
    }

    // ── Issue #457: Conway Ledger pred failure tags 8 / 9 ──

    /// CBOR golden: `ConwayWithdrawalsMissingAccounts` (Ledger tag 8).
    ///
    /// Wire shape: `array(2)[8, { reward_account_bytes => coin, ... }]`
    /// wrapped in the standard `array(1)[ array(2)[era_id, [failure]] ]`
    /// HFC envelope.
    #[test]
    fn test_encode_withdrawals_missing_accounts_golden() {
        // 29-byte reward account: header 0xe0 (stake key, mainnet) + 28-byte hash 0x11..
        let addr_bytes: Vec<u8> = std::iter::once(0xe0)
            .chain(std::iter::repeat_n(0x11, 28))
            .collect();
        let addr_hex = hex::encode(&addr_bytes);
        let err = TxValidationError::WithdrawalsMissingAccounts {
            missing: vec![(addr_hex.clone(), 1_000_000)],
        };
        let bytes = encode_apply_tx_err(&err, 6);

        let (era, n) = decode_outer(&bytes);
        assert_eq!(era, 6);
        assert_eq!(n, 1);

        let mut dec = Decoder::new(&bytes);
        let _ = dec.array().unwrap();
        let _ = dec.array().unwrap();
        let _ = dec.u16().unwrap();
        let _ = dec.array().unwrap();

        let ledger_tag = decode_ledger_tag(&mut dec);
        assert_eq!(ledger_tag, 8, "expected ConwayWithdrawalsMissingAccounts");

        let map_len = dec.map().unwrap().unwrap();
        assert_eq!(map_len, 1);
        let addr = dec.bytes().unwrap();
        assert_eq!(addr, addr_bytes.as_slice());
        let coin = dec.u64().unwrap();
        assert_eq!(coin, 1_000_000);
    }

    /// CBOR golden: `ConwayIncompleteWithdrawals` (Ledger tag 9).
    ///
    /// Wire shape: `array(2)[9, { reward_account_bytes => array(2)[supplied, expected], ... }]`.
    /// Field order on the wire for `Mismatch 'RelEQ Coin` is `[supplied, expected]`
    /// per `EncCBOR` instance in `cardano-ledger-core:Cardano.Ledger.BaseTypes`.
    #[test]
    fn test_encode_incomplete_withdrawals_golden() {
        let addr_bytes: Vec<u8> = std::iter::once(0xe0)
            .chain(std::iter::repeat_n(0x22, 28))
            .collect();
        let addr_hex = hex::encode(&addr_bytes);
        let err = TxValidationError::IncompleteWithdrawals {
            mismatches: vec![(addr_hex.clone(), 500_000, 750_000)],
        };
        let bytes = encode_apply_tx_err(&err, 6);

        let mut dec = Decoder::new(&bytes);
        let _ = dec.array().unwrap();
        let _ = dec.array().unwrap();
        let _ = dec.u16().unwrap();
        let _ = dec.array().unwrap();

        let ledger_tag = decode_ledger_tag(&mut dec);
        assert_eq!(ledger_tag, 9, "expected ConwayIncompleteWithdrawals");

        let map_len = dec.map().unwrap().unwrap();
        assert_eq!(map_len, 1);
        let addr = dec.bytes().unwrap();
        assert_eq!(addr, addr_bytes.as_slice());
        let _ = dec.array().unwrap();
        let supplied = dec.u64().unwrap();
        let expected = dec.u64().unwrap();
        assert_eq!(supplied, 500_000, "Mismatch wire order: supplied first");
        assert_eq!(expected, 750_000, "Mismatch wire order: expected second");
    }

    /// Round-trip: encode tag 8 → decode via the n2c_client decoder used
    /// by `cardano-cli`. The decoded reason must name the variant and
    /// include the missing account bytes.
    #[test]
    fn test_roundtrip_tag8_through_n2c_decoder() {
        let addr_bytes: Vec<u8> = std::iter::once(0xe0)
            .chain(std::iter::repeat_n(0x33, 28))
            .collect();
        let addr_hex = hex::encode(&addr_bytes);
        let err = TxValidationError::WithdrawalsMissingAccounts {
            missing: vec![(addr_hex.clone(), 42)],
        };
        let bytes = encode_apply_tx_err(&err, 6);

        let mut dec = Decoder::new(&bytes);
        let reason = crate::n2c_client::decode_reject_reason(&mut dec).unwrap();
        assert!(
            reason.contains("ConwayWithdrawalsMissingAccounts"),
            "decoded reason should name variant, got: {reason}"
        );
        assert!(reason.contains(&addr_hex), "should include addr: {reason}");
        assert!(reason.contains("42"), "should include coin: {reason}");
    }

    /// Round-trip: encode tag 9 → decode via n2c_client. Decoded reason
    /// must include `supplied=` and `expected=` in the correct order.
    #[test]
    fn test_roundtrip_tag9_through_n2c_decoder() {
        let addr_bytes: Vec<u8> = std::iter::once(0xe0)
            .chain(std::iter::repeat_n(0x44, 28))
            .collect();
        let addr_hex = hex::encode(&addr_bytes);
        let err = TxValidationError::IncompleteWithdrawals {
            mismatches: vec![(addr_hex.clone(), 111, 222)],
        };
        let bytes = encode_apply_tx_err(&err, 6);

        let mut dec = Decoder::new(&bytes);
        let reason = crate::n2c_client::decode_reject_reason(&mut dec).unwrap();
        assert!(
            reason.contains("ConwayIncompleteWithdrawals"),
            "decoded reason should name variant, got: {reason}"
        );
        assert!(
            reason.contains("supplied=111"),
            "supplied not 111: {reason}"
        );
        assert!(
            reason.contains("expected=222"),
            "expected not 222: {reason}"
        );
    }

    // ── Issue #???  Conway GOV predicate failure CBOR encoding (Ledger tag 3) ──

    /// CBOR golden: `GovActionsDoNotExist` (Ledger tag 3, GOV tag 0).
    ///
    /// Wire: `array(2)[3, array(2)[0, [array(2)[txhash_32, action_idx], ...]]]`
    #[test]
    fn test_encode_gov_actions_do_not_exist_golden() {
        let hash_hex = "ab".repeat(32);
        let action_id = format!("{hash_hex}#3");
        let err = TxValidationError::GovActionsDoNotExist {
            action_ids: vec![action_id.clone()],
        };
        let bytes = encode_apply_tx_err(&err, 6);

        let (era, n) = decode_outer(&bytes);
        assert_eq!(era, 6);
        assert_eq!(n, 1);

        let mut dec = Decoder::new(&bytes);
        let _ = dec.array().unwrap();
        let _ = dec.array().unwrap();
        let _ = dec.u16().unwrap();
        let _ = dec.array().unwrap();

        // ConwayLedgerPredFailure: array(2)[3, ...]
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 3, "Ledger tag 3 = ConwayGovFailure");

        // ConwayGovPredFailure: array(2)[0, [GovActionId,...]]
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 0, "GOV tag 0 = GovActionsDoNotExist");

        // array(1)[GovActionId]
        assert_eq!(dec.array().unwrap(), Some(1));
        // GovActionId: array(2)[txhash_32, action_idx]
        assert_eq!(dec.array().unwrap(), Some(2));
        let hash_bytes = dec.bytes().unwrap();
        assert_eq!(hash_bytes, &[0xabu8; 32][..]);
        assert_eq!(dec.u32().unwrap(), 3);
    }

    /// Round-trip: `GovActionsDoNotExist` → encode → decode via n2c_client.
    #[test]
    fn test_roundtrip_gov_actions_do_not_exist() {
        let hash_hex = "cd".repeat(32);
        let action_id = format!("{hash_hex}#0");
        let err = TxValidationError::GovActionsDoNotExist {
            action_ids: vec![action_id.clone()],
        };
        let bytes = encode_apply_tx_err(&err, 6);
        let mut dec = Decoder::new(&bytes);
        let reason = crate::n2c_client::decode_reject_reason(&mut dec).unwrap();
        assert!(
            reason.contains("GovActionsDoNotExist"),
            "must name variant, got: {reason}"
        );
        assert!(
            reason.contains("cdcdcd"),
            "must include hash fragment, got: {reason}"
        );
    }

    /// CBOR golden: `DisallowedVoters` (Ledger tag 3, GOV tag 5).
    ///
    /// Wire: `array(2)[3, array(2)[5, [array(2)[ voter, govActionId ], ...]]]`
    /// where voter = `array(2)[disc, hash28]`.
    #[test]
    fn test_encode_disallowed_voters_golden() {
        let cred_hex = "aa".repeat(28);
        let hash_hex = "bb".repeat(32);
        let action_id = format!("{hash_hex}#1");
        let err = TxValidationError::DisallowedVoters {
            // disc 2 = DRep key
            violations: vec![(2u8, cred_hex.clone(), action_id.clone())],
        };
        let bytes = encode_apply_tx_err(&err, 6);

        let mut dec = Decoder::new(&bytes);
        let _ = dec.array().unwrap();
        let _ = dec.array().unwrap();
        let _ = dec.u16().unwrap();
        let _ = dec.array().unwrap();

        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 3, "Ledger tag 3");
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 5, "GOV tag 5 = DisallowedVoters");

        // array(1)[(voter, govActionId)]
        assert_eq!(dec.array().unwrap(), Some(1));
        // pair
        assert_eq!(dec.array().unwrap(), Some(2));
        // voter: array(2)[2, cred_hash28]
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 2, "DRep-key disc");
        let cred_bytes = dec.bytes().unwrap();
        assert_eq!(cred_bytes, &[0xaau8; 28][..]);
        // govActionId: array(2)[hash32, idx]
        assert_eq!(dec.array().unwrap(), Some(2));
        let hash_bytes = dec.bytes().unwrap();
        assert_eq!(hash_bytes, &[0xbbu8; 32][..]);
        assert_eq!(dec.u32().unwrap(), 1);
    }

    /// Round-trip: `DisallowedVoters` → encode → decode via n2c_client.
    #[test]
    fn test_roundtrip_disallowed_voters() {
        let cred_hex = "11".repeat(28);
        let hash_hex = "22".repeat(32);
        let action_id = format!("{hash_hex}#0");
        let err = TxValidationError::DisallowedVoters {
            violations: vec![(4u8, cred_hex.clone(), action_id)], // disc 4 = SPO
        };
        let bytes = encode_apply_tx_err(&err, 6);
        let mut dec = Decoder::new(&bytes);
        let reason = crate::n2c_client::decode_reject_reason(&mut dec).unwrap();
        assert!(
            reason.contains("DisallowedVoters"),
            "must name variant, got: {reason}"
        );
    }

    /// CBOR golden: `VotersDoNotExist` (Ledger tag 3, GOV tag 14).
    ///
    /// Wire: `array(2)[3, array(2)[14, [voter, ...]]]`
    #[test]
    fn test_encode_voters_do_not_exist_golden() {
        let cred_hex = "cc".repeat(28);
        let err = TxValidationError::VotersDoNotExist {
            // disc 0 = CC key
            voters: vec![(0u8, cred_hex.clone())],
        };
        let bytes = encode_apply_tx_err(&err, 6);

        let mut dec = Decoder::new(&bytes);
        let _ = dec.array().unwrap();
        let _ = dec.array().unwrap();
        let _ = dec.u16().unwrap();
        let _ = dec.array().unwrap();

        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 3, "Ledger tag 3");
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 14, "GOV tag 14 = VotersDoNotExist");

        assert_eq!(dec.array().unwrap(), Some(1));
        // voter: array(2)[0, hash28]
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 0, "CC-key disc");
        let cred_bytes = dec.bytes().unwrap();
        assert_eq!(cred_bytes, &[0xccu8; 28][..]);
    }

    /// Round-trip: `VotersDoNotExist` → encode → decode via n2c_client.
    #[test]
    fn test_roundtrip_voters_do_not_exist() {
        let cred_hex = "dd".repeat(28);
        let err = TxValidationError::VotersDoNotExist {
            voters: vec![(2u8, cred_hex.clone())], // disc 2 = DRep key
        };
        let bytes = encode_apply_tx_err(&err, 6);
        let mut dec = Decoder::new(&bytes);
        let reason = crate::n2c_client::decode_reject_reason(&mut dec).unwrap();
        assert!(
            reason.contains("VotersDoNotExist"),
            "must name variant, got: {reason}"
        );
        assert!(
            reason.contains("DRep-key"),
            "must decode DRep-key disc, got: {reason}"
        );
    }

    /// CBOR golden: `VotingOnExpiredGovAction` (Ledger tag 3, GOV tag 9).
    #[test]
    fn test_encode_voting_on_expired_gov_action_golden() {
        let cred_hex = "ee".repeat(28);
        let hash_hex = "ff".repeat(32);
        let action_id = format!("{hash_hex}#2");
        let err = TxValidationError::VotingOnExpiredGovAction {
            expired_votes: vec![(4u8, cred_hex.clone(), action_id)], // disc 4 = SPO
        };
        let bytes = encode_apply_tx_err(&err, 6);

        let mut dec = Decoder::new(&bytes);
        let _ = dec.array().unwrap();
        let _ = dec.array().unwrap();
        let _ = dec.u16().unwrap();
        let _ = dec.array().unwrap();

        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 3, "Ledger tag 3");
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 9, "GOV tag 9 = VotingOnExpiredGovAction");

        assert_eq!(dec.array().unwrap(), Some(1));
        assert_eq!(dec.array().unwrap(), Some(2));
        // voter: array(2)[4, hash28]
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 4, "SPO disc");
        let cred_bytes = dec.bytes().unwrap();
        assert_eq!(cred_bytes, &[0xeeu8; 28][..]);
        // govActionId
        assert_eq!(dec.array().unwrap(), Some(2));
        let hash_bytes = dec.bytes().unwrap();
        assert_eq!(hash_bytes, &[0xffu8; 32][..]);
        assert_eq!(dec.u32().unwrap(), 2);
    }

    /// CBOR golden: `ProposalReturnAccountDoesNotExist` (Ledger tag 3, GOV tag 16).
    ///
    /// Wire: `array(2)[3, array(2)[16, return_addr_bytes]]`
    #[test]
    fn test_encode_proposal_return_account_does_not_exist_golden() {
        let addr_bytes: Vec<u8> = std::iter::once(0xe0)
            .chain(std::iter::repeat_n(0x55, 28))
            .collect();
        let addr_hex = hex::encode(&addr_bytes);
        let err = TxValidationError::ProposalReturnAccountDoesNotExist {
            bad_addrs: vec![addr_hex.clone()],
        };
        let bytes = encode_apply_tx_err(&err, 6);

        let mut dec = Decoder::new(&bytes);
        let _ = dec.array().unwrap();
        let _ = dec.array().unwrap();
        let _ = dec.u16().unwrap();
        let _ = dec.array().unwrap();

        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 3, "Ledger tag 3");
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(
            dec.u8().unwrap(),
            16,
            "GOV tag 16 = ProposalReturnAccountDoesNotExist"
        );

        let decoded_addr = dec.bytes().unwrap();
        assert_eq!(decoded_addr, addr_bytes.as_slice());
    }

    /// Round-trip: `ProposalReturnAccountDoesNotExist` → encode → decode.
    #[test]
    fn test_roundtrip_proposal_return_account_does_not_exist() {
        let addr_bytes: Vec<u8> = std::iter::once(0xe1)
            .chain(std::iter::repeat_n(0x66, 28))
            .collect();
        let addr_hex = hex::encode(&addr_bytes);
        let err = TxValidationError::ProposalReturnAccountDoesNotExist {
            bad_addrs: vec![addr_hex.clone()],
        };
        let bytes = encode_apply_tx_err(&err, 6);
        let mut dec = Decoder::new(&bytes);
        let reason = crate::n2c_client::decode_reject_reason(&mut dec).unwrap();
        assert!(
            reason.contains("ProposalReturnAccountDoesNotExist"),
            "must name variant, got: {reason}"
        );
        assert!(
            reason.contains(&addr_hex),
            "must include addr hex, got: {reason}"
        );
    }

    /// CBOR golden: `UnelectedCommitteeVoters` (Ledger tag 3, GOV tag 18).
    ///
    /// Wire: `array(2)[3, array(2)[18, [Credential, ...]]]`
    /// where Credential = `array(2)[disc, hash28]`.
    #[test]
    fn test_encode_unelected_committee_voters_golden() {
        let cred_hex = "77".repeat(28);
        let err = TxValidationError::UnelectedCommitteeVoters {
            hot_credentials: vec![(0u8, cred_hex.clone())], // disc 0 = key
        };
        let bytes = encode_apply_tx_err(&err, 6);

        let mut dec = Decoder::new(&bytes);
        let _ = dec.array().unwrap();
        let _ = dec.array().unwrap();
        let _ = dec.u16().unwrap();
        let _ = dec.array().unwrap();

        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 3, "Ledger tag 3");
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(
            dec.u8().unwrap(),
            18,
            "GOV tag 18 = UnelectedCommitteeVoters"
        );

        assert_eq!(dec.array().unwrap(), Some(1));
        // Credential: array(2)[0, hash28]
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 0, "key disc");
        let cred_bytes = dec.bytes().unwrap();
        assert_eq!(cred_bytes, &[0x77u8; 28][..]);
    }

    /// Round-trip: `UnelectedCommitteeVoters` → encode → decode via n2c_client.
    #[test]
    fn test_roundtrip_unelected_committee_voters() {
        let cred_hex = "88".repeat(28);
        let err = TxValidationError::UnelectedCommitteeVoters {
            hot_credentials: vec![(1u8, cred_hex.clone())], // disc 1 = script
        };
        let bytes = encode_apply_tx_err(&err, 6);
        let mut dec = Decoder::new(&bytes);
        let reason = crate::n2c_client::decode_reject_reason(&mut dec).unwrap();
        assert!(
            reason.contains("UnelectedCommitteeVoters"),
            "must name variant, got: {reason}"
        );
        assert!(
            reason.contains("1:"),
            "must decode script disc=1, got: {reason}"
        );
    }

    /// CBOR golden: `ProposalDepositIncorrect` (Ledger tag 3, GOV tag 4).
    ///
    /// Payload is `Mismatch 'RelEQ Coin`, FLATTENED into the constructor
    /// array (encCBORGroup), unlike the Mismatch values inside Ledger tag 9
    /// `IncompleteWithdrawals`, which are map values and therefore nested.
    ///
    /// Expected wire (ConwayLedgerPredFailure only):
    ///   `8203 8304 <declared> <expected>`
    ///   = array(2)[3, array(3)[4, declared, expected]]
    #[test]
    fn test_encode_proposal_deposit_incorrect_golden() {
        let err = TxValidationError::ProposalDepositIncorrect {
            declared: 99_999_999_999,
            expected: 100_000_000_000,
        };
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        encode_conway_ledger_pred_failure(&mut enc, &err);
        let hex: String = buf.iter().map(|b| format!("{b:02x}")).collect();
        eprintln!("ProposalDepositIncorrect bytes = {hex}");

        // Mismatch is FLATTENED into the constructor array — array(3), not
        // array(2) wrapping a nested array(2). cardano-cli rejects the nested
        // form with DeserialiseFailure "expected word".
        let mut dec = Decoder::new(&buf);
        assert_eq!(dec.array().unwrap(), Some(2), "outer array(2)");
        assert_eq!(dec.u8().unwrap(), 3, "Ledger tag 3 = ConwayGovFailure");
        assert_eq!(
            dec.array().unwrap(),
            Some(3),
            "gov array(3) — Mismatch flattened"
        );
        assert_eq!(dec.u8().unwrap(), 4, "GOV tag 4 = ProposalDepositIncorrect");
        assert_eq!(dec.u64().unwrap(), 99_999_999_999, "declared");
        assert_eq!(dec.u64().unwrap(), 100_000_000_000, "expected");
        assert_eq!(dec.position(), buf.len(), "no trailing bytes");
    }

    // ── #1025: `MissingRedeemers` (Ledger tag 1, UTXOW tag 10) ──

    /// CBOR golden: a single `Minting` purpose.
    ///
    /// `MissingRedeemers (NonEmpty (PlutusPurpose AsItem era, ScriptHash))`
    /// = list of `array(2)[ array(2)[tag, item], bstr28 ]`.
    ///
    /// For a minting purpose the item IS the policy id, so the same 28 bytes
    /// appear twice — once as the purpose's item and once as the script hash.
    /// That is upstream's shape, not a duplication bug.
    #[test]
    fn test_encode_missing_redeemers_minting_golden() {
        let policy = "ab".repeat(28);
        let err = TxValidationError::MissingRedeemersUTXOW {
            entries: vec![(
                PlutusPurposeItem::Minting {
                    policy_id: policy.clone(),
                },
                policy.clone(),
            )],
        };

        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        encode_conway_ledger_pred_failure(&mut enc, &err);

        let mut expected = vec![
            0x82, 0x01, // ConwayLedgerPredFailure: array(2)[1, ...] (UtxowFailure)
            0x82, 0x0a, // ConwayUtxowPredFailure: array(2)[10, ...]
            0x81, // NonEmpty list of 1
            0x82, // (purpose, scripthash) pair
            0x82, 0x01, // PlutusPurpose AsItem: array(2)[1 = ConwayMinting, item]
            0x58, 0x1c, // bstr(28) policy id
        ];
        expected.extend(std::iter::repeat_n(0xABu8, 28));
        expected.extend([0x58, 0x1c]); // bstr(28) script hash
        expected.extend(std::iter::repeat_n(0xABu8, 28));

        assert_eq!(buf, expected, "MissingRedeemers must be byte-exact");
    }

    /// `AsItem` must encode the ITEM ONLY — never the index.
    ///
    /// `newtype AsItem ix it = AsItem { unAsItem :: it }` derives EncCBOR via
    /// the newtype, so `ix` is phantom. `ExtraRedeemers` (tag 15) is the `AsIx`
    /// counterpart and DOES write an index; encoding one like the other is the
    /// easiest way to produce a frame cardano-cli cannot decode. This asserts
    /// the two are shaped differently on purpose.
    #[test]
    fn as_item_encodes_no_index_unlike_as_ix() {
        let account = format!("e1{}", "22".repeat(28)); // 29-byte reward account
        let sh = "cd".repeat(28);
        let mut item_buf = Vec::new();
        encode_conway_ledger_pred_failure(
            &mut Encoder::new(&mut item_buf),
            &TxValidationError::MissingRedeemersUTXOW {
                entries: vec![(
                    PlutusPurposeItem::Withdrawing {
                        account: account.clone(),
                    },
                    sh.clone(),
                )],
            },
        );
        // array(2)[3 = ConwayWithdrawing, bstr(29)] — no index between them.
        assert_eq!(
            &item_buf[6..9],
            &[0x82, 0x03, 0x58],
            "AsItem: tag then straight to the item"
        );

        let mut ix_buf = Vec::new();
        encode_conway_ledger_pred_failure(
            &mut Encoder::new(&mut ix_buf),
            &TxValidationError::ExtraRedeemersUTXOW {
                purposes: vec![(3, 7)],
            },
        );
        // array(2)[3, 7] — AsIx writes the index as the second element.
        assert_eq!(
            &ix_buf[5..8],
            &[0x82, 0x03, 0x07],
            "AsIx: tag then the index"
        );
    }

    /// Malformed hex must fall back to the generic reason rather than emit a
    /// short or wrong list — the repo's standing rule that an unverified arm
    /// can be worse than the generic one.
    #[test]
    fn missing_redeemers_falls_back_on_unparseable_input() {
        let err = TxValidationError::MissingRedeemersUTXOW {
            entries: vec![(
                PlutusPurposeItem::Minting {
                    policy_id: "not-hex".to_string(),
                },
                "ab".repeat(28),
            )],
        };
        let mut buf = Vec::new();
        encode_conway_ledger_pred_failure(&mut Encoder::new(&mut buf), &err);
        assert_ne!(
            &buf[..4],
            &[0x82, 0x01, 0x82, 0x0a],
            "an unparseable policy id must NOT produce a tag-10 frame"
        );
    }

    // ── #1025: `MalformedProposal` (Ledger tag 3, GOV tag 1) ──

    /// CBOR golden: `MalformedProposal` carries the WHOLE `GovAction`, so a
    /// `ParameterChange` with a single `maxTxSize = 0` field must reproduce
    /// the same bytes the transaction-body encoder writes for that action.
    ///
    /// `GovAction::ParameterChange = array(4)[0, prev_action_id, ppu, policy]`,
    /// and the `ProtocolParamUpdate` is a SPARSE integer-keyed map — key 3 is
    /// `maxTransactionSize` (key 2 is `maxBlockBodySize`). Do not confuse this
    /// map with the POSITIONAL `array(31)` `GetCurrentPParams` replies with,
    /// where the two orderings differ.
    #[test]
    fn test_encode_malformed_proposal_golden() {
        use dugite_primitives::transaction::{GovAction, ProtocolParamUpdate};

        let ppu = ProtocolParamUpdate {
            max_tx_size: Some(0),
            ..Default::default()
        };
        let err = TxValidationError::MalformedProposalGOV {
            action: Box::new(GovAction::ParameterChange {
                prev_action_id: None,
                protocol_param_update: Box::new(ppu),
                policy_hash: None,
            }),
        };

        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        encode_conway_ledger_pred_failure(&mut enc, &err);

        let expected = vec![
            0x82, 0x03, // ConwayLedgerPredFailure: array(2)[3, ...]
            0x82, 0x01, // ConwayGovPredFailure: array(2)[1, ...]
            0x84, // GovAction: array(4)
            0x00, // ParameterChange discriminator
            0xf6, // prev_action_id: null
            0xa1, 0x03, 0x00, // ppu: {3: 0}  (key 3 = maxTransactionSize)
            0xf6, // policy_hash: null
        ];
        assert_eq!(buf, expected, "MalformedProposal must be byte-exact");
    }

    /// The payload must be the action from the transaction-body encoder, not a
    /// re-implementation: assert the frame embeds exactly what
    /// `encode_gov_action` produces for the same value. A hand-rolled copy in
    /// the rejection path is how #932/#938 both went wrong.
    #[test]
    fn test_malformed_proposal_reuses_the_body_gov_action_encoder() {
        use dugite_primitives::transaction::{GovAction, ProtocolParamUpdate};

        let action = GovAction::ParameterChange {
            prev_action_id: None,
            protocol_param_update: Box::new(ProtocolParamUpdate {
                max_block_body_size: Some(0),
                gov_action_lifetime: Some(0),
                ..Default::default()
            }),
            policy_hash: None,
        };
        let raw = dugite_serialization::encode_gov_action(&action);

        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        encode_conway_ledger_pred_failure(
            &mut enc,
            &TxValidationError::MalformedProposalGOV {
                action: Box::new(action),
            },
        );

        assert_eq!(
            &buf[4..],
            &raw[..],
            "the GOV tag-1 payload must be byte-identical to the body encoder's output"
        );
        assert_eq!(&buf[..4], &[0x82, 0x03, 0x82, 0x01]);
    }

    // ── #1058: script-integrity-hash mismatch splits at PV 11 ──────────────
    //
    //   pv < 11  -> PPViewHashesDontMatch mismatch                 (UTXOW 13)
    //   pv >= 11 -> ScriptIntegrityHashMismatch mismatch preimage   (UTXOW 18)
    //
    // and the encodings differ in shape, not just tag:
    //   PPViewHashesDontMatch       mm  -> Sum … 13 !> ToGroup mm   (FLATTENED)
    //   ScriptIntegrityHashMismatch x y -> Sum … 18 !> To x !> To y (NESTED + 3rd)
    //
    // dugite emitted 13 at every PV. preview runs PV11, so the reachable case was
    // the wrong one — the #978 inversion.

    /// PV<=10 form: tag 13 with the Mismatch FLATTENED into the constructor.
    #[test]
    fn script_integrity_pv10_is_tag_13_flattened() {
        let err = TxValidationError::ScriptDataHashMismatch {
            expected: Some("aa".repeat(32)),
            actual: Some("bb".repeat(32)),
        };
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        encode_conway_ledger_pred_failure(&mut enc, &err);

        // ConwayLedgerPredFailure array(2)[1, ConwayUtxowPredFailure]
        assert_eq!(buf[0], 0x82);
        assert_eq!(buf[1], 0x01, "Ledger tag 1 = ConwayUtxowFailure");
        // UTXOW array(3)[13, supplied, expected] — flattened, so THREE elements.
        assert_eq!(buf[2], 0x83, "ToGroup flattens the Mismatch: array(3)");
        assert_eq!(buf[3], 0x0d, "UTXOW tag 13 (PPViewHashesDontMatch)");
        // supplied = SJust bstr(32)
        assert_eq!(buf[4], 0x81, "StrictMaybe SJust = array(1)");
        assert_eq!(buf[5], 0x58);
        assert_eq!(buf[6], 0x20, "bstr(32)");
        assert_eq!(&buf[7..39], [0xbbu8; 32], "supplied comes FIRST");
    }

    /// PV>=11 form: tag 18, Mismatch NESTED as array(2), plus a third field.
    #[test]
    fn script_integrity_pv11_is_tag_18_nested_with_preimage_field() {
        let err = TxValidationError::ScriptIntegrityHashMismatchUTXOW {
            supplied: Some("bb".repeat(32)),
            expected: Some("aa".repeat(32)),
            expected_bytes: None,
        };
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        encode_conway_ledger_pred_failure(&mut enc, &err);

        assert_eq!(buf[0], 0x82);
        assert_eq!(buf[1], 0x01, "Ledger tag 1 = ConwayUtxowFailure");
        assert_eq!(buf[2], 0x83, "UTXOW array(3)[18, mismatch, preimage]");
        assert_eq!(buf[3], 0x12, "UTXOW tag 18 (ScriptIntegrityHashMismatch)");
        assert_eq!(
            buf[4], 0x82,
            "`To x` NESTS the Mismatch as a self-contained array(2) — the opposite \
             of tag 13's ToGroup flattening"
        );
        // supplied then expected inside the nested Mismatch.
        assert_eq!(buf[5], 0x81);
        assert_eq!(buf[6], 0x58);
        assert_eq!(buf[7], 0x20);
        assert_eq!(
            &buf[8..40],
            [0xbbu8; 32],
            "supplied first inside the Mismatch"
        );
        // ... expected ...
        assert_eq!(buf[40], 0x81);
        assert_eq!(&buf[43..75], [0xaau8; 32], "expected second");
        assert_eq!(buf[75], 0x80, "StrictMaybe ByteString SNothing = array(0)");
    }

    /// The two forms must be DISTINGUISHABLE on the wire. If they ever encode
    /// identically the PV gate is pointless and #1058 has regressed.
    #[test]
    fn script_integrity_pv10_and_pv11_forms_differ() {
        let pv10 = TxValidationError::ScriptDataHashMismatch {
            expected: Some("aa".repeat(32)),
            actual: Some("bb".repeat(32)),
        };
        let pv11 = TxValidationError::ScriptIntegrityHashMismatchUTXOW {
            supplied: Some("bb".repeat(32)),
            expected: Some("aa".repeat(32)),
            expected_bytes: None,
        };

        let enc_one = |e: &TxValidationError| {
            let mut b = Vec::new();
            let mut x = Encoder::new(&mut b);
            encode_conway_ledger_pred_failure(&mut x, e);
            b
        };

        assert_ne!(
            enc_one(&pv10),
            enc_one(&pv11),
            "the PV<=10 and PV>=11 script-integrity forms must differ on the wire"
        );
    }

    // ── #1047: HardForkApplyTxErrWrongEra ─────────────────────────────────
    //
    // `ApplyTxErr` for the HFC is
    // `Either (MismatchEraInfo xs) (OneEraApplyTxErr xs)` and
    // `encodeEitherMismatch` branches on it:
    //
    //   Right a -> [ encodeListLen 1, enc a ]
    //   Left (MismatchEraInfo err) ->
    //     [ encodeListLen 2
    //     , encodeNS encodeName era1                      -- SingleEraInfo (tx)
    //     , encodeNS (encodeName . getLedgerEraInfo) era2  -- LedgerEraInfo
    //     ]
    //
    // with `encodeNS = [word8 index, value]` and
    // `encodeName = Serialise.encode . singleEraName` (a CBOR text).

    /// Golden: a Shelley (index 1) tx submitted to a Conway (index 6) ledger.
    ///
    /// `array(2)[ array(2)[1,"Shelley"], array(2)[6,"Conway"] ]`
    #[test]
    fn test_encode_wrong_era_golden() {
        let err = TxValidationError::HardForkApplyTxErrWrongEra {
            tx_era_index: 1,
            tx_era_name: "Shelley".to_string(),
            ledger_era_index: 6,
            ledger_era_name: "Conway".to_string(),
        };
        let bytes = encode_apply_tx_err(&err, 1);

        let mut want: Vec<u8> = vec![0x82]; // array(2) — the Left branch
        want.extend([0x82, 0x01]); // era1: array(2)[1, ...]
        want.push(0x67); // text(7)
        want.extend(b"Shelley");
        want.extend([0x82, 0x06]); // era2: array(2)[6, ...]
        want.push(0x66); // text(6)
        want.extend(b"Conway");

        assert_eq!(
            bytes, want,
            "HardForkApplyTxErrWrongEra must be array(2) of two encodeNS values"
        );
    }

    /// The wrong-era reply must NOT use the array(1) era-tagged shape that every
    /// ledger predicate failure uses. Encoding it as a predicate failure would
    /// make cardano-cli parse an era name where it expects a failure list.
    #[test]
    fn wrong_era_is_not_encoded_as_a_ledger_predicate_failure() {
        let wrong_era = TxValidationError::HardForkApplyTxErrWrongEra {
            tx_era_index: 1,
            tx_era_name: "Shelley".to_string(),
            ledger_era_index: 6,
            ledger_era_name: "Conway".to_string(),
        };
        let ordinary = TxValidationError::InsufficientCollateral {
            balance: 0,
            required: 1,
        };

        assert_eq!(
            encode_apply_tx_err(&wrong_era, 6)[0],
            0x82,
            "wrong-era is the Left branch: top level array(2)"
        );
        assert_eq!(
            encode_apply_tx_err(&ordinary, 6)[0],
            0x81,
            "an ordinary predicate failure is the Right branch: top level array(1)"
        );
    }

    /// Field ORDER is pinned by `mkEraMismatch`: `SingleEraInfo` is the
    /// TRANSACTION's era and `LedgerEraInfo` the LEDGER's, and
    /// `encodeEitherMismatch` emits era1 (SingleEraInfo) first. Swapping them
    /// would mislabel which side is wrong — the reply would still decode, so only
    /// an explicit assertion catches it.
    #[test]
    fn wrong_era_emits_transaction_era_before_ledger_era() {
        let err = TxValidationError::HardForkApplyTxErrWrongEra {
            tx_era_index: 4,
            tx_era_name: "Alonzo".to_string(),
            ledger_era_index: 6,
            ledger_era_name: "Conway".to_string(),
        };
        let bytes = encode_apply_tx_err(&err, 4);

        // bytes[0]=array(2); bytes[1..]=first encodeNS.
        assert_eq!(bytes[1], 0x82, "first element is an encodeNS array(2)");
        assert_eq!(
            bytes[2], 0x04,
            "the TRANSACTION's era index (Alonzo=4) must come FIRST"
        );
        let rest = &bytes[3..];
        assert_eq!(rest[0], 0x66, "text(6)");
        assert_eq!(&rest[1..7], b"Alonzo");
        assert_eq!(rest[7], 0x82, "second element is an encodeNS array(2)");
        assert_eq!(
            rest[8], 0x06,
            "the LEDGER's era index (Conway=6) must come SECOND"
        );
    }

    // ── #1026: `DisallowedProposalDuringBootstrap` (Ledger tag 3, GOV tag 12) ──

    /// CBOR golden: `DisallowedProposalDuringBootstrap` carrying a
    /// `TreasuryWithdrawals` proposal — a bootstrap-DISALLOWED action type.
    ///
    /// Haskell: `DisallowedProposalDuringBootstrap (ProposalProcedure era)`, the
    /// identical one-field `Sum` shape as tag 8, so the payload is the whole
    /// proposal and the only difference from `test_encode_invalid_prev_gov_
    /// action_id_golden` is the constructor tag (12 vs 8) and the action.
    #[test]
    fn test_encode_disallowed_proposal_during_bootstrap_golden() {
        use dugite_primitives::hash::Hash32;
        use dugite_primitives::transaction::{Anchor, GovAction, ProposalProcedure};
        use dugite_primitives::value::Lovelace;

        let return_addr: Vec<u8> = std::iter::once(0xE1)
            .chain(std::iter::repeat_n(0x11, 28))
            .collect();
        let proposal = ProposalProcedure {
            deposit: Lovelace(1_000_000),
            return_addr,
            gov_action: GovAction::InfoAction,
            anchor: Anchor {
                url: "https://x".to_string(),
                data_hash: Hash32::from_bytes([0xAA; 32]),
            },
        };
        let err = TxValidationError::DisallowedProposalDuringBootstrap {
            action_index: 0,
            action_type: "TreasuryWithdrawals".to_string(),
            proposal: Box::new(proposal),
        };

        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        encode_conway_ledger_pred_failure(&mut enc, &err);

        let mut expected = vec![
            0x82, 0x03, // ConwayLedgerPredFailure: array(2)[3, ...]
            0x82, 0x0c, // ConwayGovPredFailure: array(2)[12, ...]
            0x84, // ProposalProcedure: array(4)
            0x1a, 0x00, 0x0f, 0x42, 0x40, // deposit = 1_000_000
            0x58, 0x1d, // return_addr: bstr(29)
        ];
        expected.push(0xe1);
        expected.extend(std::iter::repeat_n(0x11u8, 28));
        expected.extend([0x81, 0x06]); // gov_action payload
        expected.push(0x82);
        expected.push(0x69);
        expected.extend(b"https://x");
        expected.push(0x58);
        expected.push(0x20);
        expected.extend([0xAAu8; 32]);

        assert_eq!(
            buf, expected,
            "DisallowedProposalDuringBootstrap must be a byte-exact GOV tag-12 frame"
        );
    }

    /// The whole point of #1026's wire half: this must NOT degrade to the
    /// generic `ConwayMempoolFailure` (Ledger tag 7) fallback that #979/#1050
    /// were about. Asserts the Ledger and GOV tags directly rather than merely
    /// "some bytes were produced".
    #[test]
    fn disallowed_proposal_during_bootstrap_is_not_a_generic_mempool_failure() {
        use dugite_primitives::hash::Hash32;
        use dugite_primitives::transaction::{Anchor, GovAction, ProposalProcedure};
        use dugite_primitives::value::Lovelace;

        let proposal = ProposalProcedure {
            deposit: Lovelace(42),
            return_addr: std::iter::once(0xE1)
                .chain(std::iter::repeat_n(0x22, 28))
                .collect(),
            gov_action: GovAction::InfoAction,
            anchor: Anchor {
                url: "u".to_string(),
                data_hash: Hash32::from_bytes([0x01; 32]),
            },
        };
        let err = TxValidationError::DisallowedProposalDuringBootstrap {
            action_index: 3,
            action_type: "NoConfidence".to_string(),
            proposal: Box::new(proposal),
        };

        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        encode_conway_ledger_pred_failure(&mut enc, &err);

        assert_eq!(buf[0], 0x82, "must be array(2)[LedgerTag, inner]");
        assert_eq!(
            buf[1], 0x03,
            "Ledger tag must be 3 (ConwayGovFailure), NOT 7 (ConwayMempoolFailure) — \
             a typed GOV frame is the entire point of #1026's wire half"
        );
        assert_eq!(buf[2], 0x82, "inner must be array(2)[GovTag, payload]");
        assert_eq!(buf[3], 0x0c, "GOV tag must be 12");
    }

    // ── Issue #915: `InvalidPrevGovActionId` (Ledger tag 3, GOV tag 8) ──

    /// CBOR golden: `InvalidPrevGovActionId` with an `InfoAction` proposal.
    ///
    /// Exercises the worked example from dugite issue #915: deposit
    /// 1,000,000 lovelace; mainnet keyhash return address with credential
    /// `0x11` x 28; `InfoAction`; anchor url `"https://x"`, hash `0xAA` x 32.
    /// Wire (bypassing the outer HFC/era wrapper, i.e. just the
    /// `ConwayLedgerPredFailure`):
    ///
    /// ```text
    /// 8203820884 1a000f4240 581de1<11x28> 8106 82 6968747470733a2f2f78 5820<aax32>
    /// ```
    ///
    /// = `array(2)[3, array(2)[8, array(4)[1000000, bstr(29), [6], [url, hash]]]]`
    #[test]
    fn test_encode_invalid_prev_gov_action_id_golden() {
        use dugite_primitives::hash::Hash32;
        use dugite_primitives::transaction::{Anchor, GovAction, ProposalProcedure};
        use dugite_primitives::value::Lovelace;

        let return_addr: Vec<u8> = std::iter::once(0xE1)
            .chain(std::iter::repeat_n(0x11, 28))
            .collect();
        let proposal = ProposalProcedure {
            deposit: Lovelace(1_000_000),
            return_addr,
            gov_action: GovAction::InfoAction,
            anchor: Anchor {
                url: "https://x".to_string(),
                data_hash: Hash32::from_bytes([0xAA; 32]),
            },
        };
        let err = TxValidationError::InvalidPrevGovActionId {
            action_index: 0,
            action_type: "InfoAction".to_string(),
            prev_action_id: None,
            proposal: Box::new(proposal),
        };

        // Encode just the `ConwayLedgerPredFailure` sub-tree (bypassing the
        // outer HFC/era wrapper) to assert the exact worked-example bytes.
        let mut buf = Vec::new();
        let mut enc = Encoder::new(&mut buf);
        encode_conway_ledger_pred_failure(&mut enc, &err);

        let mut expected = vec![
            0x82, 0x03, // ConwayLedgerPredFailure: array(2)[3, ...]
            0x82, 0x08, // ConwayGovPredFailure: array(2)[8, ...]
            0x84, // ProposalProcedure: array(4)
            0x1a, 0x00, 0x0f, 0x42, 0x40, // deposit = 1_000_000
            0x58, 0x1d, // return_addr: bstr(29)
        ];
        expected.push(0xe1); // mainnet keyhash reward-account header
        expected.extend(std::iter::repeat_n(0x11u8, 28));
        expected.extend([0x81, 0x06]); // gov_action: InfoAction = array(1)[6]
        expected.push(0x82); // anchor: array(2)
        expected.push(0x69); // text(9)
        expected.extend(b"https://x");
        expected.push(0x58);
        expected.push(0x20); // bstr(32)
        expected.extend([0xAAu8; 32]);

        assert_eq!(buf, expected, "InvalidPrevGovActionId must be byte-exact");
    }

    /// Full-envelope check: `InvalidPrevGovActionId` through
    /// `encode_apply_tx_err` decodes with the correct Ledger/GOV tags and
    /// round-trips the deposit + gov_action fields.
    #[test]
    fn test_encode_invalid_prev_gov_action_id_full_envelope() {
        use dugite_primitives::hash::Hash32;
        use dugite_primitives::transaction::{Anchor, GovAction, ProposalProcedure};
        use dugite_primitives::value::Lovelace;

        let return_addr: Vec<u8> = std::iter::once(0xE0)
            .chain(std::iter::repeat_n(0x22, 28))
            .collect();
        let proposal = ProposalProcedure {
            deposit: Lovelace(500_000_000),
            return_addr,
            gov_action: GovAction::InfoAction,
            anchor: Anchor {
                url: "https://example.com".to_string(),
                data_hash: Hash32::from_bytes([0xBB; 32]),
            },
        };
        let err = TxValidationError::InvalidPrevGovActionId {
            action_index: 1,
            action_type: "InfoAction".to_string(),
            prev_action_id: None,
            proposal: Box::new(proposal),
        };
        let bytes = encode_apply_tx_err(&err, 6);

        let (era, n) = decode_outer(&bytes);
        assert_eq!(era, 6);
        assert_eq!(n, 1);

        let mut dec = Decoder::new(&bytes);
        let _ = dec.array().unwrap();
        let _ = dec.array().unwrap();
        let _ = dec.u16().unwrap();
        let _ = dec.array().unwrap();

        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 3, "Ledger tag 3 = ConwayGovFailure");
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u8().unwrap(), 8, "GOV tag 8 = InvalidPrevGovActionId");

        // The whole ProposalProcedure is the single payload item.
        assert_eq!(dec.array().unwrap(), Some(4));
        let deposit = dec.u64().unwrap();
        assert_eq!(deposit, 500_000_000);
        let addr = dec.bytes().unwrap();
        assert_eq!(addr.len(), 29);
        assert_eq!(addr[0], 0xE0);
        // gov_action: InfoAction = array(1)[6]
        assert_eq!(dec.array().unwrap(), Some(1));
        assert_eq!(dec.u8().unwrap(), 6);
        // anchor: array(2)[url, hash]
        assert_eq!(dec.array().unwrap(), Some(2));
        let url = dec.str().unwrap();
        assert_eq!(url, "https://example.com");
        let hash = dec.bytes().unwrap();
        assert_eq!(hash, &[0xBBu8; 32][..]);
    }

    /// Round-trip: encode → decode via the n2c_client decoder. The generic
    /// `ConwayGovPredFailure` fallback (no dedicated tag-8 decode arm yet)
    /// must still name the tag rather than erroring out or panicking.
    #[test]
    fn test_roundtrip_invalid_prev_gov_action_id_through_n2c_decoder() {
        use dugite_primitives::hash::Hash32;
        use dugite_primitives::transaction::{Anchor, GovAction, ProposalProcedure};
        use dugite_primitives::value::Lovelace;

        let return_addr: Vec<u8> = std::iter::once(0xE1)
            .chain(std::iter::repeat_n(0x33, 28))
            .collect();
        let proposal = ProposalProcedure {
            deposit: Lovelace(42),
            return_addr,
            gov_action: GovAction::InfoAction,
            anchor: Anchor {
                url: "https://y".to_string(),
                data_hash: Hash32::from_bytes([0xCC; 32]),
            },
        };
        let err = TxValidationError::InvalidPrevGovActionId {
            action_index: 0,
            action_type: "InfoAction".to_string(),
            prev_action_id: None,
            proposal: Box::new(proposal),
        };
        let bytes = encode_apply_tx_err(&err, 6);

        let mut dec = Decoder::new(&bytes);
        let reason = crate::n2c_client::decode_reject_reason(&mut dec).unwrap();
        assert!(
            reason.contains("tag=8"),
            "must name GOV tag 8, got: {reason}"
        );
    }
}

/// Reject-reason payloads that carry a ledger `Map`/`Set` list their elements
/// in the ledger's key order: `AccountAddress` = (network, credential) and
/// `Credential` = script before key (cardano-ledger `95b369053fd3`,
/// `Address.hs:183-187`, `Credential.hs:98-101`, `Procedures.hs:351-355`),
/// whatever order the validator found them in.
#[cfg(test)]
mod ledger_order_tests {
    use super::*;
    use minicbor::Decoder;

    /// The Conway ledger failure's bytes, past the HFC and era wrappers.
    fn ledger_failure_bytes(err: &TxValidationError) -> Vec<u8> {
        let bytes = encode_apply_tx_err(err, 6);
        let mut dec = Decoder::new(&bytes);
        assert_eq!(dec.array().unwrap(), Some(1), "HFC wrapper");
        assert_eq!(dec.array().unwrap(), Some(2), "[era_id, failures]");
        assert_eq!(dec.u16().unwrap(), 6, "Conway era id");
        assert_eq!(dec.array().unwrap(), Some(1), "exactly one failure");
        bytes[dec.position()..].to_vec()
    }

    fn acct(header: u8, fill: u8) -> Vec<u8> {
        let mut v = vec![header];
        v.extend_from_slice(&[fill; 28]);
        v
    }

    /// Where each needle first occurs in `bytes`.
    fn positions(bytes: &[u8], needles: &[Vec<u8>]) -> Vec<usize> {
        needles
            .iter()
            .map(|n| {
                bytes
                    .windows(n.len())
                    .position(|w| w == n.as_slice())
                    .unwrap_or_else(|| panic!("{} not in the payload", hex::encode(n)))
            })
            .collect()
    }

    fn assert_ascending(bytes: &[u8], in_order: &[Vec<u8>], what: &str) {
        let p = positions(bytes, in_order);
        assert!(
            p.windows(2).all(|w| w[0] < w[1]),
            "{what}: elements are not in ledger order: positions {p:?}"
        );
    }

    /// Raw-byte (validator) order, which is NOT the ledger's.
    fn byte_order() -> Vec<Vec<u8>> {
        vec![acct(0xe0, 3), acct(0xe1, 1), acct(0xf0, 4), acct(0xf1, 2)]
    }

    /// network first, then script before key.
    fn ledger_order() -> Vec<Vec<u8>> {
        vec![acct(0xf0, 4), acct(0xe0, 3), acct(0xf1, 2), acct(0xe1, 1)]
    }

    fn hexes(v: &[Vec<u8>]) -> Vec<String> {
        v.iter().map(hex::encode).collect()
    }

    #[test]
    fn withdrawal_maps_and_sets_list_accounts_in_ledger_order() {
        let accts = hexes(&byte_order());
        let want = ledger_order();
        let wd: Vec<(String, u64)> = accts.iter().map(|a| (a.clone(), 7)).collect();

        assert_ascending(
            &ledger_failure_bytes(&TxValidationError::WithdrawalsMissingAccounts {
                missing: wd.clone(),
            }),
            &want,
            "WithdrawalsMissingAccounts",
        );
        assert_ascending(
            &ledger_failure_bytes(&TxValidationError::IncompleteWithdrawals {
                mismatches: accts.iter().map(|a| (a.clone(), 1, 2)).collect(),
            }),
            &want,
            "IncompleteWithdrawals",
        );
        assert_ascending(
            &ledger_failure_bytes(&TxValidationError::WrongNetworkWithdrawal {
                expected: 0,
                accounts: accts.clone(),
            }),
            &want,
            "WrongNetworkWithdrawal",
        );
        assert_ascending(
            &ledger_failure_bytes(&TxValidationError::TreasuryWithdrawalsNetworkIdMismatch {
                accounts: accts.clone(),
                network: 0,
            }),
            &want,
            "TreasuryWithdrawalsNetworkIdMismatch",
        );
        assert_ascending(
            &ledger_failure_bytes(
                &TxValidationError::TreasuryWithdrawalReturnAccountsDoNotExist {
                    accounts: accts.clone(),
                },
            ),
            &want,
            "TreasuryWithdrawalReturnAccountsDoNotExist",
        );
        assert_ascending(
            &ledger_failure_bytes(&TxValidationError::ZeroTreasuryWithdrawalsGOV {
                withdrawals: wd,
                policy_hash: None,
            }),
            &want,
            "ZeroTreasuryWithdrawalsGOV",
        );
    }

    /// `(disc, hash byte)` voters in validator order; ledger order is
    /// CC script, CC key, DRep script, DRep key, pool.
    #[test]
    fn voter_lists_are_in_ledger_voter_order() {
        let h = |b: u8| hex::encode([b; 28]);
        let voters = vec![
            (2u8, h(0x02)),
            (4u8, h(0x05)),
            (0u8, h(0x00)),
            (3u8, h(0x03)),
            (1u8, h(0x01)),
        ];
        let want: Vec<Vec<u8>> = [0x01u8, 0x00, 0x03, 0x02, 0x05]
            .iter()
            .map(|b| vec![*b; 28])
            .collect();
        assert_ascending(
            &ledger_failure_bytes(&TxValidationError::VotersDoNotExist {
                voters: voters.clone(),
            }),
            &want,
            "VotersDoNotExist",
        );
        let action = format!("{}#0", hex::encode([0x77u8; 32]));
        let pairs: Vec<(u8, String, String)> = voters
            .iter()
            .map(|(d, c)| (*d, c.clone(), action.clone()))
            .collect();
        assert_ascending(
            &ledger_failure_bytes(&TxValidationError::DisallowedVoters {
                violations: pairs.clone(),
            }),
            &want,
            "DisallowedVoters",
        );
        assert_ascending(
            &ledger_failure_bytes(&TxValidationError::DisallowedVotesDuringBootstrap {
                violations: pairs,
            }),
            &want,
            "DisallowedVotesDuringBootstrap",
        );
    }

    #[test]
    fn credential_collections_are_script_first() {
        let key = typed_hex(0x01, false);
        let script = typed_hex(0x02, true);
        let want = vec![vec![0x02u8; 28], vec![0x01u8; 28]];
        assert_ascending(
            &ledger_failure_bytes(&TxValidationError::ConflictingCommitteeUpdate {
                credentials: vec![key.clone(), script.clone()],
            }),
            &want,
            "ConflictingCommitteeUpdate",
        );
        assert_ascending(
            &ledger_failure_bytes(&TxValidationError::ExpirationEpochTooSmall {
                members: vec![(key, 1), (script, 2)],
            }),
            &want,
            "ExpirationEpochTooSmall",
        );
        assert_ascending(
            &ledger_failure_bytes(&TxValidationError::UnelectedCommitteeVoters {
                hot_credentials: vec![
                    (0, hex::encode([0x01u8; 28])),
                    (1, hex::encode([0x02u8; 28])),
                ],
            }),
            &want,
            "UnelectedCommitteeVoters",
        );
    }

    fn typed_hex(byte: u8, script: bool) -> String {
        let mut v = vec![byte; 28];
        v.push(u8::from(script));
        v.extend_from_slice(&[0u8; 3]);
        hex::encode(v)
    }
}

/// Byte-exact checks for the typed UTXOW failures that used to leave the node as
/// the generic `ConwayMempoolFailure`. Every expected frame is written out by
/// hand from the `EncCBOR (ConwayUtxowPredFailure era)` instance at cardano-ledger
/// 95b369053f (`Conway/Rules/Utxow.hs:236-256`), never produced by the encoder.
#[cfg(test)]
mod typed_utxow_failures {
    use super::*;
    use minicbor::Decoder;

    fn ledger_failure_bytes(err: &TxValidationError) -> Vec<u8> {
        let bytes = encode_apply_tx_err(err, 6);
        let mut dec = Decoder::new(&bytes);
        assert_eq!(dec.array().unwrap(), Some(1), "HFC wrapper");
        assert_eq!(dec.array().unwrap(), Some(2), "[era_id, failures]");
        assert_eq!(dec.u16().unwrap(), 6, "Conway era id");
        assert_eq!(dec.array().unwrap(), Some(1), "exactly one failure");
        bytes[dec.position()..].to_vec()
    }

    fn check(err: &TxValidationError, want: &str) {
        assert_eq!(hex::encode(ledger_failure_bytes(err)), want);
    }

    fn h(byte: u8, len: usize) -> String {
        hex::encode(vec![byte; len])
    }

    /// `InvalidWitnessesUTXOW (NonEmpty (VKey Witness))`: `[1, [1, [vkey, ..]]]`,
    /// a plain list (not a set) of raw 32-byte keys, in the order given.
    #[test]
    fn invalid_witnesses_is_a_list_of_raw_vkeys_in_report_order() {
        let err = TxValidationError::InvalidWitnessesUTXOW {
            vkeys: vec![h(0x22, 32), h(0x11, 32)],
        };
        check(
            &err,
            &format!("82018201825820{}5820{}", h(0x22, 32), h(0x11, 32)),
        );
    }

    /// `MissingVKeyWitnessesUTXOW (NonEmptySet (KeyHash Witness))`: tag 258 over a
    /// list, members ascending and each once, whatever order they were gathered in.
    #[test]
    fn missing_vkey_witnesses_is_one_sorted_deduplicated_set() {
        let err = TxValidationError::MissingVKeyWitnessesUTXOW {
            key_hashes: vec![h(0x33, 28), h(0x11, 28), h(0x33, 28)],
        };
        // [1, [2, 258([h11, h33])]]
        check(
            &err,
            &format!("82018202d9010282581c{}581c{}", h(0x11, 28), h(0x33, 28)),
        );
    }

    #[test]
    fn missing_script_witnesses_is_one_sorted_deduplicated_set() {
        let err = TxValidationError::MissingScriptWitnessesUTXOW {
            script_hashes: vec![h(0x22, 28), h(0x22, 28)],
        };
        check(&err, &format!("82018203d9010281581c{}", h(0x22, 28)));
    }

    /// An unparseable hash must never be shipped as a typed set with a member
    /// missing: it falls back to the generic failure.
    #[test]
    fn a_malformed_hash_in_a_witness_set_falls_back_to_generic() {
        let err = TxValidationError::MissingVKeyWitnessesUTXOW {
            key_hashes: vec![h(0x11, 28), "zz".into()],
        };
        let got = ledger_failure_bytes(&err);
        let mut d = Decoder::new(&got);
        assert_eq!(d.array().unwrap(), Some(2));
        assert_eq!(d.u8().unwrap(), 7, "ConwayMempoolFailure");
    }

    /// `MissingTxBodyMetadataHash TxAuxDataHash` is `[1, [5, bstr32]]` and
    /// `MissingTxMetadata TxAuxDataHash` is `[1, [6, bstr32]]`.
    #[test]
    fn metadata_hash_failures_carry_the_32_byte_hash() {
        check(
            &TxValidationError::MissingTxBodyMetadataHashUTXOW { hash: h(0xaa, 32) },
            &format!("820182055820{}", h(0xaa, 32)),
        );
        check(
            &TxValidationError::MissingTxMetadataUTXOW { hash: h(0xbb, 32) },
            &format!("820182065820{}", h(0xbb, 32)),
        );
    }

    /// `MissingRedeemers (NonEmpty (PlutusPurpose AsItem, ScriptHash))`: a spending
    /// purpose is `[0, TxIn]` and the element is `[purpose, scriptHash]`.
    #[test]
    fn missing_redeemers_names_a_spent_input() {
        let err = TxValidationError::MissingRedeemersUTXOW {
            entries: vec![(
                PlutusPurposeItem::Spending {
                    tx_in: format!("{}#1", h(0x44, 32)),
                },
                h(0x55, 28),
            )],
        };
        check(
            &err,
            // [1, [10, [ [[0, [txid, 1]], scriptHash] ]]]
            &format!("8201820a81828200825820{}01581c{}", h(0x44, 32), h(0x55, 28)),
        );
    }
}

/// Byte-exact checks for the typed UTXO failures of the second batch. Each expected
/// frame is written by hand from the `EncCBOR (ConwayUtxoPredFailure era)` instance
/// (`Conway/Rules/Utxo.hs:324-348`) and the context-error instances
/// (`Conway/TxInfo.hs:252-269`, `Babbage/TxInfo.hs:294-316`) at cardano-ledger 95b369053f.
#[cfg(test)]
mod typed_utxo_failures {
    use super::*;
    use dugite_primitives::value::AssetName;
    use minicbor::Decoder;
    use std::collections::BTreeMap;

    fn ledger_failure_hex(err: &TxValidationError) -> String {
        let bytes = encode_apply_tx_err(err, 6);
        let mut dec = Decoder::new(&bytes);
        assert_eq!(dec.array().unwrap(), Some(1));
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u16().unwrap(), 6);
        assert_eq!(dec.array().unwrap(), Some(1), "exactly one failure");
        hex::encode(&bytes[dec.position()..])
    }

    /// `ExUnitsTooBigUTxO`: `[14, max, total]`, each `[mem, steps]` — the maximum FIRST
    /// (`swapMismatch`), the transaction's total second.
    #[test]
    fn ex_units_too_big_is_max_then_total() {
        let err = TxValidationError::ExUnitsExceeded {
            total_mem: 20,
            total_steps: 30,
            max_mem: 10,
            max_steps: 40,
        };
        // [1,[0,[14,[10,40],[20,30]]]]
        assert_eq!(
            ledger_failure_hex(&err),
            "8201820083 0e 820a1828 8214181e".replace(' ', "")
        );
    }

    /// `ValueNotConservedUTxO`: `[6, consumed, produced]`; an ADA-only side is a bare
    /// coin, a side with tokens is `[coin, {policy: {asset: qty}}]`.
    #[test]
    fn value_not_conserved_carries_both_full_values() {
        use dugite_primitives::value::WideValue;
        let one = |q: u128| {
            BTreeMap::from([(
                dugite_primitives::hash::Hash28::from_bytes([0xaa; 28]),
                BTreeMap::from([(AssetName::new(b"T".to_vec()).unwrap(), q)]),
            )])
        };
        let err = TxValidationError::ValueNotConserved {
            inputs: 7,
            outputs: 7,
            fee: 0,
            consumed: WideValue {
                coin: 7,
                multi_asset: one(5),
            },
            produced: WideValue {
                coin: 9,
                multi_asset: BTreeMap::new(),
            },
        };
        // [1,[0,[6, [7,{h28:{"T":5}}], 9]]]
        assert_eq!(
            ledger_failure_hex(&err),
            format!("82018200830682 07a1581c{}a1415405 09", "aa".repeat(28)).replace(' ', "")
        );
    }

    /// A sum above `u64::MAX` is Haskell's `Integer`: a CBOR tag-2 bignum, never a clamp to
    /// `u64::MAX` (which hid a different imbalance behind the same bytes). `2^64 + 5` is
    /// `c2 49 01 00 00 00 00 00 00 00 05`; `2^64 - 1` stays a plain unsigned.
    #[test]
    fn value_not_conserved_sums_above_u64_are_bignums_not_clamped() {
        use dugite_primitives::value::WideValue;
        let big = (u64::MAX as u128) + 6;
        let err = TxValidationError::ValueNotConserved {
            inputs: u64::MAX,
            outputs: 0,
            fee: 0,
            consumed: WideValue {
                coin: 3,
                multi_asset: BTreeMap::from([(
                    dugite_primitives::hash::Hash28::from_bytes([0xaa; 28]),
                    BTreeMap::from([(AssetName::new(b"T".to_vec()).unwrap(), big)]),
                )]),
            },
            produced: WideValue {
                coin: u64::MAX as u128,
                multi_asset: BTreeMap::new(),
            },
        };
        assert_eq!(
            ledger_failure_hex(&err),
            format!(
                "82018200830682 03a1581c{}a14154c249010000000000000005 1bffffffffffffffff",
                "aa".repeat(28)
            )
            .replace(' ', "")
        );
    }

    /// The failures with a `NonEmpty` list: definite up to 23 entries and indefinite above
    /// (`encodeList`, cardano-ledger-binary `Encoding/Encoder.hs` L492-507, rev 8af7a3a915;
    /// `Conway/Rules/Gov.hs` L262-298, `Conway/TxInfo.hs` L269). An entry that does not parse
    /// gives the generic failure, never a list with another count than its head.
    #[test]
    fn lists_of_failures_go_indefinite_above_23_entries() {
        let bytes32 = |i: usize| [i as u8; 32];
        let bytes28 = |i: usize| [i as u8; 28];
        let action = |i: usize| format!("{}#5", hex::encode(bytes32(i)));
        let key = |i: usize| (2u8, hex::encode(bytes28(i)));
        let vote = |i: usize| (2u8, hex::encode(bytes28(i)), action(i));

        // The entries on the wire.
        let action_wire = |i| [&[0x82, 0x58, 0x20][..], &bytes32(i), &[5]].concat();
        let key_wire = |i| [&[0x82, 2, 0x58, 0x1c][..], &bytes28(i)].concat();
        let vote_wire = |i| [&[0x82][..], &key_wire(i), &action_wire(i)].concat();

        type Failure<'a> = &'a dyn Fn(usize) -> TxValidationError;
        type Wire<'a> = &'a dyn Fn(usize) -> Vec<u8>;
        let cases: [(&[u8], Failure, Wire); 6] = [
            (
                &[0x82, 3, 0x82, 0],
                &|n| TxValidationError::GovActionsDoNotExist {
                    action_ids: (0..n).map(action).collect(),
                },
                &action_wire,
            ),
            (
                &[0x82, 3, 0x82, 5],
                &|n| TxValidationError::DisallowedVoters {
                    violations: (0..n).map(vote).collect(),
                },
                &vote_wire,
            ),
            (
                &[0x82, 3, 0x82, 9],
                &|n| TxValidationError::VotingOnExpiredGovAction {
                    expired_votes: (0..n).map(vote).collect(),
                },
                &vote_wire,
            ),
            (
                &[0x82, 3, 0x82, 14],
                &|n| TxValidationError::VotersDoNotExist {
                    voters: (0..n).map(key).collect(),
                },
                &key_wire,
            ),
            (
                &[0x82, 3, 0x82, 18],
                &|n| TxValidationError::UnelectedCommitteeVoters {
                    // A hot credential has the tags 0 and 1; the tag is written as it is.
                    hot_credentials: (0..n).map(key).collect(),
                },
                &key_wire,
            ),
            (
                &[0x82, 1, 0x82, 0, 0x82, 0, 0x82, 1, 0x81, 0x82, 3, 0x82, 15],
                &|n| TxValidationError::ReferenceInputsNotDisjointFromInputs {
                    inputs: (0..n).map(action).collect(),
                },
                &action_wire,
            ),
        ];
        for (before, failure, wire) in cases {
            for n in [1usize, 23, 24, 100] {
                let entries = (0..n).map(wire).collect::<Vec<_>>().concat();
                let want = if n <= 23 {
                    [before, &[0x80 | n as u8], &entries].concat()
                } else {
                    [before, &[0x9f], &entries, &[0xff]].concat()
                };
                let err = failure(n);
                assert_eq!(ledger_failure_hex(&err), hex::encode(want), "{n}: {err:?}");

                // The client shows each of them.
                let whole = encode_apply_tx_err(&err, 6);
                let text =
                    crate::n2c_client::decode_reject_reason(&mut Decoder::new(&whole)).unwrap();
                for i in 0..n {
                    let hash = hex::encode(bytes28(i));
                    assert!(text.contains(&hash), "{n}, {i}: {text}");
                }
            }
        }

        let bad = "not-hex".to_string();
        for err in [
            TxValidationError::GovActionsDoNotExist {
                action_ids: vec![action(1), bad.clone()],
            },
            TxValidationError::DisallowedVoters {
                violations: vec![vote(1), (2, bad.clone(), action(2))],
            },
            TxValidationError::VotingOnExpiredGovAction {
                expired_votes: vec![vote(1), (2, key(2).1, bad.clone())],
            },
            TxValidationError::VotersDoNotExist {
                voters: vec![key(1), (2, bad.clone())],
            },
            TxValidationError::UnelectedCommitteeVoters {
                hot_credentials: vec![key(1), (0, bad.clone())],
            },
            TxValidationError::ReferenceInputsNotDisjointFromInputs {
                inputs: vec![action(1), bad.clone()],
            },
        ] {
            let got = ledger_failure_hex(&err);
            assert!(got.starts_with("8207"), "{err:?} is ConwayMempoolFailure");
        }
    }

    /// More than 23 failures: the top-level `[ConwayLedgerPredFailure]` list is
    /// indefinite-length (`9f .. ff`), like every other `variableListLenEncoding` list.
    #[test]
    fn the_failure_list_goes_indefinite_above_23_entries() {
        for (n, indefinite) in [(23usize, false), (24, true)] {
            let errors: Vec<TxValidationError> =
                (0..n).map(|_| TxValidationError::NoInputs).collect();
            let bytes = encode_apply_tx_err(&TxValidationError::Multiple(errors), 6);
            let mut dec = Decoder::new(&bytes);
            dec.array().unwrap();
            dec.array().unwrap();
            dec.u16().unwrap();
            let len = dec.array().unwrap();
            assert_eq!(len.is_none(), indefinite, "{n} failures");
            if indefinite {
                assert_eq!(*bytes.last().unwrap(), 0xff, "break");
            }
        }
    }

    /// `IncorrectTotalCollateralField`: `[20, balance, declared]` with the BALANCE itself
    /// (`Babbage/Rules/Utxo.hs:315`), also when it is negative.
    #[test]
    fn incorrect_total_collateral_carries_the_balance_not_the_difference() {
        let err = TxValidationError::CollateralMismatch {
            declared: 5_000_000,
            computed: 4_800_000,
        };
        assert_eq!(
            ledger_failure_hex(&err),
            "8201820083 14 1a00493e00 1a004c4b40".replace(' ', "")
        );
        let err = TxValidationError::CollateralMismatch {
            declared: 5,
            computed: -3,
        };
        // -3 = 0x22
        assert_eq!(
            ledger_failure_hex(&err),
            "8201820083 14 22 05".replace(' ', "")
        );
    }

    fn bad_translation(error: crate::ContextTranslationError) -> String {
        ledger_failure_hex(&TxValidationError::BadTranslation { error })
    }

    /// `[1,[0,[0,[1,[ [3, ctx] ]]]]]` prefix: Utxow 0 / Utxo 0 / Utxos 1 (CollectErrors),
    /// a one-element list, `BadTranslation` = 3.
    #[test]
    fn collect_errors_bad_translation_constructors() {
        use crate::ContextTranslationError as C;
        // The whole frame: Ledger 1 / Utxow 0 / Utxo 0 (UtxosFailure) / Utxos 1
        // (CollectErrors) / a one-element list / BadTranslation 3, then the context error.
        let frame = |ctx: &str| format!("82018200820082018182 03{ctx}").replace(' ', "");
        // CurrentTreasuryFieldNotSupported 5 -> [11, 5]
        assert_eq!(
            bad_translation(C::CurrentTreasuryFieldNotSupported(5)),
            frame("820b05")
        );
        // TreasuryDonationFieldNotSupported 5 -> [14, 5]
        assert_eq!(
            bad_translation(C::TreasuryDonationFieldNotSupported(5)),
            frame("820e05")
        );
        // InlineDatumsNotSupported (TxOutFromOutput 2) -> [8,[4,[1,2]]]
        assert_eq!(
            bad_translation(C::InlineDatumsNotSupported(
                crate::ContextTxOutSource::FromOutput { index: 2 }
            )),
            frame("8208820482 0102")
        );
        // TimeTranslationPastHorizon "x" -> [8,[7,"x"]]
        assert_eq!(
            bad_translation(C::TimeTranslationPastHorizon("x".into())),
            frame("820882076178")
        );
        // Voting / proposals carry the transaction's own bytes verbatim.
        assert_eq!(
            bad_translation(C::VotingProceduresFieldNotSupported { cbor: vec![0xa0] }),
            frame("820ca0")
        );
        assert_eq!(
            bad_translation(C::ProposalProceduresFieldNotSupported {
                cbor: vec![0xd9, 0x01, 0x02, 0x80]
            }),
            frame("820dd9010280")
        );
    }
}

/// Byte-exact checks for the remaining typed LEDGER/GOV failures (cardano-ledger
/// 95b369053f: `Conway/Rules/Ledger.hs:244-255`, `Conway/Rules/Gov.hs:258-292`).
#[cfg(test)]
mod typed_ledger_gov_failures {
    use super::*;
    use minicbor::Decoder;

    fn hex_of(err: &TxValidationError) -> String {
        let bytes = encode_apply_tx_err(err, 6);
        let mut dec = Decoder::new(&bytes);
        assert_eq!(dec.array().unwrap(), Some(1));
        assert_eq!(dec.array().unwrap(), Some(2));
        assert_eq!(dec.u16().unwrap(), 6);
        assert_eq!(dec.array().unwrap(), Some(1));
        hex::encode(&bytes[dec.position()..])
    }

    /// `ConwayTxRefScriptsSizeTooBig`: `[6, supplied (the total), expected (the maximum)]`.
    #[test]
    fn ref_scripts_size_too_big_is_total_then_maximum() {
        let err = TxValidationError::ConwayTxRefScriptsSizeTooBig {
            maximum: 204_800,
            actual: 204_801,
        };
        // [6, 204801, 204800]
        assert_eq!(hex_of(&err), "83061a00032001 1a00032000".replace(' ', ""));
    }

    /// `ProposalCantFollow (StrictMaybe GovPurposeId) (Mismatch RelGT ProtVer)`:
    /// `[3,[10, prev, newProtVer, prevProtVer]]`; `SNothing` is `[]`, `SJust x` is `[x]`.
    #[test]
    fn proposal_cant_follow_carries_the_strict_maybe_then_both_versions() {
        let err = TxValidationError::ProposalCantFollowGOV {
            prev_action_id: Some(format!("{}#2", "ab".repeat(32))),
            supplied: (11, 0),
            expected: (9, 1),
        };
        assert_eq!(
            hex_of(&err),
            format!("8203840a8182 5820{}02820b00820901", "ab".repeat(32)).replace(' ', "")
        );
        let err = TxValidationError::ProposalCantFollowGOV {
            prev_action_id: None,
            supplied: (11, 0),
            expected: (9, 1),
        };
        assert_eq!(hex_of(&err), "8203840a80820b00820901");
    }

    /// `GovActionsDoNotExist (NonEmpty GovActionId)`: the ids in the order given, a
    /// repeated id kept (one per vote), not grouped and not deduplicated.
    #[test]
    fn gov_actions_do_not_exist_keeps_order_and_duplicates() {
        let a = format!("{}#1", "aa".repeat(32));
        let b = format!("{}#0", "bb".repeat(32));
        let err = TxValidationError::GovActionsDoNotExist {
            action_ids: vec![b.clone(), a, b],
        };
        let id = |h: &str, ix: u8| format!("825820{}{:02x}", h.repeat(32), ix);
        // [3,[0,[id, id, id]]]
        assert_eq!(
            hex_of(&err),
            format!("8203820083{}{}{}", id("bb", 0), id("aa", 1), id("bb", 0))
        );
    }

    fn acct29(header: u8, fill: u8) -> String {
        hex::encode([&[header][..], &[fill; 28][..]].concat())
    }

    /// Ledger tag 9 payload, byte for byte: `{account: [supplied, expected]}`.
    #[test]
    fn incomplete_withdrawals_payload_is_a_map_of_supplied_expected_pairs() {
        let err = TxValidationError::IncompleteWithdrawals {
            mismatches: vec![(acct29(0xe0, 0x11), 5, 7)],
        };
        // [9, {h29: [5, 7]}]
        assert_eq!(
            hex_of(&err),
            format!("8209a1581d{}820507", "e0".to_string() + &"11".repeat(28))
        );
    }

    /// `encodeMap`: definite up to 23 entries, indefinite (`bf .. ff`) from 24, for both
    /// withdrawal maps.
    #[test]
    fn withdrawal_maps_go_indefinite_above_23_entries() {
        for (n, indefinite) in [(23usize, false), (24, true)] {
            let missing: Vec<(String, u64)> = (0..n).map(|i| (acct29(0xe0, i as u8), 1)).collect();
            let incomplete: Vec<(String, u64, u64)> =
                (0..n).map(|i| (acct29(0xe0, i as u8), 1, 2)).collect();
            for (what, err) in [
                (
                    "missing",
                    TxValidationError::WithdrawalsMissingAccounts { missing },
                ),
                (
                    "incomplete",
                    TxValidationError::IncompleteWithdrawals {
                        mismatches: incomplete,
                    },
                ),
            ] {
                let got = hex::decode(hex_of(&err)).unwrap();
                // [tag, map]: array header, tag byte, then the map header
                assert_eq!(
                    got[2] == 0xbf,
                    indefinite,
                    "{what} with {n} entries: header {:#x}",
                    got[2]
                );
                assert_eq!(*got.last().unwrap() == 0xff, indefinite, "{what} {n} break");
            }
        }
    }

    /// An account key that is not hex falls back to the generic failure; it is never
    /// shipped as the bytes of its text.
    #[test]
    fn a_withdrawal_key_that_is_not_hex_falls_back_to_generic() {
        for err in [
            TxValidationError::WithdrawalsMissingAccounts {
                missing: vec![("not-hex".into(), 1)],
            },
            TxValidationError::IncompleteWithdrawals {
                mismatches: vec![("not-hex".into(), 1, 2)],
            },
        ] {
            let got = hex::decode(hex_of(&err)).unwrap();
            assert_eq!(&got[..2], &[0x82, 0x07], "{err:?} is ConwayMempoolFailure");
        }
    }
}
