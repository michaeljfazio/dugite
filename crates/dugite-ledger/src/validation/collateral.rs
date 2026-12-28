//! Collateral validation (Rule 11).
//!
//! Collateral is required for all transactions that include Plutus scripts.
//! This module implements:
//! - Presence and count checks for collateral inputs
//! - Lookup of collateral UTxOs
//! - Multi-asset net-token check (collateral net must be pure ADA)
//! - `total_collateral` declaration matching
//! - Minimum collateral percentage enforcement (ceiling division, matching Haskell)
//! - Per-transaction execution-unit limit check
//! - Redeemer index bounds check (Rule 11b)
//! - Missing Spend redeemer for script-locked inputs (Rule 11c)
//! - Missing Reward redeemer for script-locked withdrawals (Rule 11c, Haskell `scriptsNeeded`)
//! - Missing Mint redeemer for Plutus minting policies (Rule 11c, Haskell `scriptsNeeded`)
//! - Missing Cert redeemer for script-credential certificates (Rule 11c, Haskell `conwayCertsNeeded`)
//! - Missing Vote redeemer for script-credential voters (Rule 11c, Haskell `conwayVotesNeeded`)
//! - Missing Propose redeemer for governed proposals with a policy_hash (Rule 11c)

use std::collections::{BTreeMap, HashMap, HashSet};

use dugite_primitives::credentials::Credential;
use dugite_primitives::hash::{Hash28, PolicyId};
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::redeemer_order::{
    ledger_ordered_voters, ledger_ordered_withdrawal_accounts,
};
use dugite_primitives::transaction::{
    Certificate, GovAction, Redeemer, RedeemerTag, ScriptRef, Transaction, TransactionBody, Voter,
};
use dugite_primitives::value::AssetName;

use crate::utxo::UtxoLookup;

use super::input_set::tx_in_set;
use super::scripts::compute_script_ref_hash;
use super::ValidationError;

/// Whether the collateral rules apply to `tx` ([`check_collateral`]).
///
/// To Conway they do `unless (null redeemers)` (`Alonzo/Rules/Utxo.hs:313-314`,
/// `Babbage/Rules/Utxo.hs:208-209`): a Plutus script alone does not ask for collateral. From
/// Dijkstra they do when ANY transaction of the batch has redeemers, a sub-transaction too
/// (`validateBatchCollateral`, `Dijkstra/Rules/Utxo.hs:258-275`, cardano-ledger 8af7a3a915);
/// the collateral is the top level's either way. Only Dijkstra has sub-transactions.
pub(super) fn needs_collateral(tx: &Transaction) -> bool {
    !tx.witness_set.redeemers.is_empty()
        || tx
            .body
            .sub_transactions
            .iter()
            .any(|sub| !sub.witness_set.redeemers.is_empty())
}

/// Validate all collateral-related rules for a transaction with redeemers (Rule 11).
///
/// Only called when [`needs_collateral`] is true.
pub(crate) fn check_collateral(
    tx: &Transaction,
    utxo_set: &dyn UtxoLookup,
    params: &ProtocolParameters,
    errors: &mut Vec<ValidationError>,
) {
    let body = &tx.body;

    // NOTE: `TooManyCollateralInputs` (max collateral inputs count) is
    // deliberately NOT checked here — see [`check_max_collateral_inputs`],
    // called unconditionally from `validate_transaction_with_pools_impl`.
    // Checking it here too would report the same failure twice.

    // Accumulate collateral value and multi-asset balances.
    //
    // `collateral_multi_asset` starts as the RAW sum of the collateral
    // INPUTS' multi-asset balances (never negative at this point — every
    // term added here comes straight from a resolved UTxO's `Value`). Once
    // `collateral_return` is folded in below it becomes the NETTED balance
    // used for the trigger check; the pre-netting snapshot taken right
    // after this loop is Haskell's `collateralBalance` / `sumAllValue
    // utxoCollateral`, needed for `CollateralContainsNonADA`'s payload
    // (#1050).
    let mut collateral_value = 0u64;
    let mut collateral_multi_asset: BTreeMap<PolicyId, BTreeMap<AssetName, i128>> = BTreeMap::new();
    let mut script_locked_inputs: Vec<String> = Vec::new();
    // Haskell's `utxoCollateral = Map.restrictKeys utxo collateral`: only the
    // collateral inputs that RESOLVE count, for the balance and for
    // `NoCollateralInputs` alike.
    let mut resolved_collateral_inputs = 0usize;

    // `collateral_inputs` is a `Set TxIn` too (same `decodeSet`): a pre-PV9
    // duplicate is one collateral input, counted once.
    for col_input in tx_in_set(&body.collateral) {
        // A missing collateral input is reported once, unconditionally, by
        // phase-1 Rule 2b (Haskell's bad-inputs check). Haskell's `feesOK`
        // sees `Map.restrictKeys utxo collateral`, which drops it silently,
        // so the balance checks below run over the inputs that DO resolve.
        if let Some(output) = utxo_set.lookup(col_input) {
            resolved_collateral_inputs += 1;
            // ScriptsNotPaidUTxO: collateral inputs must be at VKey (non-script) addresses.
            // Byron/bootstrap addresses are accepted. Script-locked UTxOs are rejected.
            let is_script_locked = match &output.address {
                dugite_primitives::address::Address::Base(b) => {
                    matches!(b.payment, Credential::Script(_))
                }
                dugite_primitives::address::Address::Enterprise(e) => {
                    matches!(e.payment, Credential::Script(_))
                }
                dugite_primitives::address::Address::Pointer(p) => {
                    matches!(p.payment, Credential::Script(_))
                }
                // Byron/Bootstrap addresses are VKey-locked — accepted as collateral
                _ => false,
            };
            if is_script_locked {
                script_locked_inputs.push(col_input.to_string());
            }

            collateral_value = collateral_value.saturating_add(output.value.coin.0);
            // Accumulate multi-asset from collateral inputs
            for (policy, assets) in &output.value.multi_asset {
                for (name, qty) in assets {
                    *collateral_multi_asset
                        .entry(*policy)
                        .or_default()
                        .entry(name.clone())
                        .or_insert(0) += *qty as i128;
                }
            }
        }
    }

    if !script_locked_inputs.is_empty() {
        errors.push(ValidationError::ScriptLockedCollateral {
            inputs: script_locked_inputs,
        });
    }

    // Haskell `utxoCollateralHasOnlyAda` — whether the collateral INPUTS
    // alone (before folding in `collateral_return`) carry no non-ADA
    // tokens. `collateral_multi_asset` is still the raw, un-netted
    // per-input sum at this point, so "empty" here means exactly that.
    let inputs_have_only_ada = collateral_multi_asset
        .values()
        .all(|assets| assets.values().all(|qty| *qty == 0));
    // Haskell `collateralBalance` / `sumAllValue utxoCollateral` — the raw
    // (un-netted) `Value` of the collateral inputs. Snapshotted here, before
    // `collateral_return` is folded into `collateral_multi_asset` below.
    let collateral_balance_value = dugite_primitives::value::Value {
        coin: dugite_primitives::value::Lovelace(collateral_value),
        multi_asset: multi_asset_i128_to_value(&collateral_multi_asset),
    };

    // Account for collateral return output (Babbage+).
    //
    // Kept as a SIGNED i128 (not `saturating_sub`) so that an over-declared
    // `collateral_return` (return coin > collateral input coin) is not
    // silently clamped to 0. Haskell keeps a signed `DeltaCoin` here; a
    // genuinely negative balance must still fail the collateral-sufficiency
    // check below (`100*bal >= collPerc*txfee` never holds for negative
    // `bal`), so clamping to 0 could let an under-collateralized tx pass at
    // fee=0 (#801).
    let effective_collateral: i128 = if let Some(col_return) = &body.collateral_return {
        // Subtract collateral_return multi-asset from net balance
        for (policy, assets) in &col_return.value.multi_asset {
            for (name, qty) in assets {
                *collateral_multi_asset
                    .entry(*policy)
                    .or_default()
                    .entry(name.clone())
                    .or_insert(0) -= *qty as i128;
            }
        }
        collateral_value as i128 - col_return.value.coin.0 as i128
    } else {
        collateral_value as i128
    };

    // Net collateral (inputs minus return) must be pure ADA. Haskell's
    // `isAdaOnly (collBalance <-> return)` retains ANY non-zero entry —
    // including NEGATIVE residuals from an over-declared `collateral_return`
    // token quantity — `Map.null`, not "any positive leftover" (#789).
    let has_net_tokens = collateral_multi_asset
        .values()
        .any(|assets: &BTreeMap<AssetName, i128>| assets.values().any(|qty| *qty != 0));
    let mut non_ada_failure: Option<ValidationError> = None;
    if has_net_tokens {
        // Haskell `validateCollateralContainsNonADA`'s payload,
        // `valueWithNonAda` (oracle-verified against
        // `Cardano.Ledger.Babbage.Rules.Utxo`, #1050) — NEVER the netted
        // balance computed above (that only decides WHETHER to fire):
        //   SNothing (no return)        => collateralBalance (raw inputs)
        //   SJust ret, inputs ada-only  => ret.value (the return's own Value)
        //   SJust ret, inputs NOT ada-only => collateralBalance (raw inputs)
        let value_with_non_ada = match &body.collateral_return {
            None => collateral_balance_value.clone(),
            Some(ret) => {
                if inputs_have_only_ada {
                    ret.value.clone()
                } else {
                    collateral_balance_value.clone()
                }
            }
        };
        non_ada_failure = Some(ValidationError::CollateralHasTokens(value_with_non_ada));
    }

    // Effective collateral must be >= ceil(fee * collateral_percentage / 100),
    // checked as `100 * effective_collateral >= collateral_percentage * fee`
    // (Haskell `Integer` arithmetic: `100*bal >= collPerc*txfee`). This is the
    // exact integer equivalent of the ceiling-division form (for integers
    // a,b,c>0: `a >= ceil(b/c)` iff `a*c >= b`) but avoids an unchecked u64
    // `fee * collateral_percentage` multiply that could wrap in a release
    // build (no overflow-checks profile) on an attacker-controlled fee
    // (#801), and naturally rejects any negative `effective_collateral`
    // (over-declared collateral_return) regardless of fee, matching Haskell.
    let insufficient_failure = (100i128 * effective_collateral
        < (params.collateral_percentage as i128) * (body.fee.0 as i128))
        .then(|| ValidationError::InsufficientCollateral {
            balance: effective_collateral,
            required: required_collateral(body.fee.0, params.collateral_percentage),
        });

    // The ORDER the two failures are reported in is the era's:
    //   Alonzo  `validateCollateral` (`Alonzo/Rules/Utxo.hs:325-337`, cardano-ledger
    //           95b369053f): ScriptsNotPaid, InsufficientCollateral, CollateralContainsNonADA,
    //           NoCollateralInputs.
    //   Babbage and later `validateTotalCollateral` (`Babbage/Rules/Utxo.hs:235-253`):
    //           ScriptsNotPaid, CollateralContainsNonADA, InsufficientCollateral,
    //           IncorrectTotalCollateralField, NoCollateralInputs.
    // The reported SET is the same; a client reading the list sees the node's order.
    if tx.era <= dugite_primitives::era::Era::Alonzo {
        errors.extend(insufficient_failure);
        errors.extend(non_ada_failure);
    } else {
        errors.extend(non_ada_failure);
        errors.extend(insufficient_failure);
    }

    // If total_collateral is declared, it must match the effective collateral.
    // Compared in i128 so a negative effective balance can never spuriously
    // match a non-negative declared `total_collateral` (#801).
    if let Some(total_col) = body.total_collateral {
        if total_col.0 as i128 != effective_collateral {
            errors.push(ValidationError::CollateralMismatch {
                declared: total_col.0,
                // The balance itself, sign included: `validateCollateralEqBalance`
                // (`Babbage/Rules/Utxo.hs:310-315`) reports `IncorrectTotalCollateralField bal tc`.
                computed: effective_collateral,
            });
        }
    }

    // Part 7 of `validateTotalCollateral`: `collInputs tx /= {}`, i.e. the
    // RESOLVED collateral map is non-empty. It runs LAST, after the balance
    // checks above, which accumulate (`sequenceA_`) rather than short-circuit:
    // a transaction with no collateral inputs also has balance 0 (less any
    // `collateral_return`), so it reports `InsufficientCollateral` and then
    // `NoCollateralInputs`.
    //
    // ```haskell
    // -- cardano-ledger 95b369053fd32422695a81fb7d5289d6dd35eee2
    // -- eras/babbage/impl/src/Cardano/Ledger/Babbage/Rules/Utxo.hs L244-253
    //     , -- Part 7: collInputs tx /= {}
    //       fromAlonzoValidation $ failureIf (null utxoCollateral) (Alonzo.NoCollateralInputs @era)
    // ```
    if resolved_collateral_inputs == 0 {
        errors.push(ValidationError::NoCollateralInputs);
    }

    // Rule 11 – execution unit limits
    check_ex_units(tx, params, errors);

    // Rule 11b – redeemer index bounds
    check_redeemer_indices(tx, errors);
}

/// `ceil(fee * collateral_percentage / 100)` — Haskell's collateral
/// requirement (`Coin`), the wire `required` field of `InsufficientCollateral`
/// (#1050). Equivalent to the cross-multiplied comparison
/// `check_collateral` uses to decide whether to fire, but materialised as an
/// actual value for the wire payload. Computed in `u128` (fee and
/// `collateral_percentage` are both `u64`) so the multiply cannot overflow
/// on an attacker-controlled fee, mirroring the existing i128 arithmetic
/// above (#801).
fn required_collateral(fee: u64, collateral_percentage: u64) -> u64 {
    let product = (fee as u128) * (collateral_percentage as u128);
    u64::try_from(product.div_ceil(100)).unwrap_or(u64::MAX)
}

/// Convert a raw (never-negative at the call sites used) `i128` multi-asset
/// accumulator into the `u64` shape `dugite_primitives::value::Value`
/// expects, dropping any zero-quantity entries so the result matches what a
/// `Value` built directly from UTxO outputs would contain.
fn multi_asset_i128_to_value(
    raw: &BTreeMap<PolicyId, BTreeMap<AssetName, i128>>,
) -> BTreeMap<PolicyId, BTreeMap<AssetName, u64>> {
    raw.iter()
        .filter_map(|(policy, assets)| {
            let filtered: BTreeMap<AssetName, u64> = assets
                .iter()
                .filter_map(|(name, qty)| (*qty > 0).then_some((name.clone(), *qty as u64)))
                .collect();
            (!filtered.is_empty()).then_some((*policy, filtered))
        })
        .collect()
}

/// Rule 11 — max collateral inputs count (Haskell `TooManyCollateralInputs`).
///
/// Per Haskell `Alonzo.validateTooManyCollateralInputs`
/// (`eras/alonzo/impl/src/Cardano/Ledger/Alonzo/Rules/Utxo.hs:470-481`),
/// called UNCONDITIONALLY from `babbageUtxoValidation`
/// (`eras/babbage/impl/src/Cardano/Ledger/Babbage/Rules/Utxo.hs:412`) — this
/// is a plain `runTest`, NOT nested inside `feesOK`'s
/// `unless (null redeemers)` gate that guards `InsufficientCollateral` /
/// `ScriptsNotPaidUTxO` / `CollateralContainsNonADA` / `NoCollateralInputs` /
/// `IncorrectTotalCollateralField`.
///
/// dugite previously checked this only inside [`check_collateral`], which was
/// then gated behind `has_plutus_scripts(tx)` — so a transaction with NO
/// Plutus scripts and NO redeemers, but a `collateral` field declaring more
/// inputs than `max_collateral_inputs` (syntactically legal: the CDDL
/// `collateral` field is not restricted to Plutus transactions), was
/// silently ACCEPTED where cardano-node rejects it. This function is called
/// unconditionally (not gated on `has_plutus_scripts`) to match Haskell's
/// actual, unconditional call site. See dugite issue #1022.
pub(crate) fn check_max_collateral_inputs(
    tx: &Transaction,
    params: &ProtocolParameters,
    errors: &mut Vec<ValidationError>,
) {
    // `Set.size` of the collateral set, not the wire array length.
    let actual = tx_in_set(&tx.body.collateral).len() as u64;
    if actual > params.max_collateral_inputs {
        errors.push(ValidationError::TooManyCollateralInputs {
            max: params.max_collateral_inputs,
            actual,
        });
    }
}

/// Check that total execution units in the transaction do not exceed the
/// per-transaction limits.
fn check_ex_units(
    tx: &Transaction,
    params: &ProtocolParameters,
    errors: &mut Vec<ValidationError>,
) {
    let total_mem: u64 = tx
        .witness_set
        .redeemers
        .iter()
        .fold(0u64, |acc, r| acc.saturating_add(r.ex_units.mem));
    let total_steps: u64 = tx
        .witness_set
        .redeemers
        .iter()
        .fold(0u64, |acc, r| acc.saturating_add(r.ex_units.steps));
    if total_mem > params.max_tx_ex_units.mem || total_steps > params.max_tx_ex_units.steps {
        errors.push(ValidationError::ExUnitsExceeded {
            total_mem,
            total_steps,
            max_mem: params.max_tx_ex_units.mem,
            max_steps: params.max_tx_ex_units.steps,
        });
    }
}

/// First protocol version whose ledger (Conway) indexes certificates by plain
/// list position. Alonzo (PV 5-6) and Babbage (PV 7-8) do not.
const CONWAY_PV_MAJOR: u64 = 9;

/// The redeemer index each certificate answers to, one entry per list position.
///
/// Conway (PV >= 9) is positional: `zipAsIxItem (txBody ^. certsTxBodyL)`
/// (`Conway/UTxO.hs`, `getConwayScriptsNeeded`).
///
/// Alonzo and Babbage (PV < 9) allowed duplicate certificates, and
/// `getAlonzoScriptsNeeded` (`Alonzo/UTxO.hs`) folds the certificates with
/// `addUniqueTxCertPurpose`. The counter advances for every certificate, but a
/// script-witnessed certificate EQUAL (whole `TxCert`, `Map.lookup txCert
/// seenTxCerts`) to one already seen takes the FIRST occurrence's index. So for
/// `[c0, c1, c2, c1]` the needed Cert indices are `{0, 1, 2}` and a redeemer at
/// index 3 is an `ExtraRedeemer`.
pub(super) fn cert_redeemer_indices(certs: &[Certificate], pv_major: u64) -> Vec<u32> {
    if pv_major >= CONWAY_PV_MAJOR {
        return (0..certs.len() as u32).collect();
    }
    certs
        .iter()
        .enumerate()
        .map(|(i, c)| certs.iter().position(|first| first == c).unwrap_or(i) as u32)
        .collect()
}

/// Rule 11b: Check that each redeemer's index is within the valid range for
/// its tag type.
///
/// For Vote redeemers, the valid index range is `[0, vote_voter_count)` where
/// `vote_voter_count` is the total number of voters in `voting_procedures` whose
/// credential is a `Script`.  The index is the position in the full voter list
/// in LEDGER order (CC < DRep < SPO, Script before Key inside each, then hash).
///
/// For Propose redeemers, the valid index range is `[0, propose_count)` where
/// `propose_count` is the number of `proposal_procedures` entries that carry a
/// `policy_hash` (i.e. `ParameterChange` or `TreasuryWithdrawals` with a
/// non-None `policy_hash`).
fn check_redeemer_indices(tx: &Transaction, errors: &mut Vec<ValidationError>) {
    let body = &tx.body;
    // Size of the `Set TxIn`, not of the wire array: a pre-PV9 duplicate TxIn
    // collapses (see `input_set`).
    let input_count = tx_in_set(&body.inputs).len();
    let mint_count = body.mint.len();
    let cert_count = body.certificates.len();
    let withdrawal_count = body.withdrawals.len();

    // Count voters with script credentials — the upper bound for Vote redeemer indices.
    // The index is the position in the full BTreeMap-ordered voter list (all voter types),
    // not re-numbered to exclude key-credential voters.  So the max valid index is the
    // last position that holds a script voter.  For simplicity, and matching Haskell's
    // `conwayVotesNeeded` which enumerates all voters, we bound by the total voter count.
    let vote_voter_count = body.voting_procedures.len();

    // Propose redeemer indices are positional in the full `proposal_procedures` list,
    // matching Haskell's `zip [0..] (toList (txProposalProcedures txb))`.  The index
    // is NOT renumbered to skip non-governed proposals — it is the raw position.
    let propose_count = body.proposal_procedures.len();

    // Dijkstra `Guarding` redeemer indexes into `tx.body.guards` (TxBody
    // key 14). Issue #475 Phase 3.5.
    let guard_count = body.guards.len();
    for redeemer in &tx.witness_set.redeemers {
        let (max, tag_name) = match redeemer.tag {
            RedeemerTag::Spend => (input_count, "Spend"),
            RedeemerTag::Mint => (mint_count, "Mint"),
            RedeemerTag::Cert => (cert_count, "Cert"),
            RedeemerTag::Reward => (withdrawal_count, "Reward"),
            RedeemerTag::Vote => (vote_voter_count, "Vote"),
            RedeemerTag::Propose => (propose_count, "Propose"),
            RedeemerTag::Guarding => (guard_count, "Guarding"),
        };
        if redeemer.index as usize >= max {
            errors.push(ValidationError::RedeemerIndexOutOfRange {
                tag: tag_name.to_string(),
                index: redeemer.index,
                max,
            });
        }
    }
}

/// Rule 11c: Every Plutus-script-locked spending input, script-locked withdrawal,
/// and Plutus minting policy must have a matching redeemer of the appropriate tag.
///
/// Matches Haskell's `hasExactSetOfRedeemers` which requires:
/// - A `Spend` redeemer at the sorted index for each **Plutus**-script-locked input.
///   Native-script-locked inputs are exempt — Haskell's `hasExactSetOfRedeemers`
///   filters `scriptsNeeded` through `scriptsProvided` and only keeps entries where
///   `Map.lookup sh provided == Just (PlutusScript _)` before checking for a
///   matching redeemer.  Native scripts (`NativeScript _`) are silently excluded.
///   Reference: `eras/alonzo/impl/src/Cardano/Ledger/Alonzo/Rules/Utxow.hs`,
///   `hasExactSetOfRedeemers`, `neededPlutusSet` filter.
/// - A `Reward` redeemer at the sorted index for each script-locked withdrawal
///   (reward address whose stake credential is a script hash).
/// - A `Mint` redeemer at the sorted index for each Plutus minting policy (a
///   policy ID that matches a script in the witness set or reference inputs).
///
/// `script_versions` maps each Plutus script hash (from witness set and reference
/// inputs) to its language version (1=V1, 2=V2, 3=V3).  A hash absent from this
/// map (version == 0) is a native script and does NOT require a Spend redeemer.
/// Build it via [`plutus_script_version_map`].
pub(crate) fn check_script_redeemers(
    tx: &Transaction,
    utxo_set: &dyn UtxoLookup,
    script_versions: &HashMap<Hash28, u8>,
    pv_major: u64,
    errors: &mut Vec<ValidationError>,
) {
    let body = &tx.body;

    // ------------------------------------------------------------------ Spend
    // Collect existing Spend redeemer indices.
    let spend_indices: HashSet<u32> = tx
        .witness_set
        .redeemers
        .iter()
        .filter(|r| r.tag == RedeemerTag::Spend)
        .map(|r| r.index)
        .collect();

    // Cardano sorts inputs by (tx_id, index) for deterministic redeemer index
    // assignment.
    let sorted_inputs = tx_in_set(&body.inputs);

    for (idx, input) in sorted_inputs.iter().enumerate() {
        if let Some(utxo) = utxo_set.lookup(input) {
            // Extract the script hash from the payment credential, if any.
            // Inputs locked by a key credential never require a Spend redeemer.
            let script_hash: Option<&Hash28> = match &utxo.address {
                dugite_primitives::address::Address::Base(b) => {
                    if let dugite_primitives::credentials::Credential::Script(h) = &b.payment {
                        Some(h)
                    } else {
                        None
                    }
                }
                dugite_primitives::address::Address::Enterprise(e) => {
                    if let dugite_primitives::credentials::Credential::Script(h) = &e.payment {
                        Some(h)
                    } else {
                        None
                    }
                }
                dugite_primitives::address::Address::Pointer(p) => {
                    if let dugite_primitives::credentials::Credential::Script(h) = &p.payment {
                        Some(h)
                    } else {
                        None
                    }
                }
                _ => None,
            };
            // A Spend redeemer is required only when the locking script is a
            // PLUTUS script (version ≥ 1 in `script_versions`).  Native scripts
            // (absent from the map → version 0) are authenticated by their script
            // witness alone and never need a redeemer.
            //
            // Haskell: `hasExactSetOfRedeemers` computes
            //   `neededPlutusSet = [(purpose, sh) | (purpose, sh) <- scriptsNeeded
            //                                     , Map.lookup sh provided == Just (PlutusScript _)]`
            // so native-script entries in `scriptsNeeded` are silently dropped
            // from the redeemer requirement set.
            //
            // Reference: IntersectMBO/cardano-ledger,
            // eras/alonzo/impl/src/Cardano/Ledger/Alonzo/Rules/Utxow.hs,
            // `hasExactSetOfRedeemers`, `neededPlutusSet` filter.
            if let Some(sh) = script_hash {
                let version = script_versions.get(sh).copied().unwrap_or(0);
                if version > 0 && !spend_indices.contains(&(idx as u32)) {
                    errors.push(ValidationError::MissingSpendRedeemer {
                        index: idx as u32,
                        script_hash: sh.to_hex(),
                        input: input.to_string(),
                    });
                }
            }
        }
    }

    // ----------------------------------------------------------------- Reward
    // Withdrawals are kept in a BTreeMap<Vec<u8>, Lovelace> keyed by the
    // raw reward address bytes, whose iteration order is BYTE order (key
    // `0xE_` before script `0xF_`).  The Reward redeemer index is the position
    // in the ledger `Map AccountAddress Coin` order — (network, credential
    // with Script < Key, hash) — so index through
    // `ledger_ordered_withdrawal_accounts`, never the raw map order.
    // Haskell: `getWithdrawingScriptsNeeded` (Alonzo/UTxO.hs:385-392).
    //
    // A reward address is script-locked when the header nibble is 0xF
    // (i.e., bit 4 of the header byte is set), indicating a script stake
    // credential.  A Reward redeemer is required ONLY when that script
    // credential is a PLUTUS script (version ≥ 1 in `script_versions`).
    // Native-script reward accounts never require a Reward redeemer.
    //
    // Haskell: `hasExactSetOfRedeemers` builds `redeemersNeeded` by filtering
    // `getScriptsNeeded txb utxo` through `scriptsProvided` and keeping only
    // entries where the resolved script is `PlutusScript _`.  Native-script
    // withdrawals are present in `getScriptsNeeded` but dropped by the filter.
    //
    // Reference: IntersectMBO/cardano-ledger,
    // eras/alonzo/impl/src/Cardano/Ledger/Alonzo/Rules/Utxow.hs,
    // `hasExactSetOfRedeemers`, `neededPlutusSet` filter.
    let reward_indices: HashSet<u32> = tx
        .witness_set
        .redeemers
        .iter()
        .filter(|r| r.tag == RedeemerTag::Reward)
        .map(|r| r.index)
        .collect();

    for (idx, reward_addr) in ledger_ordered_withdrawal_accounts(&body.withdrawals)
        .into_iter()
        .enumerate()
    {
        if reward_addr.len() < 29 {
            continue;
        }
        let header = reward_addr[0];
        // Bit 4 of the header distinguishes script (1) from key (0) credentials.
        // 0xE0/0xE1 = key stake credential (no redeemer required)
        // 0xF0/0xF1 = script stake credential → check if it is a Plutus script.
        let is_script_credential = (header & 0x10) != 0;
        if !is_script_credential {
            continue;
        }
        // Extract the 28-byte script hash from bytes 1..29.
        if let Ok(hash_arr) = <[u8; 28]>::try_from(&reward_addr[1..29]) {
            let sh = Hash28::from_bytes(hash_arr);
            let version = script_versions.get(&sh).copied().unwrap_or(0);
            if version > 0 && !reward_indices.contains(&(idx as u32)) {
                errors.push(ValidationError::MissingRedeemer {
                    tag: "Reward".to_string(),
                    index: idx as u32,
                    script_hash: sh.to_hex(),
                });
            }
        }
    }

    // ------------------------------------------------------------------ Mint
    // Build the set of Plutus script hashes available to this transaction
    // (witness set V1/V2/V3 + reference input script_refs).
    let plutus_script_hashes: HashSet<Hash28> = collect_plutus_script_hashes(tx, utxo_set);

    // Minting policies are sorted by policy ID (the BTreeMap key order) to
    // assign deterministic Mint redeemer indices, matching Haskell's
    // `Map.toAscList (txmint txb)`.
    let mint_indices: HashSet<u32> = tx
        .witness_set
        .redeemers
        .iter()
        .filter(|r| r.tag == RedeemerTag::Mint)
        .map(|r| r.index)
        .collect();

    for (idx, policy_id) in body.mint.keys().enumerate() {
        // Only Plutus policies need a Mint redeemer.  Native script policies
        // are authenticated by including the script in native_scripts — they
        // do not use redeemers.
        if plutus_script_hashes.contains(policy_id) && !mint_indices.contains(&(idx as u32)) {
            errors.push(ValidationError::MissingRedeemer {
                tag: "Mint".to_string(),
                index: idx as u32,
                // The PolicyID IS the script hash for a minting purpose.
                script_hash: policy_id.to_hex(),
            });
        }
    }

    // ------------------------------------------------------------------ Cert
    // Per Haskell's `conwayCertsNeeded` (Cardano.Ledger.Conway.Rules.Cert),
    // every certificate that requires a script witness must have a matching
    // `Cert` redeemer at the certificate's 0-based position in the body's
    // certificate list.  The index is NOT re-numbered by skipping key-credential
    // certs; it is the raw positional index, matching Haskell's
    // `zip [0..] (txcerts txb)`.
    //
    // Certificates that require a script credential witness (i.e. contribute to
    // `scriptsNeeded`):
    //   - StakeDeregistration (pre-Conway, credential must be Script)
    //   - StakeDelegation (credential must be Script)
    //   - ConwayStakeDeregistration (credential must be Script)
    //   - VoteDelegation (credential must be Script)
    //   - StakeVoteDelegation (credential must be Script)
    //   - RegStakeDeleg (credential must be Script)
    //   - RegStakeVoteDeleg (credential must be Script)
    //   - VoteRegDeleg (credential must be Script)
    //   - CommitteeHotAuth (cold_credential must be Script)
    //   - CommitteeColdResign (cold_credential must be Script)
    //   - RegDRep (credential must be Script)
    //   - UnregDRep (credential must be Script)
    //   - UpdateDRep (credential must be Script)
    //
    //   - ConwayStakeRegistration (deposit-bearing RegDepositTxCert — Conway)
    //
    // All three DRep gov-certs (RegDRep / UnregDRep / UpdateDRep) are treated
    // identically by Haskell `getScriptWitnessConwayTxCert.govWitness`, each
    // returning `credScriptHash cred`. cardano-ledger-conway-1.23.0.0,
    // eras/conway/impl/src/Cardano/Ledger/Conway/TxCert.hs.
    //
    // Certificates that do NOT require a redeemer regardless of credential type:
    //   - StakeRegistration (legacy no-deposit), PoolRegistration, PoolRetirement,
    //     GenesisKeyDelegation, MoveInstantaneousRewards
    //     (permissionless registration or pool-operator-only actions)
    let cert_indices: HashSet<u32> = tx
        .witness_set
        .redeemers
        .iter()
        .filter(|r| r.tag == RedeemerTag::Cert)
        .map(|r| r.index)
        .collect();

    let cert_ixs = cert_redeemer_indices(&body.certificates, pv_major);
    for (idx, cert) in body.certificates.iter().enumerate() {
        // Extract the script credential that must be witnessed, if any.
        let script_cred: Option<&Credential> = match cert {
            // Pre-Conway: stake deregistration requires witness when credential is Script.
            Certificate::StakeDeregistration(c) => Some(c),
            // Pre-Conway: stake delegation requires witness when credential is Script.
            Certificate::StakeDelegation { credential: c, .. } => Some(c),
            // Conway deregistration requires a witness when credential is Script.
            Certificate::ConwayStakeDeregistration { credential: c, .. } => Some(c),
            // Conway delegation variants require a witness when credential is Script.
            Certificate::VoteDelegation { credential: c, .. } => Some(c),
            Certificate::StakeVoteDelegation { credential: c, .. } => Some(c),
            Certificate::RegStakeDeleg { credential: c, .. } => Some(c),
            Certificate::RegStakeVoteDeleg { credential: c, .. } => Some(c),
            Certificate::VoteRegDeleg { credential: c, .. } => Some(c),
            // CC hot-key authorisation: the cold credential authorises the hot key.
            Certificate::CommitteeHotAuth {
                cold_credential: c, ..
            } => Some(c),
            // CC cold resign: the cold credential must sign.
            Certificate::CommitteeColdResign {
                cold_credential: c, ..
            } => Some(c),
            // DRep registration: credential must sign. `getScriptWitnessConwayTxCert`
            // returns `credScriptHash cred` for `ConwayRegDRep cred _ _` — identical
            // to UnRegDRep/UpdateDRep (no asymmetry). When the credential is a Plutus
            // script, the cert needs a Certifying redeemer.
            Certificate::RegDRep { credential: c, .. } => Some(c),
            // DRep unregistration: credential must sign.
            Certificate::UnregDRep { credential: c, .. } => Some(c),
            // DRep update: credential must sign.
            Certificate::UpdateDRep { credential: c, .. } => Some(c),
            // Conway stake registration WITH a deposit (RegDepositTxCert) requires a
            // witness (Haskell getScriptWitnessConwayTxCert: `ConwayRegCert cred
            // (SJust _) -> credScriptHash cred`). dugite's ConwayStakeRegistration is
            // ALWAYS the deposit-bearing form (CBOR tag 7); the legacy no-deposit form
            // is StakeRegistration (in the None arm below).
            Certificate::ConwayStakeRegistration { credential: c, .. } => Some(c),
            // Legacy no-deposit registration and pool operations do not require a
            // redeemer (permissionless registration or pool-operator-only actions).
            Certificate::StakeRegistration(_)
            | Certificate::PoolRegistration(_)
            | Certificate::PoolRetirement { .. }
            | Certificate::GenesisKeyDelegation { .. }
            | Certificate::MoveInstantaneousRewards { .. } => None,
        };

        // A redeemer is only required when the extracted credential is a
        // PLUTUS script (version ≥ 1 in `script_versions`).  Native-script
        // credentials that appear in `conwayCertsNeeded` are dropped by the
        // same Plutus filter in Haskell's `hasExactSetOfRedeemers`.
        //
        // Reference: IntersectMBO/cardano-ledger,
        // eras/alonzo/impl/src/Cardano/Ledger/Alonzo/Rules/Utxow.hs,
        // `hasExactSetOfRedeemers`, `neededPlutusSet` filter.
        if let Some(Credential::Script(sh)) = script_cred {
            let version = script_versions.get(sh).copied().unwrap_or(0);
            // A repeat (PV < 9) is reported at the first occurrence's index,
            // once PER OCCURRENCE: `extSymmetricDifference` (`Utxow.hs`) filters
            // the needed LIST, not a set, so `MissingRedeemers` carries both.
            let ix = cert_ixs[idx];
            if version > 0 && !cert_indices.contains(&ix) {
                errors.push(ValidationError::MissingRedeemer {
                    tag: "Cert".to_string(),
                    index: ix,
                    script_hash: sh.to_hex(),
                });
            }
        }
    }

    // ------------------------------------------------------------------ Vote
    // Per Haskell's `conwayVotesNeeded` (Cardano.Ledger.Conway.Rules.Certs),
    // every voter in `voting_procedures` whose credential is a script hash must
    // have a matching `Vote` redeemer.  The redeemer index is the voter's 0-based
    // position in the full canonically sorted voter list.
    //
    // Ledger voter ordering (`Voter` derived `Ord`, Procedures.hs:338-342):
    //   CommitteeVoter < DRepVoter < StakePoolVoter
    //   Within CC / DRep: ScriptHashObj before KeyHashObj, then hash bytes.
    //
    // SPO voters (`StakePool(Hash32)`) are identified by a pool ID (a key hash)
    // and can never be a script credential — they never require a Vote redeemer.
    // Only `ConstitutionalCommittee(Credential::Script(_))` and
    // `DRep(Credential::Script(_))` require one.
    //
    // dugite's `Voter` derives `Ord` with Key < Script inside a credential, the
    // OPPOSITE of the ledger, so `BTreeMap<Voter, _>` iteration is NOT the index
    // space.  `ledger_ordered_voters` sorts by `Voter::cmp_ledger`.
    let vote_indices: HashSet<u32> = tx
        .witness_set
        .redeemers
        .iter()
        .filter(|r| r.tag == RedeemerTag::Vote)
        .map(|r| r.index)
        .collect();

    for (idx, voter) in ledger_ordered_voters(&body.voting_procedures)
        .into_iter()
        .enumerate()
    {
        // Extract the script hash from voters that can carry a script credential.
        // `StakePool` voters are pool key hashes, never scripts.
        // A Vote redeemer is required ONLY when the voter's script is a PLUTUS
        // script (version ≥ 1 in `script_versions`).  Native-script voters
        // (absent from the map → version 0) are authenticated by including the
        // script witness alone and never need a redeemer.
        //
        // Reference: IntersectMBO/cardano-ledger,
        // eras/alonzo/impl/src/Cardano/Ledger/Alonzo/Rules/Utxow.hs,
        // `hasExactSetOfRedeemers`, `neededPlutusSet` filter.
        let script_hash: Option<&Hash28> = match voter {
            Voter::ConstitutionalCommittee(Credential::Script(h))
            | Voter::DRep(Credential::Script(h)) => Some(h),
            _ => None,
        };
        if let Some(sh) = script_hash {
            let version = script_versions.get(sh).copied().unwrap_or(0);
            if version > 0 && !vote_indices.contains(&(idx as u32)) {
                errors.push(ValidationError::MissingRedeemer {
                    tag: "Vote".to_string(),
                    index: idx as u32,
                    script_hash: sh.to_hex(),
                });
            }
        }
    }

    // --------------------------------------------------------------- Propose
    // Per the Conway ledger spec (Section 4.9 "Proposals"), a governance action
    // that carries a `policy_hash` (i.e. `ParameterChange` or
    // `TreasuryWithdrawals` with a non-None `policy_hash`) requires a
    // constitutionality script to approve it.  The script must be executed via
    // a `Propose` redeemer at the action's 0-based position in
    // `proposal_procedures`.
    //
    // All other action types (HardForkInitiation, NoConfidence, UpdateCommittee,
    // NewConstitution, InfoAction) do not carry a policy_hash and never require
    // a Propose redeemer.
    //
    // The index is the raw positional index in `proposal_procedures` (not
    // re-numbered by skipping non-governed actions), matching Haskell's
    // `zip [0..] (toList (txProposalProcedures txb))`.
    let propose_indices: HashSet<u32> = tx
        .witness_set
        .redeemers
        .iter()
        .filter(|r| r.tag == RedeemerTag::Propose)
        .map(|r| r.index)
        .collect();

    for (idx, proposal) in body.proposal_procedures.iter().enumerate() {
        // The policy hash IS the script hash for a proposing purpose — it is
        // the constitution guardrail script the action must satisfy.
        if let Some(policy) = govaction_policy_hash(&proposal.gov_action) {
            // `hasExactSetOfRedeemers` keeps a needed purpose only when its
            // script is PROVIDED and is not native
            // (`Just script <- [Map.lookup sh scriptsProvided]`,
            // `not (isNativeScript script)`); a guardrail script that is
            // absent (a missing-witness failure, reported elsewhere) or native
            // needs no redeemer. Required now that this check also runs for
            // transactions that carry no Plutus witness at all (#1288).
            let provided_plutus = script_versions.get(policy).copied().unwrap_or(0) > 0;
            if provided_plutus && !propose_indices.contains(&(idx as u32)) {
                errors.push(ValidationError::MissingRedeemer {
                    tag: "Propose".to_string(),
                    index: idx as u32,
                    script_hash: policy.to_hex(),
                });
            }
        }
    }

    // --------------------------------------------------------------- Guarding
    // Dijkstra's: every guard that is a Plutus script.
    for (idx, script) in plutus_guards(body, script_versions) {
        let is_its = |r: &Redeemer| r.tag == RedeemerTag::Guarding && r.index == idx;
        if !tx.witness_set.redeemers.iter().any(is_its) {
            errors.push(ValidationError::MissingRedeemer {
                tag: "Guarding".to_string(),
                index: idx,
                script_hash: script.to_hex(),
            });
        }
    }
}

/// The guards that are provided Plutus scripts, with their index among all guards
/// (`guardingScriptsNeeded`, `Dijkstra/UTxO.hs:241-245`). None before Dijkstra.
fn plutus_guards<'a>(
    body: &'a TransactionBody,
    script_versions: &'a HashMap<Hash28, u8>,
) -> impl Iterator<Item = (u32, &'a Hash28)> {
    let indexed = body.guards.iter().enumerate();
    indexed.filter_map(|(idx, guard)| match guard {
        Credential::Script(hash) if script_versions.get(hash).is_some_and(|v| *v > 0) => {
            Some((idx as u32, hash))
        }
        _ => None,
    })
}

/// Check for extra redeemers (Haskell `hasExactSetOfRedeemers`).
///
/// Every redeemer in the witness set must correspond to a valid PLUTUS-script
/// purpose. Redeemers with no matching purpose are reported as extra.
///
/// Haskell's `hasExactSetOfRedeemers` requires the supplied redeemer set to
/// EXACTLY equal `redeemersNeeded`, where `redeemersNeeded` is built by
/// filtering `getScriptsNeeded` through `scriptsProvided` and retaining only
/// entries resolved to `PlutusScript _`.  This means a redeemer pointing at a
/// NATIVE-script purpose (Spend/Reward/Cert/Vote) is reported as `ExtraRedeemers`
/// even though the native script itself is valid.
///
/// `script_versions` maps each Plutus script hash available to this transaction
/// (from witness set and reference inputs) to its version (1=V1, 2=V2, 3=V3).
/// Build it via [`plutus_script_version_map`].
pub(crate) fn check_extra_redeemers(
    tx: &Transaction,
    utxo_set: &dyn UtxoLookup,
    script_versions: &HashMap<Hash28, u8>,
    pv_major: u64,
    errors: &mut Vec<ValidationError>,
) {
    let body = &tx.body;

    // Build the set of valid (tag_byte, index) pairs.
    let mut valid_purposes: HashSet<(u8, u32)> = HashSet::new();

    // Spend: PLUTUS-script-locked inputs only (sorted by TxIn).
    // A redeemer for a native-script-locked input is extra (not in
    // `redeemersNeeded`), matching Haskell's `hasExactSetOfRedeemers`.
    let sorted_inputs = tx_in_set(&body.inputs);
    for (idx, input) in sorted_inputs.iter().enumerate() {
        if let Some(utxo) = utxo_set.lookup(input) {
            let script_hash: Option<&Hash28> = match &utxo.address {
                dugite_primitives::address::Address::Base(b) => {
                    if let Credential::Script(h) = &b.payment {
                        Some(h)
                    } else {
                        None
                    }
                }
                dugite_primitives::address::Address::Enterprise(e) => {
                    if let Credential::Script(h) = &e.payment {
                        Some(h)
                    } else {
                        None
                    }
                }
                dugite_primitives::address::Address::Pointer(p) => {
                    if let Credential::Script(h) = &p.payment {
                        Some(h)
                    } else {
                        None
                    }
                }
                _ => None,
            };
            // Only Plutus script hashes (version ≥ 1) count as valid Spend purposes.
            if let Some(sh) = script_hash {
                if script_versions.get(sh).copied().unwrap_or(0) > 0 {
                    valid_purposes.insert((0, idx as u32));
                }
            }
        }
    }

    // Mint: Plutus minting policies
    let plutus_script_hashes: HashSet<Hash28> = collect_plutus_script_hashes(tx, utxo_set);
    for (idx, policy_id) in body.mint.keys().enumerate() {
        if plutus_script_hashes.contains(policy_id) {
            valid_purposes.insert((1, idx as u32));
        }
    }

    // Cert: PLUTUS-script-credential certificates only.
    // CBOR redeemer_tag = 2 (Cardano CDDL: 0=spend,1=mint,2=cert,3=reward).
    // Native-script cert credentials are not in `redeemersNeeded`; a Cert
    // redeemer for them is extra.
    let cert_ixs = cert_redeemer_indices(&body.certificates, pv_major);
    for (idx, cert) in body.certificates.iter().enumerate() {
        let script_hash: Option<&Hash28> = match cert {
            Certificate::StakeDeregistration(Credential::Script(h)) => Some(h),
            Certificate::StakeDelegation {
                credential: Credential::Script(h),
                ..
            } => Some(h),
            Certificate::ConwayStakeDeregistration {
                credential: Credential::Script(h),
                ..
            } => Some(h),
            Certificate::VoteDelegation {
                credential: Credential::Script(h),
                ..
            } => Some(h),
            Certificate::StakeVoteDelegation {
                credential: Credential::Script(h),
                ..
            } => Some(h),
            Certificate::RegStakeDeleg {
                credential: Credential::Script(h),
                ..
            } => Some(h),
            Certificate::RegStakeVoteDeleg {
                credential: Credential::Script(h),
                ..
            } => Some(h),
            Certificate::VoteRegDeleg {
                credential: Credential::Script(h),
                ..
            } => Some(h),
            Certificate::CommitteeHotAuth {
                cold_credential: Credential::Script(h),
                ..
            } => Some(h),
            Certificate::CommitteeColdResign {
                cold_credential: Credential::Script(h),
                ..
            } => Some(h),
            // RegDRep with a script credential needs a Certifying redeemer, so its
            // Cert redeemer is NEEDED — not extra. Haskell `govWitness` returns
            // `credScriptHash cred` for `ConwayRegDRep cred _ _`, identical to
            // UnRegDRep/UpdateDRep below.
            Certificate::RegDRep {
                credential: Credential::Script(h),
                ..
            } => Some(h),
            Certificate::UnregDRep {
                credential: Credential::Script(h),
                ..
            } => Some(h),
            Certificate::UpdateDRep {
                credential: Credential::Script(h),
                ..
            } => Some(h),
            // Conway deposit-bearing registration (RegDepositTxCert) requires a
            // script witness, so its Cert redeemer is NEEDED — not extra (Haskell
            // getScriptWitnessConwayTxCert returns credScriptHash for `ConwayRegCert
            // cred (SJust _)`). dugite's ConwayStakeRegistration is always the deposit
            // form (tag 7); the legacy no-deposit StakeRegistration is permissionless.
            Certificate::ConwayStakeRegistration {
                credential: Credential::Script(h),
                ..
            } => Some(h),
            _ => None,
        };
        if let Some(sh) = script_hash {
            if script_versions.get(sh).copied().unwrap_or(0) > 0 {
                valid_purposes.insert((2, cert_ixs[idx]));
            }
        }
    }

    // Reward: PLUTUS-script-locked withdrawals only.
    // CBOR redeemer_tag = 3 (Cardano CDDL: 0=spend,1=mint,2=cert,3=reward).
    // Native-script reward accounts are not in `redeemersNeeded`; a Reward
    // redeemer for them is extra.
    for (idx, reward_addr) in ledger_ordered_withdrawal_accounts(&body.withdrawals)
        .into_iter()
        .enumerate()
    {
        if reward_addr.len() >= 29 && (reward_addr[0] & 0x10) != 0 {
            if let Ok(hash_arr) = <[u8; 28]>::try_from(&reward_addr[1..29]) {
                let sh = Hash28::from_bytes(hash_arr);
                if script_versions.get(&sh).copied().unwrap_or(0) > 0 {
                    valid_purposes.insert((3, idx as u32));
                }
            }
        }
    }

    // Vote: PLUTUS-script-credential voters only.
    // Native-script voters are not in `redeemersNeeded`; a Vote redeemer for
    // them is extra.
    for (idx, voter) in ledger_ordered_voters(&body.voting_procedures)
        .into_iter()
        .enumerate()
    {
        let script_hash: Option<&Hash28> = match voter {
            Voter::ConstitutionalCommittee(Credential::Script(h))
            | Voter::DRep(Credential::Script(h)) => Some(h),
            _ => None,
        };
        if let Some(sh) = script_hash {
            if script_versions.get(sh).copied().unwrap_or(0) > 0 {
                valid_purposes.insert((4, idx as u32));
            }
        }
    }

    // Propose: proposals with policy_hash
    for (idx, proposal) in body.proposal_procedures.iter().enumerate() {
        if govaction_has_policy_hash(&proposal.gov_action) {
            valid_purposes.insert((5, idx as u32));
        }
    }

    // Guarding: script-credential guards (TxBody key 14, Dijkstra+).
    // Only guards that are Plutus scripts have a redeemer; the index counts
    // the others too. Tag byte 6
    // matches `Cardano.Ledger.Dijkstra.Scripts.DijkstraPlutusPurpose`
    // (`DijkstraGuarding`, `Sum 6`). Issue #475 Phase 3.5.
    for (idx, _) in plutus_guards(body, script_versions) {
        valid_purposes.insert((6, idx));
    }

    // Check each redeemer against valid purposes.
    // Tag bytes match the Cardano CDDL redeemer_tag encoding:
    //   0=spend, 1=mint, 2=cert, 3=reward, 4=vote, 5=propose,
    //   6=guarding (Dijkstra+).
    for redeemer in &tx.witness_set.redeemers {
        let tag_byte = match redeemer.tag {
            RedeemerTag::Spend => 0u8,
            RedeemerTag::Mint => 1u8,
            RedeemerTag::Cert => 2u8,
            RedeemerTag::Reward => 3u8,
            RedeemerTag::Vote => 4u8,
            RedeemerTag::Propose => 5u8,
            RedeemerTag::Guarding => 6u8,
        };
        if !valid_purposes.contains(&(tag_byte, redeemer.index)) {
            errors.push(ValidationError::ExtraRedeemer {
                tag: format!("{:?}", redeemer.tag),
                index: redeemer.index,
            });
        }
    }
}

/// Return `true` if a governance action requires a constitutionality script
/// witness (i.e. carries a non-None `policy_hash`).
///
/// Only `ParameterChange` and `TreasuryWithdrawals` can carry a `policy_hash`.
/// All other action types never require a Propose redeemer.
fn govaction_has_policy_hash(action: &GovAction) -> bool {
    govaction_policy_hash(action).is_some()
}

/// The guardrail policy hash a governance action must satisfy, if any.
///
/// Returned rather than merely tested (`govaction_has_policy_hash`) because
/// `MissingRedeemer` must pair the purpose with the SCRIPT HASH Haskell's
/// `MissingRedeemers` payload carries (#1025).
pub(super) fn govaction_policy_hash(action: &GovAction) -> Option<&Hash28> {
    match action {
        GovAction::ParameterChange { policy_hash, .. } => policy_hash.as_ref(),
        GovAction::TreasuryWithdrawals { policy_hash, .. } => policy_hash.as_ref(),
        GovAction::HardForkInitiation { .. }
        | GovAction::NoConfidence { .. }
        | GovAction::UpdateCommittee { .. }
        | GovAction::NewConstitution { .. }
        | GovAction::InfoAction => None,
    }
}

/// Build the set of Plutus script hashes (V1, V2, V3) that are available to
/// this transaction: witness set scripts plus Plutus script_refs on spending
/// and reference inputs.
///
/// This mirrors the Plutus subset of Haskell's `scriptsProvided`, limited to
/// Plutus language scripts (native scripts do not use redeemers).
fn collect_plutus_script_hashes(tx: &Transaction, utxo_set: &dyn UtxoLookup) -> HashSet<Hash28> {
    // Collect all Plutus scripts with their version tag for hashing.
    // Map from hash → present (we only need membership).
    let mut hashes: HashSet<Hash28> = HashSet::new();

    // Witness set: V1 (tag 0x01), V2 (0x02), V3 (0x03)
    for s in &tx.witness_set.plutus_v1_scripts {
        hashes.insert(dugite_primitives::hash::blake2b_224_tagged(1, s));
    }
    for s in &tx.witness_set.plutus_v2_scripts {
        hashes.insert(dugite_primitives::hash::blake2b_224_tagged(2, s));
    }
    for s in &tx.witness_set.plutus_v3_scripts {
        hashes.insert(dugite_primitives::hash::blake2b_224_tagged(3, s));
    }

    // Reference scripts from spending inputs and reference inputs.
    for inp in tx.body.inputs.iter().chain(tx.body.reference_inputs.iter()) {
        if let Some(utxo) = utxo_set.lookup(inp) {
            if let Some(script_ref) = &utxo.script_ref {
                match script_ref {
                    ScriptRef::PlutusV1(_)
                    | ScriptRef::PlutusV2(_)
                    | ScriptRef::PlutusV3(_)
                    | ScriptRef::PlutusV4(_) => {
                        // V4 (Dijkstra) requires a redeemer like V1/V2/V3.
                        // Evaluator integration landed in issue #1000 (dugite-uplc's
                        // `ScriptLanguage::PlutusV4`); this witness-completeness check
                        // needed no change since it already treated V4 like V1/V2/V3.
                        hashes.insert(compute_script_ref_hash(script_ref));
                    }
                    // Native scripts do not require redeemers.
                    ScriptRef::NativeScript { .. } => {}
                }
            }
        }
    }
    let created = super::dijkstra::created_reference_scripts(tx);
    let plutus = created.filter(|s| !matches!(s, ScriptRef::NativeScript { .. }));
    hashes.extend(plutus.map(compute_script_ref_hash));

    hashes
}

/// Build a map from Plutus script hash → language version tag (1=V1, 2=V2,
/// 3=V3) for all Plutus scripts available to this transaction.
///
/// Used by the V3 non-Unit return check in `plutus.rs` to determine which
/// scripts executing in a given transaction are PlutusV3.
pub(crate) fn plutus_script_version_map(
    tx: &Transaction,
    utxo_set: &dyn UtxoLookup,
) -> HashMap<Hash28, u8> {
    let mut map: HashMap<Hash28, u8> = HashMap::new();
    for s in &tx.witness_set.plutus_v1_scripts {
        map.insert(dugite_primitives::hash::blake2b_224_tagged(1, s), 1);
    }
    for s in &tx.witness_set.plutus_v2_scripts {
        map.insert(dugite_primitives::hash::blake2b_224_tagged(2, s), 2);
    }
    for s in &tx.witness_set.plutus_v3_scripts {
        map.insert(dugite_primitives::hash::blake2b_224_tagged(3, s), 3);
    }
    let mut add = |script_ref: &ScriptRef| {
        let tag = match script_ref {
            ScriptRef::PlutusV1(_) => 1u8,
            ScriptRef::PlutusV2(_) => 2,
            ScriptRef::PlutusV3(_) => 3,
            // Dijkstra V4 language tag (issue #475 Phase 5).
            ScriptRef::PlutusV4(_) => 4,
            ScriptRef::NativeScript { .. } => return,
        };
        map.insert(compute_script_ref_hash(script_ref), tag);
    };
    for inp in tx.body.inputs.iter().chain(tx.body.reference_inputs.iter()) {
        if let Some(utxo) = utxo_set.lookup(inp) {
            utxo.script_ref.iter().for_each(&mut add);
        }
    }
    super::dijkstra::created_reference_scripts(tx).for_each(&mut add);
    map
}

/// Build a map from `(redeemer_tag_byte, redeemer_index)` → Plutus language
/// version (1=V1, 2=V2, 3=V3) for every redeemer in the transaction.
///
/// The redeemer tag byte matches the Cardano CDDL encoding used by
/// `eval_phase_two_raw`'s result tuple (the CBOR-encoded `Redeemer`):
///   0 = Spend, 1 = Mint, 2 = Cert, 3 = Reward, 4 = Vote, 5 = Propose.
///
/// This is used by `evaluate_plutus_scripts` to apply the PlutusV3 Unit-return
/// check only to redeemers that execute a V3 script, not to all redeemers in
/// a transaction that happens to contain any V3 script.
///
/// Resolution logic (matching Haskell's `scriptsNeeded` / Cardano CDDL spec):
/// - `Spend` at index `i` → `i`-th input in `(txid, txix)` sorted order →
///   script hash from the payment credential of the input's UTxO address.
/// - `Mint` at index `i` → `i`-th policy ID in ascending BTreeMap order.
/// - `Cert` at index `i` → `i`-th certificate's script credential hash.
/// - `Reward` at index `i` → `i`-th withdrawal's script stake credential
///   (bytes 1..29 of the reward address).
/// - `Vote` at index `i` → `i`-th voter's script credential hash.
/// - `Propose` at index `i` → the proposal's `policy_hash` field.
///
/// If a redeemer cannot be resolved to a script (e.g. the UTxO is missing or
/// the credential is not a script credential) the entry is omitted from the
/// result.  The caller falls back to the permissive (non-Unit) check for
/// unresolved redeemers, which is the safe direction.
pub(crate) fn redeemer_script_version_map(
    tx: &Transaction,
    utxo_set: &dyn UtxoLookup,
    version_map: &HashMap<Hash28, u8>,
) -> HashMap<(u8, u32), u8> {
    use dugite_primitives::address::Address;

    let body = &tx.body;
    let mut result: HashMap<(u8, u32), u8> = HashMap::new();

    // ------------------------------------------------------------------ Spend
    // Inputs are sorted by (tx_hash, output_index) to determine the redeemer
    // index, matching Haskell's `toSortedList (txins txb)`.
    let sorted_inputs = tx_in_set(&body.inputs);
    for (idx, input) in sorted_inputs.iter().enumerate() {
        if let Some(utxo) = utxo_set.lookup(input) {
            let script_hash = match &utxo.address {
                Address::Base(b) => match &b.payment {
                    Credential::Script(h) => Some(*h),
                    _ => None,
                },
                Address::Enterprise(e) => match &e.payment {
                    Credential::Script(h) => Some(*h),
                    _ => None,
                },
                Address::Pointer(p) => match &p.payment {
                    Credential::Script(h) => Some(*h),
                    _ => None,
                },
                _ => None,
            };
            if let Some(hash) = script_hash {
                if let Some(&ver) = version_map.get(&hash) {
                    // Spend tag = 0
                    result.insert((0u8, idx as u32), ver);
                }
            }
        }
    }

    // ------------------------------------------------------------------ Mint
    // Policy IDs are iterated in BTreeMap ascending order, matching Haskell's
    // `Map.toAscList (txmint txb)`.
    for (idx, policy_id) in body.mint.keys().enumerate() {
        if let Some(&ver) = version_map.get(policy_id) {
            // Mint tag = 1
            result.insert((1u8, idx as u32), ver);
        }
    }

    // ------------------------------------------------------------------ Cert
    // Raw positional index (0-based) in the certificate list. This is also the
    // index a redeemer carries before Conway: a repeated certificate (PV < 9)
    // is needed under its FIRST occurrence's index, which is that occurrence's
    // list position, and a redeemer at a repeat's position was already
    // rejected as extra by `check_extra_redeemers`.
    for (idx, cert) in body.certificates.iter().enumerate() {
        let script_hash: Option<Hash28> = match cert {
            Certificate::StakeDeregistration(Credential::Script(h)) => Some(*h),
            Certificate::StakeDelegation {
                credential: Credential::Script(h),
                ..
            } => Some(*h),
            Certificate::ConwayStakeDeregistration {
                credential: Credential::Script(h),
                ..
            } => Some(*h),
            Certificate::VoteDelegation {
                credential: Credential::Script(h),
                ..
            } => Some(*h),
            Certificate::StakeVoteDelegation {
                credential: Credential::Script(h),
                ..
            } => Some(*h),
            Certificate::RegStakeDeleg {
                credential: Credential::Script(h),
                ..
            } => Some(*h),
            Certificate::RegStakeVoteDeleg {
                credential: Credential::Script(h),
                ..
            } => Some(*h),
            Certificate::VoteRegDeleg {
                credential: Credential::Script(h),
                ..
            } => Some(*h),
            Certificate::CommitteeHotAuth {
                cold_credential: Credential::Script(h),
                ..
            } => Some(*h),
            Certificate::CommitteeColdResign {
                cold_credential: Credential::Script(h),
                ..
            } => Some(*h),
            // RegDRep and the deposit-bearing ConwayStakeRegistration with a
            // script credential are part of the certifying scripts-needed set
            // (getScriptWitnessConwayTxCert returns credScriptHash for both), so
            // they must be enumerated here too — otherwise the PV11 V3
            // reference-input disjointness check (mod.rs) misses a V3 cert script
            // and falsely accepts. Mirrors check_script_redeemers /
            // check_extra_redeemers.
            Certificate::RegDRep {
                credential: Credential::Script(h),
                ..
            } => Some(*h),
            Certificate::UnregDRep {
                credential: Credential::Script(h),
                ..
            } => Some(*h),
            Certificate::UpdateDRep {
                credential: Credential::Script(h),
                ..
            } => Some(*h),
            Certificate::ConwayStakeRegistration {
                credential: Credential::Script(h),
                ..
            } => Some(*h),
            _ => None,
        };
        if let Some(hash) = script_hash {
            if let Some(&ver) = version_map.get(&hash) {
                // Cert tag = 2
                result.insert((2u8, idx as u32), ver);
            }
        }
    }

    // --------------------------------------------------------------- Reward
    // Withdrawals are iterated in LEDGER `AccountAddress` order (not the raw
    // BTreeMap byte order).  Script stake
    // credentials occupy bytes 1..29 of the reward address.  The header nibble
    // bit-4 distinguishes script (1) from key (0) credentials:
    //   0xF0/0xF1 = script stake credential on testnet/mainnet (the low nibble
    //   is the network id: 0 = testnet, 1 = mainnet).
    for (idx, reward_addr) in ledger_ordered_withdrawal_accounts(&body.withdrawals)
        .into_iter()
        .enumerate()
    {
        if reward_addr.len() < 29 {
            continue;
        }
        let header = reward_addr[0];
        // Bit 4 of the first byte: 1 = script credential.
        if (header & 0x10) == 0 {
            continue; // key credential — no redeemer required
        }
        let hash_bytes: &[u8] = &reward_addr[1..29];
        if let Ok(hash_arr) = <[u8; 28]>::try_from(hash_bytes) {
            let hash = Hash28::from_bytes(hash_arr);
            if let Some(&ver) = version_map.get(&hash) {
                // Reward tag = 3
                result.insert((3u8, idx as u32), ver);
            }
        }
    }

    // ------------------------------------------------------------------ Vote
    // Voters are iterated in LEDGER `Voter` order (`ledger_ordered_voters`).  Only
    // `ConstitutionalCommittee(Script)` and `DRep(Script)` carry a script
    // credential.  `StakePool` voters are key hashes and are never scripts.
    for (idx, voter) in ledger_ordered_voters(&body.voting_procedures)
        .into_iter()
        .enumerate()
    {
        let script_hash: Option<Hash28> = match voter {
            Voter::ConstitutionalCommittee(Credential::Script(h))
            | Voter::DRep(Credential::Script(h)) => Some(*h),
            _ => None,
        };
        if let Some(hash) = script_hash {
            if let Some(&ver) = version_map.get(&hash) {
                // Vote tag = 4
                result.insert((4u8, idx as u32), ver);
            }
        }
    }

    // --------------------------------------------------------------- Propose
    // Only `ParameterChange` and `TreasuryWithdrawals` carry a `policy_hash`.
    // The policy hash IS the script hash (it is the hash of the constitution
    // script), so we look it up directly in version_map.
    for (idx, proposal) in body.proposal_procedures.iter().enumerate() {
        let policy_hash: Option<Hash28> = match &proposal.gov_action {
            GovAction::ParameterChange { policy_hash, .. } => *policy_hash,
            GovAction::TreasuryWithdrawals { policy_hash, .. } => *policy_hash,
            _ => None,
        };
        if let Some(hash) = policy_hash {
            if let Some(&ver) = version_map.get(&hash) {
                // Propose tag = 5
                result.insert((5u8, idx as u32), ver);
            }
        }
    }

    result
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use dugite_primitives::address::{Address, ByronAddress};
    use dugite_primitives::credentials::Credential;
    use dugite_primitives::era::Era;
    use dugite_primitives::hash::{Hash28, Hash32};
    use dugite_primitives::protocol_params::ProtocolParameters;
    use dugite_primitives::transaction::{
        Certificate, ExUnits, GovActionId, OutputDatum, PlutusData, Redeemer, RedeemerTag,
        Transaction, TransactionBody, TransactionInput, TransactionOutput, TransactionWitnessSet,
        Vote, Voter, VotingProcedure,
    };
    use dugite_primitives::value::{AssetName, Lovelace, Value};

    use crate::utxo::UtxoSet;
    use crate::validation::ValidationError;

    use super::{check_collateral, check_max_collateral_inputs};

    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------

    /// Build a minimal `TransactionInput` from a seed byte.
    fn input(seed: u8) -> TransactionInput {
        TransactionInput {
            transaction_id: Hash32::from_bytes([seed; 32]),
            index: 0,
        }
    }

    /// Build a `TransactionOutput` carrying a pure-ADA value at a Byron address.
    fn ada_output(coin: u64) -> TransactionOutput {
        TransactionOutput {
            address: Address::Byron(ByronAddress {
                payload: vec![0u8; 32],
            }),
            value: Value::lovelace(coin),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        }
    }

    /// Build a `TransactionOutput` carrying coin + a single native token.
    fn multi_asset_output(coin: u64, policy: [u8; 28], token_qty: u64) -> TransactionOutput {
        let mut ma: BTreeMap<_, BTreeMap<AssetName, u64>> = BTreeMap::new();
        ma.entry(Hash28::from_bytes(policy))
            .or_default()
            .insert(AssetName(b"tok".to_vec()), token_qty);
        TransactionOutput {
            address: Address::Byron(ByronAddress {
                payload: vec![0u8; 32],
            }),
            value: Value {
                coin: Lovelace(coin),
                multi_asset: ma,
            },
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        }
    }

    /// Build a minimal Plutus transaction skeleton.  The caller patches whichever
    /// fields are needed for the specific test scenario.
    fn make_plutus_tx(fee: u64, col_inputs: Vec<TransactionInput>) -> Transaction {
        Transaction {
            hash: Hash32::ZERO,
            era: Era::Conway,
            body: TransactionBody {
                inputs: vec![input(0xA0)],
                outputs: vec![ada_output(0)],
                fee: Lovelace(fee),
                ttl: None,
                certificates: vec![],
                withdrawals: BTreeMap::new(),
                auxiliary_data_hash: None,
                validity_interval_start: None,
                mint: BTreeMap::new(),
                script_data_hash: None,
                collateral: col_inputs,
                required_signers: vec![],
                network_id: None,
                collateral_return: None,
                total_collateral: None,
                reference_inputs: vec![],
                update: None,
                voting_procedures: BTreeMap::new(),
                proposal_procedures: vec![],
                treasury_value: None,
                donation: None,
                sub_transactions: vec![],
                starting_account_balance_intervals: Vec::new(),
                required_top_level_guards: Vec::new(),
                account_balance_intervals: vec![],
                direct_deposits: ::std::collections::BTreeMap::new(),
                guards: Vec::new(),
            },
            // Include a V2 script so `has_plutus_scripts()` is satisfied when
            // the full validate_transaction path is exercised.  For direct
            // `check_collateral` calls this field is irrelevant but mirrors
            // real-world transactions for clarity.
            witness_set: TransactionWitnessSet {
                vkey_witnesses: vec![],
                native_scripts: vec![],
                bootstrap_witnesses: vec![],
                plutus_v1_scripts: vec![],
                plutus_v2_scripts: vec![vec![0x01, 0x02]],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                redeemers: vec![Redeemer {
                    tag: RedeemerTag::Spend,
                    index: 0,
                    data: PlutusData::Integer(num_bigint::BigInt::from(0i128)),
                    ex_units: ExUnits {
                        mem: 100,
                        steps: 100,
                    },
                }],
                raw_redeemers_cbor: None,
                raw_plutus_data_cbor: None,
                original_script_data_hash: None,
            },
            is_valid: true,
            auxiliary_data: None,
            raw_cbor: None,
            raw_body_cbor: None,
            raw_witness_cbor: None,
        }
    }

    /// Build a default `ProtocolParameters` with sensible collateral settings.
    fn default_params() -> ProtocolParameters {
        let mut p = ProtocolParameters::mainnet_defaults();
        // 150 % collateral percentage, max 3 inputs — same as mainnet defaults.
        p.collateral_percentage = 150;
        p.max_collateral_inputs = 3;
        // Generous per-tx ex-unit limits so normal tests don't trip the budget.
        p.max_tx_ex_units = ExUnits {
            mem: 14_000_000,
            steps: 10_000_000_000,
        };
        p
    }

    /// `redeemer_script_version_map` must enumerate the deposit-bearing
    /// `ConwayStakeRegistration` and `RegDRep` certs (script credential) so the
    /// PV11 V3 reference-input disjointness check sees their V3 script. Mirrors
    /// the check_script_redeemers / check_extra_redeemers cert set. Regression
    /// for adversarial-review finding V207-CERT-REDEEMER-01.
    #[test]
    fn test_version_map_includes_conway_stake_reg_and_regdrep_certs() {
        use super::redeemer_script_version_map;
        let h_reg = Hash28::from_bytes([0x51; 28]);
        let h_drep = Hash28::from_bytes([0x52; 28]);
        let mut tx = make_plutus_tx(200_000, vec![]);
        tx.body.certificates = vec![
            Certificate::ConwayStakeRegistration {
                credential: Credential::Script(h_reg),
                deposit: Lovelace(2_000_000),
            },
            Certificate::RegDRep {
                credential: Credential::Script(h_drep),
                deposit: Lovelace(500_000_000),
                anchor: None,
            },
        ];
        let mut version_map: std::collections::HashMap<Hash28, u8> =
            std::collections::HashMap::new();
        version_map.insert(h_reg, 3);
        version_map.insert(h_drep, 3);
        let utxo = UtxoSet::new();
        let result = redeemer_script_version_map(&tx, &utxo, &version_map);
        // Cert tag = 2; cert index 0 = ConwayStakeRegistration, 1 = RegDRep.
        assert_eq!(
            result.get(&(2u8, 0u32)),
            Some(&3u8),
            "deposit-bearing ConwayStakeRegistration(script) must map to its V3 version"
        );
        assert_eq!(
            result.get(&(2u8, 1u32)),
            Some(&3u8),
            "RegDRep(script) must map to its V3 version"
        );
    }

    // -----------------------------------------------------------------------
    // Test 1: valid collateral — no collateral-related errors
    // -----------------------------------------------------------------------

    /// A Plutus transaction with a single collateral input of 10 M lovelace,
    /// fee of 200 K, and collateral_percentage = 150.
    ///
    /// Required collateral = ceil(200_000 * 150 / 100) = 300_000.
    /// Provided = 10_000_000 → well above required.  No errors expected.
    #[test]
    fn test_valid_collateral() {
        let col = input(0xC0);
        let mut utxo = UtxoSet::new();
        utxo.insert(col.clone(), ada_output(10_000_000));

        let tx = make_plutus_tx(200_000, vec![col]);
        let params = default_params();
        let mut errors: Vec<ValidationError> = Vec::new();
        check_collateral(&tx, &utxo, &params, &mut errors);

        let collateral_errors: Vec<_> = errors
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    ValidationError::InsufficientCollateral { .. }
                        | ValidationError::TooManyCollateralInputs { .. }
                        | ValidationError::CollateralHasTokens(_)
                        | ValidationError::CollateralMismatch { .. }
                )
            })
            .collect();
        assert!(
            collateral_errors.is_empty(),
            "expected no collateral errors, got: {collateral_errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 2: no collateral inputs — must error
    // -----------------------------------------------------------------------

    /// A Plutus transaction with an empty collateral list reports BOTH
    /// `InsufficientCollateral` (balance 0 against `ceil(fee * pct / 100)`) and
    /// `NoCollateralInputs`, in that order: Haskell's `validateTotalCollateral`
    /// is one accumulating `sequenceA_` (Babbage/Rules/Utxo.hs L244-253), Part 5
    /// then Part 7.
    #[test]
    fn test_no_collateral_inputs() {
        let utxo = UtxoSet::new();
        let tx = make_plutus_tx(200_000, vec![]);
        let params = default_params();
        let mut errors: Vec<ValidationError> = Vec::new();
        check_collateral(&tx, &utxo, &params, &mut errors);

        let collateral_errors: Vec<&ValidationError> = errors
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    ValidationError::InsufficientCollateral { .. }
                        | ValidationError::NoCollateralInputs
                )
            })
            .collect();
        assert!(
            matches!(
                collateral_errors.as_slice(),
                [
                    ValidationError::InsufficientCollateral { balance: 0, .. },
                    ValidationError::NoCollateralInputs
                ]
            ),
            "expected [InsufficientCollateral{{0}}, NoCollateralInputs], got: {errors:?}"
        );
    }

    /// `null utxoCollateral` is over the inputs that RESOLVE
    /// (`Map.restrictKeys utxo collateral`): a collateral input naming an absent
    /// UTxO is dropped, so a transaction whose only collateral input is absent
    /// also has no collateral inputs.
    #[test]
    fn test_unresolved_collateral_input_is_no_collateral_inputs() {
        let utxo = UtxoSet::new();
        let absent = input(0xAB);
        let tx = make_plutus_tx(200_000, vec![absent]);
        let params = default_params();
        let mut errors: Vec<ValidationError> = Vec::new();
        check_collateral(&tx, &utxo, &params, &mut errors);
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::NoCollateralInputs)),
            "got: {errors:?}"
        );
    }

    /// With collateral inputs that resolve, `NoCollateralInputs` is never raised.
    #[test]
    fn test_resolved_collateral_input_is_not_no_collateral_inputs() {
        let mut utxo = UtxoSet::new();
        let col = input(0xCD);
        utxo.insert(col.clone(), ada_output(10_000_000));
        let tx = make_plutus_tx(200_000, vec![col]);
        let params = default_params();
        let mut errors: Vec<ValidationError> = Vec::new();
        check_collateral(&tx, &utxo, &params, &mut errors);
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::NoCollateralInputs)),
            "got: {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 3: too many collateral inputs
    // -----------------------------------------------------------------------

    /// 4 collateral inputs when `max_collateral_inputs = 3`.
    ///
    /// `check_max_collateral_inputs` is now a standalone, unconditionally-run
    /// function (see its doc comment) — no longer nested inside
    /// `check_collateral`, so this test calls it directly.
    #[test]
    fn test_too_many_collateral_inputs() {
        let cols: Vec<TransactionInput> = (0u8..4).map(|i| input(0xC0 + i)).collect();

        let mut utxo = UtxoSet::new();
        for col in &cols {
            utxo.insert(col.clone(), ada_output(5_000_000));
        }

        let mut tx = make_plutus_tx(200_000, cols);
        // Ensure fee is small so collateral is definitely enough in absolute terms.
        tx.body.fee = Lovelace(200_000);

        let mut params = default_params();
        params.max_collateral_inputs = 3;

        let mut errors: Vec<ValidationError> = Vec::new();
        check_max_collateral_inputs(&tx, &params, &mut errors);

        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::TooManyCollateralInputs { max: 3, actual: 4 }
            )),
            "expected TooManyCollateralInputs{{max:3,actual:4}}, got: {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 4: insufficient collateral value
    // -----------------------------------------------------------------------

    /// fee = 1_000_000, pct = 150 → required = 1_500_000.
    /// Provided effective collateral = 1_000_000 → must fail.
    #[test]
    fn test_insufficient_collateral_value() {
        let col = input(0xC1);
        let mut utxo = UtxoSet::new();
        // Only 1 M lovelace in collateral; required is 1.5 M.
        utxo.insert(col.clone(), ada_output(1_000_000));

        let mut tx = make_plutus_tx(1_000_000, vec![col]);
        tx.body.fee = Lovelace(1_000_000);

        let params = default_params(); // collateral_percentage = 150

        let mut errors: Vec<ValidationError> = Vec::new();
        check_collateral(&tx, &utxo, &params, &mut errors);

        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::InsufficientCollateral { .. })),
            "expected InsufficientCollateral, got: {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 5: collateral_return absorbs all tokens → net is pure ADA → passes
    // -----------------------------------------------------------------------

    /// Collateral input carries 5 M ADA + 100 "tok" tokens.
    /// `collateral_return` sends the 100 tokens back, so the net is pure ADA.
    /// Must not produce `CollateralHasTokens`.
    #[test]
    fn test_collateral_return_multiasset() {
        let policy = [0xAB; 28];
        let col = input(0xC2);

        let mut utxo = UtxoSet::new();
        // Collateral input: 5 M ADA + 100 tokens.
        utxo.insert(col.clone(), multi_asset_output(5_000_000, policy, 100));

        // collateral_return absorbs the 100 tokens and returns them to the
        // wallet; only leaves the ADA difference (which must cover the fee).
        let col_return = multi_asset_output(4_700_000, policy, 100);

        let mut tx = make_plutus_tx(200_000, vec![col]);
        tx.body.fee = Lovelace(200_000);
        tx.body.collateral_return = Some(col_return);

        let params = default_params();
        let mut errors: Vec<ValidationError> = Vec::new();
        check_collateral(&tx, &utxo, &params, &mut errors);

        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::CollateralHasTokens(_))),
            "expected no CollateralHasTokens, got: {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 6: non-ADA in net collateral without collateral_return → error
    // -----------------------------------------------------------------------

    /// Collateral input carries 5 M ADA + 100 tokens.
    /// No `collateral_return` to absorb the tokens → net collateral has tokens.
    /// Must produce `CollateralHasTokens`.
    #[test]
    fn test_non_ada_in_net_collateral() {
        let policy = [0xBC; 28];
        let col = input(0xC3);

        let mut utxo = UtxoSet::new();
        utxo.insert(col.clone(), multi_asset_output(5_000_000, policy, 50));

        let mut tx = make_plutus_tx(200_000, vec![col]);
        tx.body.fee = Lovelace(200_000);
        // No collateral_return → net has tokens.

        let params = default_params();
        let mut errors: Vec<ValidationError> = Vec::new();
        check_collateral(&tx, &utxo, &params, &mut errors);

        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::CollateralHasTokens(_))),
            "expected CollateralHasTokens, got: {errors:?}"
        );
    }

    /// The collateral failures are reported in the ERA's order. One collateral input
    /// that is both far too small for the fee and carries a token:
    ///   Alonzo (`Alonzo/Rules/Utxo.hs:325-337`)   -> InsufficientCollateral, then CollateralHasTokens
    ///   Babbage+ (`Babbage/Rules/Utxo.hs:235-253`) -> CollateralHasTokens, then InsufficientCollateral
    #[test]
    fn collateral_failures_follow_the_eras_order() {
        use dugite_primitives::era::Era;
        let col = input(0xC9);
        let mut utxo = UtxoSet::new();
        utxo.insert(col.clone(), multi_asset_output(100, [0xBD; 28], 5));

        let order = |era: Era| -> Vec<&'static str> {
            let mut tx = make_plutus_tx(10_000_000, vec![col.clone()]);
            tx.era = era;
            tx.body.fee = Lovelace(10_000_000);
            let mut errors: Vec<ValidationError> = Vec::new();
            check_collateral(&tx, &utxo, &default_params(), &mut errors);
            errors
                .iter()
                .filter_map(|e| match e {
                    ValidationError::InsufficientCollateral { .. } => Some("insufficient"),
                    ValidationError::CollateralHasTokens(_) => Some("tokens"),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(order(Era::Alonzo), ["insufficient", "tokens"]);
        assert_eq!(order(Era::Babbage), ["tokens", "insufficient"]);
        assert_eq!(order(Era::Conway), ["tokens", "insufficient"]);
    }

    // -----------------------------------------------------------------------
    // Test 7: total_collateral field mismatch
    // -----------------------------------------------------------------------

    /// Effective collateral = 1_000_000, but `total_collateral` is declared as
    /// 500_000.  Must produce `CollateralMismatch`.
    #[test]
    fn test_total_collateral_field_mismatch() {
        let col = input(0xC4);
        let mut utxo = UtxoSet::new();
        utxo.insert(col.clone(), ada_output(1_000_000));

        let mut tx = make_plutus_tx(200_000, vec![col]);
        tx.body.fee = Lovelace(200_000);
        // Declare the wrong amount.
        tx.body.total_collateral = Some(Lovelace(500_000));

        let params = default_params();
        let mut errors: Vec<ValidationError> = Vec::new();
        check_collateral(&tx, &utxo, &params, &mut errors);

        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::CollateralMismatch {
                    declared: 500_000,
                    computed: 1_000_000,
                }
            )),
            "expected CollateralMismatch{{declared:500_000,computed:1_000_000}}, got: {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 7b (#789): over-declared collateral_return token → negative
    // residual must still flag CollateralHasTokens
    // -----------------------------------------------------------------------

    /// Collateral input is pure ADA (no tokens at all). `collateral_return`
    /// declares 5 units of a token the collateral inputs never held, so the
    /// net residual for that token is `0 - 5 = -5` — NEGATIVE, not positive.
    /// Haskell's `isAdaOnly (collBalance <-> return)` rejects any non-zero
    /// entry (`Map.null`), so this must still produce `CollateralHasTokens`;
    /// a `qty > 0` predicate misses it entirely (#789).
    #[test]
    fn test_collateral_return_over_declares_token_negative_residual() {
        let policy = [0xCDu8; 28];
        let col = input(0xC5);

        let mut utxo = UtxoSet::new();
        // Collateral input: pure ADA, no multi-asset at all.
        utxo.insert(col.clone(), ada_output(5_000_000));

        // collateral_return declares a token the inputs never held.
        let col_return = multi_asset_output(4_700_000, policy, 5);

        let mut tx = make_plutus_tx(200_000, vec![col]);
        tx.body.fee = Lovelace(200_000);
        tx.body.collateral_return = Some(col_return);

        let params = default_params();
        let mut errors: Vec<ValidationError> = Vec::new();
        check_collateral(&tx, &utxo, &params, &mut errors);

        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::CollateralHasTokens(_))),
            "over-declared collateral_return token (negative net residual) must \
             still produce CollateralHasTokens, got: {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 7c (#801): fee=0 with over-declared collateral_return coin ->
    // negative effective collateral must still be InsufficientCollateral
    // -----------------------------------------------------------------------

    /// `collateral_return` declares MORE ada than the collateral input held,
    /// so `effective_collateral = 1_000_000 - 1_500_000 = -500_000`. At
    /// `fee=0`, the old `saturating_sub`-based unsigned computation clamped
    /// this to 0, which would have satisfied
    /// `effective_collateral(=0) >= ceil(0 * pct / 100) = 0` — silently
    /// accepting an under-collateralized (indeed negative-balance) tx.
    /// Haskell's signed `DeltaCoin` never allows a negative balance to pass
    /// (`100*bal >= collPerc*txfee` fails for any negative `bal`), so this
    /// must produce `InsufficientCollateral` even at fee=0.
    #[test]
    fn test_negative_effective_collateral_at_zero_fee_is_insufficient() {
        let col = input(0xC6);
        let mut utxo = UtxoSet::new();
        utxo.insert(col.clone(), ada_output(1_000_000));

        let mut tx = make_plutus_tx(0, vec![col]);
        tx.body.fee = Lovelace(0);
        // Over-declare: return coin (1.5M) exceeds collateral input coin (1M).
        tx.body.collateral_return = Some(ada_output(1_500_000));

        let params = default_params();
        let mut errors: Vec<ValidationError> = Vec::new();
        check_collateral(&tx, &utxo, &params, &mut errors);

        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::InsufficientCollateral { .. })),
            "negative effective collateral at fee=0 must produce \
             InsufficientCollateral, got: {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 8: ExUnits memory limit exceeded
    // -----------------------------------------------------------------------

    /// Single redeemer with mem = max + 1 → must produce `ExUnitsExceeded`.
    #[test]
    fn test_ex_units_memory_exceeded() {
        let col = input(0xC5);
        let mut utxo = UtxoSet::new();
        utxo.insert(col.clone(), ada_output(10_000_000));

        let mut tx = make_plutus_tx(200_000, vec![col]);
        let mut params = default_params();
        let mem_limit = 14_000_000u64;
        params.max_tx_ex_units = ExUnits {
            mem: mem_limit,
            steps: 10_000_000_000,
        };
        // Replace the default redeemer with one that exceeds the memory cap.
        tx.witness_set.redeemers = vec![Redeemer {
            tag: RedeemerTag::Spend,
            index: 0,
            data: PlutusData::Integer(num_bigint::BigInt::from(0i128)),
            ex_units: ExUnits {
                mem: mem_limit + 1,
                steps: 100,
            },
        }];

        let mut errors: Vec<ValidationError> = Vec::new();
        check_collateral(&tx, &utxo, &params, &mut errors);

        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::ExUnitsExceeded { .. })),
            "expected ExUnitsExceeded (mem), got: {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 9: ExUnits steps limit exceeded
    // -----------------------------------------------------------------------

    /// Single redeemer with steps = max + 1 → must produce `ExUnitsExceeded`.
    #[test]
    fn test_ex_units_steps_exceeded() {
        let col = input(0xC6);
        let mut utxo = UtxoSet::new();
        utxo.insert(col.clone(), ada_output(10_000_000));

        let mut tx = make_plutus_tx(200_000, vec![col]);
        let mut params = default_params();
        let steps_limit = 10_000_000_000u64;
        params.max_tx_ex_units = ExUnits {
            mem: 14_000_000,
            steps: steps_limit,
        };
        // Replace the default redeemer with one that exceeds the steps cap.
        tx.witness_set.redeemers = vec![Redeemer {
            tag: RedeemerTag::Spend,
            index: 0,
            data: PlutusData::Integer(num_bigint::BigInt::from(0i128)),
            ex_units: ExUnits {
                mem: 100,
                steps: steps_limit + 1,
            },
        }];

        let mut errors: Vec<ValidationError> = Vec::new();
        check_collateral(&tx, &utxo, &params, &mut errors);

        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::ExUnitsExceeded { .. })),
            "expected ExUnitsExceeded (steps), got: {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 10: Spend redeemer index out of bounds
    // -----------------------------------------------------------------------

    /// The transaction body has 1 input (index 0), but the Spend redeemer
    /// references index = 5.  Must produce `RedeemerIndexOutOfRange`.
    #[test]
    fn test_redeemer_index_out_of_bounds() {
        let col = input(0xC7);
        let mut utxo = UtxoSet::new();
        utxo.insert(col.clone(), ada_output(10_000_000));

        let mut tx = make_plutus_tx(200_000, vec![col]);
        // Replace the default redeemer with one at a bogus index.
        tx.witness_set.redeemers = vec![Redeemer {
            tag: RedeemerTag::Spend,
            index: 5,
            data: PlutusData::Integer(num_bigint::BigInt::from(0i128)),
            ex_units: ExUnits {
                mem: 100,
                steps: 100,
            },
        }];
        // Exactly 1 input in the body (inputs: vec![input(0xA0)] from make_plutus_tx).

        let params = default_params();
        let mut errors: Vec<ValidationError> = Vec::new();
        check_collateral(&tx, &utxo, &params, &mut errors);

        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::RedeemerIndexOutOfRange {
                    tag,
                    index: 5,
                    max: 1,
                } if tag == "Spend"
            )),
            "expected RedeemerIndexOutOfRange{{tag:Spend,index:5,max:1}}, got: {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Test 11: Vote redeemer index assignment matches BTreeMap order
    // -----------------------------------------------------------------------

    /// Three voters in `voting_procedures`:
    ///   - CC key-credential voter (hash [0x01; 28])
    ///   - DRep key-credential voter (hash [0x02; 28])
    ///   - SPO voter (Hash32 [0x03; 32])
    ///
    /// Canonical BTreeMap ordering (derived from `Voter: Ord`) is:
    ///   CC < DRep < StakePool  (discriminant order)
    ///
    /// A Vote redeemer at index 3 must be flagged as out of range (max = 3,
    /// valid range is 0..2), confirming the upper bound is `vote_voter_count`.
    #[test]
    fn test_vote_redeemer_ordering() {
        let col = input(0xC8);
        let mut utxo = UtxoSet::new();
        utxo.insert(col.clone(), ada_output(10_000_000));

        // Three distinct voters: CC < DRep < SPO in BTreeMap order.
        let cc_voter = Voter::ConstitutionalCommittee(Credential::VerificationKey(
            Hash28::from_bytes([0x01; 28]),
        ));
        let drep_voter = Voter::DRep(Credential::VerificationKey(Hash28::from_bytes([0x02; 28])));
        let spo_voter = Voter::StakePool(Hash32::from_bytes([0x03; 32]));

        let dummy_proc = VotingProcedure {
            vote: Vote::Yes,
            anchor: None,
        };
        let dummy_action = GovActionId {
            transaction_id: Hash32::ZERO,
            action_index: 0,
        };

        let mut voting_procedures: BTreeMap<Voter, BTreeMap<GovActionId, VotingProcedure>> =
            BTreeMap::new();
        voting_procedures
            .entry(cc_voter)
            .or_default()
            .insert(dummy_action.clone(), dummy_proc.clone());
        voting_procedures
            .entry(drep_voter)
            .or_default()
            .insert(dummy_action.clone(), dummy_proc.clone());
        voting_procedures
            .entry(spo_voter)
            .or_default()
            .insert(dummy_action, dummy_proc);

        let mut tx = make_plutus_tx(200_000, vec![col]);
        tx.body.voting_procedures = voting_procedures;
        // A Vote redeemer at index 3 is out of range (max = 3, valid indices 0..2).
        tx.witness_set.redeemers = vec![Redeemer {
            tag: RedeemerTag::Vote,
            index: 3,
            data: PlutusData::Integer(num_bigint::BigInt::from(0i128)),
            ex_units: ExUnits {
                mem: 100,
                steps: 100,
            },
        }];

        let params = default_params();
        let mut errors: Vec<ValidationError> = Vec::new();
        check_collateral(&tx, &utxo, &params, &mut errors);

        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::RedeemerIndexOutOfRange {
                    tag,
                    index: 3,
                    max: 3,
                } if tag == "Vote"
            )),
            "expected RedeemerIndexOutOfRange{{tag:Vote,index:3,max:3}}, got: {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Tests for check_extra_redeemers
    // -----------------------------------------------------------------------

    /// A Spend redeemer at index 99 with no corresponding Plutus-script-locked
    /// input at that index must produce an `ExtraRedeemer` error.
    #[test]
    fn test_extra_redeemer_spend_no_matching_input() {
        use dugite_primitives::address::EnterpriseAddress;

        use super::{check_extra_redeemers, plutus_script_version_map};

        // One Plutus V2-script-locked input at sorted index 0.
        // The script hash must be derived from an actual V2 script in the
        // witness set so that `plutus_script_version_map` returns version > 0.
        let plutus_v2_script = vec![0x55u8, 0xAB, 0xCD]; // synthetic script bytes
        let script_hash = dugite_primitives::hash::blake2b_224_tagged(2, &plutus_v2_script);
        let inp = TransactionInput {
            transaction_id: Hash32::from_bytes([0x01; 32]),
            index: 0,
        };
        let mut utxo_set = UtxoSet::new();
        utxo_set.insert(
            inp.clone(),
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    payment: Credential::Script(script_hash),
                    network: dugite_primitives::network::NetworkId::Mainnet,
                }),
                value: Value::lovelace(2_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // Redeemer at index 99 — no Plutus-script-locked input at that position.
        let tx = Transaction {
            hash: Hash32::ZERO,
            era: Era::Conway,
            body: TransactionBody {
                inputs: vec![inp],
                outputs: vec![],
                fee: Lovelace(0),
                ttl: None,
                certificates: vec![],
                withdrawals: BTreeMap::new(),
                auxiliary_data_hash: None,
                validity_interval_start: None,
                mint: BTreeMap::new(),
                script_data_hash: None,
                collateral: vec![],
                required_signers: vec![],
                network_id: None,
                collateral_return: None,
                total_collateral: None,
                reference_inputs: vec![],
                update: None,
                voting_procedures: BTreeMap::new(),
                proposal_procedures: vec![],
                treasury_value: None,
                donation: None,
                sub_transactions: vec![],
                starting_account_balance_intervals: Vec::new(),
                required_top_level_guards: Vec::new(),
                account_balance_intervals: vec![],
                direct_deposits: ::std::collections::BTreeMap::new(),
                guards: Vec::new(),
            },
            witness_set: TransactionWitnessSet {
                vkey_witnesses: vec![],
                native_scripts: vec![],
                bootstrap_witnesses: vec![],
                plutus_v1_scripts: vec![],
                plutus_v2_scripts: vec![plutus_v2_script],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                redeemers: vec![Redeemer {
                    tag: RedeemerTag::Spend,
                    index: 99,
                    data: PlutusData::Integer(num_bigint::BigInt::from(0i128)),
                    ex_units: ExUnits {
                        mem: 100,
                        steps: 100,
                    },
                }],
                raw_redeemers_cbor: None,
                raw_plutus_data_cbor: None,
                original_script_data_hash: None,
            },
            is_valid: true,
            auxiliary_data: None,
            raw_cbor: None,
            raw_body_cbor: None,
            raw_witness_cbor: None,
        };

        let sv = plutus_script_version_map(&tx, &utxo_set);
        let mut errors: Vec<ValidationError> = Vec::new();
        check_extra_redeemers(&tx, &utxo_set, &sv, 9, &mut errors);

        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::ExtraRedeemer { tag, index: 99 } if tag == "Spend"
            )),
            "expected ExtraRedeemer{{tag:Spend,index:99}}, got: {errors:?}"
        );
    }

    /// A Spend redeemer at the correct index 0 for a Plutus-script-locked input
    /// must NOT produce an `ExtraRedeemer` error.
    #[test]
    fn test_extra_redeemer_spend_valid_index_no_error() {
        use dugite_primitives::address::EnterpriseAddress;

        use super::{check_extra_redeemers, plutus_script_version_map};

        // Plutus V1-script-locked input — derive hash from the actual script bytes.
        let plutus_v1_script = vec![0x77u8, 0xCD, 0xEF];
        let script_hash = dugite_primitives::hash::blake2b_224_tagged(1, &plutus_v1_script);
        let inp = TransactionInput {
            transaction_id: Hash32::from_bytes([0x02; 32]),
            index: 0,
        };
        let mut utxo_set = UtxoSet::new();
        utxo_set.insert(
            inp.clone(),
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    payment: Credential::Script(script_hash),
                    network: dugite_primitives::network::NetworkId::Mainnet,
                }),
                value: Value::lovelace(5_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // Redeemer at index 0 — matches the single Plutus-script-locked input.
        let tx = Transaction {
            hash: Hash32::ZERO,
            era: Era::Conway,
            body: TransactionBody {
                inputs: vec![inp],
                outputs: vec![],
                fee: Lovelace(0),
                ttl: None,
                certificates: vec![],
                withdrawals: BTreeMap::new(),
                auxiliary_data_hash: None,
                validity_interval_start: None,
                mint: BTreeMap::new(),
                script_data_hash: None,
                collateral: vec![],
                required_signers: vec![],
                network_id: None,
                collateral_return: None,
                total_collateral: None,
                reference_inputs: vec![],
                update: None,
                voting_procedures: BTreeMap::new(),
                proposal_procedures: vec![],
                treasury_value: None,
                donation: None,
                sub_transactions: vec![],
                starting_account_balance_intervals: Vec::new(),
                required_top_level_guards: Vec::new(),
                account_balance_intervals: vec![],
                direct_deposits: ::std::collections::BTreeMap::new(),
                guards: Vec::new(),
            },
            witness_set: TransactionWitnessSet {
                vkey_witnesses: vec![],
                native_scripts: vec![],
                bootstrap_witnesses: vec![],
                plutus_v1_scripts: vec![plutus_v1_script],
                plutus_v2_scripts: vec![],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                redeemers: vec![Redeemer {
                    tag: RedeemerTag::Spend,
                    index: 0,
                    data: PlutusData::Integer(num_bigint::BigInt::from(0i128)),
                    ex_units: ExUnits {
                        mem: 100,
                        steps: 100,
                    },
                }],
                raw_redeemers_cbor: None,
                raw_plutus_data_cbor: None,
                original_script_data_hash: None,
            },
            is_valid: true,
            auxiliary_data: None,
            raw_cbor: None,
            raw_body_cbor: None,
            raw_witness_cbor: None,
        };

        let sv = plutus_script_version_map(&tx, &utxo_set);
        let mut errors: Vec<ValidationError> = Vec::new();
        check_extra_redeemers(&tx, &utxo_set, &sv, 9, &mut errors);

        let extra_errors: Vec<_> = errors
            .iter()
            .filter(|e| matches!(e, ValidationError::ExtraRedeemer { .. }))
            .collect();
        assert!(
            extra_errors.is_empty(),
            "expected no ExtraRedeemer errors, got: {extra_errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Tests for ScriptsNotPaidUTxO check
    // -----------------------------------------------------------------------

    /// A collateral input at a script-locked Enterprise address must produce
    /// a `ScriptLockedCollateral` error (Haskell `ScriptsNotPaidUTxO`).
    #[test]
    fn test_script_locked_collateral_rejected() {
        use dugite_primitives::address::EnterpriseAddress;

        let script_hash = Hash28::from_bytes([0xDE; 28]);
        let col = input(0xD0);
        let mut utxo = UtxoSet::new();
        // Collateral UTxO at a script-locked Enterprise address
        utxo.insert(
            col.clone(),
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    payment: Credential::Script(script_hash),
                    network: dugite_primitives::network::NetworkId::Mainnet,
                }),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let tx = make_plutus_tx(200_000, vec![col]);
        let params = default_params();
        let mut errors: Vec<ValidationError> = Vec::new();
        check_collateral(&tx, &utxo, &params, &mut errors);

        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ValidationError::ScriptLockedCollateral { .. })),
            "expected ScriptLockedCollateral error, got: {errors:?}"
        );
    }

    /// A collateral input at a VKey Enterprise address must NOT produce a
    /// `ScriptLockedCollateral` error.
    #[test]
    fn test_vkey_collateral_accepted() {
        use dugite_primitives::address::EnterpriseAddress;

        let vkey_hash = Hash28::from_bytes([0xEF; 28]);
        let col = input(0xD1);
        let mut utxo = UtxoSet::new();
        // Collateral UTxO at a VKey Enterprise address
        utxo.insert(
            col.clone(),
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    payment: Credential::VerificationKey(vkey_hash),
                    network: dugite_primitives::network::NetworkId::Mainnet,
                }),
                value: Value::lovelace(10_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        let tx = make_plutus_tx(200_000, vec![col]);
        let params = default_params();
        let mut errors: Vec<ValidationError> = Vec::new();
        check_collateral(&tx, &utxo, &params, &mut errors);

        let script_locked_errors: Vec<_> = errors
            .iter()
            .filter(|e| matches!(e, ValidationError::ScriptLockedCollateral { .. }))
            .collect();
        assert!(
            script_locked_errors.is_empty(),
            "expected no ScriptLockedCollateral errors, got: {script_locked_errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Tests for Reward/Cert/Vote native-script exemption (#758 review follow-up)
    // -----------------------------------------------------------------------

    // Helper: build a reward address with bit-4 of header set (script stake
    // credential), embedding 28-byte `hash` at bytes 1..29.
    fn script_reward_addr(hash: &Hash28) -> Vec<u8> {
        // Header 0xF0 = script stake credential on mainnet (bit-4 = script).
        let mut addr = vec![0xF0u8];
        addr.extend_from_slice(hash.as_bytes());
        addr
    }

    // Helper: build a minimal transaction with no inputs/outputs/collateral,
    // just enough to call check_script_redeemers.
    fn make_bare_tx(redeemers: Vec<Redeemer>) -> Transaction {
        Transaction {
            hash: Hash32::ZERO,
            era: Era::Conway,
            body: TransactionBody {
                inputs: vec![],
                outputs: vec![],
                fee: Lovelace(0),
                ttl: None,
                certificates: vec![],
                withdrawals: BTreeMap::new(),
                auxiliary_data_hash: None,
                validity_interval_start: None,
                mint: BTreeMap::new(),
                script_data_hash: None,
                collateral: vec![],
                required_signers: vec![],
                network_id: None,
                collateral_return: None,
                total_collateral: None,
                reference_inputs: vec![],
                update: None,
                voting_procedures: BTreeMap::new(),
                proposal_procedures: vec![],
                treasury_value: None,
                donation: None,
                sub_transactions: vec![],
                starting_account_balance_intervals: Vec::new(),
                required_top_level_guards: Vec::new(),
                account_balance_intervals: vec![],
                direct_deposits: BTreeMap::new(),
                guards: Vec::new(),
            },
            witness_set: TransactionWitnessSet {
                vkey_witnesses: vec![],
                native_scripts: vec![],
                bootstrap_witnesses: vec![],
                plutus_v1_scripts: vec![],
                plutus_v2_scripts: vec![],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                redeemers,
                raw_redeemers_cbor: None,
                raw_plutus_data_cbor: None,
                original_script_data_hash: None,
            },
            is_valid: true,
            auxiliary_data: None,
            raw_cbor: None,
            raw_body_cbor: None,
            raw_witness_cbor: None,
        }
    }

    // -----------------------------------------------------------------------
    // REWARD — native-script exemption
    // -----------------------------------------------------------------------

    /// A native-script reward account withdrawal must NOT require a Reward
    /// redeemer.  The script hash is not in `script_versions`, so version == 0
    /// and the missing-redeemer check must be skipped.
    ///
    /// Haskell: `hasExactSetOfRedeemers` → `neededPlutusSet` filters out
    /// native-script withdrawals; `getScriptsNeeded` includes them in
    /// `scriptsNeeded` but the Plutus filter drops them.
    #[test]
    fn test_reward_native_script_no_redeemer_required() {
        use super::{check_script_redeemers, plutus_script_version_map};

        // Native script hash — NOT in the Plutus version map.
        let native_sh = Hash28::from_bytes([0x10; 28]);
        let reward_addr = script_reward_addr(&native_sh);

        let utxo = UtxoSet::new();
        let mut tx = make_bare_tx(vec![]);
        tx.body
            .withdrawals
            .insert(reward_addr, dugite_primitives::value::Lovelace(0));

        // script_versions is empty: native_sh has no entry → version 0.
        let sv = plutus_script_version_map(&tx, &utxo);
        assert!(sv.is_empty());

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(&tx, &utxo, &sv, 9, &mut errors);

        let reward_errors: Vec<_> = errors
            .iter()
            .filter(
                |e| matches!(e, ValidationError::MissingRedeemer { tag, .. } if tag == "Reward"),
            )
            .collect();
        assert!(
            reward_errors.is_empty(),
            "native-script reward account must NOT require Reward redeemer; got: {reward_errors:?}"
        );
    }

    /// A Plutus-script reward account withdrawal WITHOUT a Reward redeemer
    /// must still emit `MissingRedeemer{tag:"Reward",index:0}`.
    #[test]
    fn test_reward_plutus_script_missing_redeemer_errors() {
        use super::{check_script_redeemers, plutus_script_version_map};

        // Plutus V2 script — derive hash so it appears in script_versions.
        let plutus_script = vec![0x20u8, 0x21, 0x22];
        let plutus_sh = dugite_primitives::hash::blake2b_224_tagged(2, &plutus_script);
        let reward_addr = script_reward_addr(&plutus_sh);

        let utxo = UtxoSet::new();
        let mut tx = make_bare_tx(vec![]);
        tx.witness_set.plutus_v2_scripts = vec![plutus_script];
        tx.body
            .withdrawals
            .insert(reward_addr, dugite_primitives::value::Lovelace(0));

        let sv = plutus_script_version_map(&tx, &utxo);
        assert_eq!(sv.get(&plutus_sh).copied(), Some(2));

        // No Reward redeemer supplied.
        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(&tx, &utxo, &sv, 9, &mut errors);

        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::MissingRedeemer { tag, index: 0, .. } if tag == "Reward"
            )),
            "Plutus-script reward account without Reward redeemer must error; got: {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // CERT — native-script exemption
    // -----------------------------------------------------------------------

    /// A certificate with a native-script stake credential must NOT require a
    /// Cert redeemer.
    ///
    /// Haskell: `conwayCertsNeeded` includes script-credential certs in
    /// `scriptsNeeded`, but `hasExactSetOfRedeemers`'s `neededPlutusSet`
    /// filter drops entries resolved to `NativeScript _`.
    #[test]
    fn test_cert_native_script_no_redeemer_required() {
        use super::{check_script_redeemers, plutus_script_version_map};

        // Native script credential — NOT in script_versions.
        let native_sh = Hash28::from_bytes([0x30; 28]);

        let utxo = UtxoSet::new();
        let mut tx = make_bare_tx(vec![]);
        // StakeDeregistration with native-script credential.
        tx.body.certificates = vec![Certificate::StakeDeregistration(Credential::Script(
            native_sh,
        ))];

        // script_versions empty → native_sh version == 0.
        let sv = plutus_script_version_map(&tx, &utxo);

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(&tx, &utxo, &sv, 9, &mut errors);

        let cert_errors: Vec<_> = errors
            .iter()
            .filter(|e| matches!(e, ValidationError::MissingRedeemer { tag, .. } if tag == "Cert"))
            .collect();
        assert!(
            cert_errors.is_empty(),
            "native-script cert credential must NOT require Cert redeemer; got: {cert_errors:?}"
        );
    }

    /// A certificate with a Plutus-script credential WITHOUT a Cert redeemer
    /// must emit `MissingRedeemer{tag:"Cert",index:0}`.
    #[test]
    fn test_cert_plutus_script_missing_redeemer_errors() {
        use super::{check_script_redeemers, plutus_script_version_map};

        let plutus_script = vec![0x30u8, 0x31, 0x32];
        let plutus_sh = dugite_primitives::hash::blake2b_224_tagged(1, &plutus_script);

        let utxo = UtxoSet::new();
        let mut tx = make_bare_tx(vec![]);
        tx.witness_set.plutus_v1_scripts = vec![plutus_script];
        tx.body.certificates = vec![Certificate::StakeDeregistration(Credential::Script(
            plutus_sh,
        ))];

        let sv = plutus_script_version_map(&tx, &utxo);
        assert_eq!(sv.get(&plutus_sh).copied(), Some(1));

        // No Cert redeemer supplied.
        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(&tx, &utxo, &sv, 9, &mut errors);

        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::MissingRedeemer { tag, index: 0, .. } if tag == "Cert"
            )),
            "Plutus-script cert credential without Cert redeemer must error; got: {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // VOTE — native-script exemption
    // -----------------------------------------------------------------------

    /// A DRep voter with a native-script credential must NOT require a Vote
    /// redeemer.
    ///
    /// Haskell: `conwayVotesNeeded` includes script-credential voters, but
    /// `hasExactSetOfRedeemers`'s Plutus filter drops native-script entries.
    #[test]
    fn test_vote_native_script_no_redeemer_required() {
        use super::{check_script_redeemers, plutus_script_version_map};

        // Native script credential for a DRep voter — NOT in script_versions.
        let native_sh = Hash28::from_bytes([0x50; 28]);
        let drep_voter = Voter::DRep(Credential::Script(native_sh));
        let dummy_proc = VotingProcedure {
            vote: Vote::Yes,
            anchor: None,
        };
        let dummy_action = GovActionId {
            transaction_id: Hash32::ZERO,
            action_index: 0,
        };

        let utxo = UtxoSet::new();
        let mut tx = make_bare_tx(vec![]);
        tx.body
            .voting_procedures
            .entry(drep_voter)
            .or_default()
            .insert(dummy_action, dummy_proc);

        let sv = plutus_script_version_map(&tx, &utxo);

        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(&tx, &utxo, &sv, 9, &mut errors);

        let vote_errors: Vec<_> = errors
            .iter()
            .filter(|e| matches!(e, ValidationError::MissingRedeemer { tag, .. } if tag == "Vote"))
            .collect();
        assert!(
            vote_errors.is_empty(),
            "native-script DRep voter must NOT require Vote redeemer; got: {vote_errors:?}"
        );
    }

    /// A DRep voter with a Plutus-script credential WITHOUT a Vote redeemer
    /// must emit `MissingRedeemer{tag:"Vote",index:0}`.
    #[test]
    fn test_vote_plutus_script_missing_redeemer_errors() {
        use super::{check_script_redeemers, plutus_script_version_map};

        let plutus_script = vec![0x50u8, 0x51, 0x52];
        let plutus_sh = dugite_primitives::hash::blake2b_224_tagged(3, &plutus_script);
        let drep_voter = Voter::DRep(Credential::Script(plutus_sh));
        let dummy_proc = VotingProcedure {
            vote: Vote::No,
            anchor: None,
        };
        let dummy_action = GovActionId {
            transaction_id: Hash32::ZERO,
            action_index: 0,
        };

        let utxo = UtxoSet::new();
        let mut tx = make_bare_tx(vec![]);
        tx.witness_set.plutus_v3_scripts = vec![plutus_script];
        tx.body
            .voting_procedures
            .entry(drep_voter)
            .or_default()
            .insert(dummy_action, dummy_proc);

        let sv = plutus_script_version_map(&tx, &utxo);
        assert_eq!(sv.get(&plutus_sh).copied(), Some(3));

        // No Vote redeemer supplied.
        let mut errors: Vec<ValidationError> = Vec::new();
        check_script_redeemers(&tx, &utxo, &sv, 9, &mut errors);

        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::MissingRedeemer { tag, index: 0, .. } if tag == "Vote"
            )),
            "Plutus-script DRep voter without Vote redeemer must error; got: {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // check_extra_redeemers — native-script purposes must be ExtraRedeemers
    // -----------------------------------------------------------------------

    /// A Reward redeemer pointing at a native-script withdrawal must be flagged
    /// as `ExtraRedeemer`, because native-script purposes are NOT in
    /// `redeemersNeeded` (Haskell `hasExactSetOfRedeemers` exact-set check).
    #[test]
    fn test_extra_redeemer_native_script_reward_is_extra() {
        use super::{check_extra_redeemers, plutus_script_version_map};

        // Native script reward account — NOT in script_versions.
        let native_sh = Hash28::from_bytes([0x60; 28]);
        let reward_addr = script_reward_addr(&native_sh);

        let utxo = UtxoSet::new();
        let mut tx = make_bare_tx(vec![Redeemer {
            tag: RedeemerTag::Reward,
            index: 0,
            data: PlutusData::Integer(num_bigint::BigInt::from(0i128)),
            ex_units: ExUnits { mem: 1, steps: 1 },
        }]);
        tx.body
            .withdrawals
            .insert(reward_addr, dugite_primitives::value::Lovelace(0));

        // script_versions empty → native_sh version 0 → index 0 NOT a valid purpose.
        let sv = plutus_script_version_map(&tx, &utxo);

        let mut errors: Vec<ValidationError> = Vec::new();
        check_extra_redeemers(&tx, &utxo, &sv, 9, &mut errors);

        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::ExtraRedeemer { tag, index: 0 } if tag == "Reward"
            )),
            "Reward redeemer for native-script withdrawal must be ExtraRedeemer; got: {errors:?}"
        );
    }

    /// A Cert redeemer pointing at a native-script-credential certificate must
    /// be flagged as `ExtraRedeemer`.
    #[test]
    fn test_extra_redeemer_native_script_cert_is_extra() {
        use super::{check_extra_redeemers, plutus_script_version_map};

        let native_sh = Hash28::from_bytes([0x70; 28]);

        let utxo = UtxoSet::new();
        let mut tx = make_bare_tx(vec![Redeemer {
            tag: RedeemerTag::Cert,
            index: 0,
            data: PlutusData::Integer(num_bigint::BigInt::from(0i128)),
            ex_units: ExUnits { mem: 1, steps: 1 },
        }]);
        tx.body.certificates = vec![Certificate::StakeDeregistration(Credential::Script(
            native_sh,
        ))];

        let sv = plutus_script_version_map(&tx, &utxo);

        let mut errors: Vec<ValidationError> = Vec::new();
        check_extra_redeemers(&tx, &utxo, &sv, 9, &mut errors);

        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::ExtraRedeemer { tag, index: 0 } if tag == "Cert"
            )),
            "Cert redeemer for native-script credential cert must be ExtraRedeemer; got: {errors:?}"
        );
    }

    /// A Vote redeemer pointing at a native-script voter must be flagged as
    /// `ExtraRedeemer`.
    #[test]
    fn test_extra_redeemer_native_script_vote_is_extra() {
        use super::{check_extra_redeemers, plutus_script_version_map};

        let native_sh = Hash28::from_bytes([0x80; 28]);
        let drep_voter = Voter::DRep(Credential::Script(native_sh));
        let dummy_proc = VotingProcedure {
            vote: Vote::Abstain,
            anchor: None,
        };
        let dummy_action = GovActionId {
            transaction_id: Hash32::ZERO,
            action_index: 1,
        };

        let utxo = UtxoSet::new();
        let mut tx = make_bare_tx(vec![Redeemer {
            tag: RedeemerTag::Vote,
            index: 0,
            data: PlutusData::Integer(num_bigint::BigInt::from(0i128)),
            ex_units: ExUnits { mem: 1, steps: 1 },
        }]);
        tx.body
            .voting_procedures
            .entry(drep_voter)
            .or_default()
            .insert(dummy_action, dummy_proc);

        let sv = plutus_script_version_map(&tx, &utxo);

        let mut errors: Vec<ValidationError> = Vec::new();
        check_extra_redeemers(&tx, &utxo, &sv, 9, &mut errors);

        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::ExtraRedeemer { tag, index: 0 } if tag == "Vote"
            )),
            "Vote redeemer for native-script voter must be ExtraRedeemer; got: {errors:?}"
        );
    }

    /// A Spend redeemer pointing at a NATIVE-script-locked input must be flagged
    /// as `ExtraRedeemer` (Finding 2 from the adversarial review of #758).
    #[test]
    fn test_extra_redeemer_native_script_spend_is_extra() {
        use dugite_primitives::address::EnterpriseAddress;

        use super::{check_extra_redeemers, plutus_script_version_map};

        // Native-script-locked input — its hash is NOT in script_versions.
        let native_sh = Hash28::from_bytes([0x90; 28]);
        let inp = TransactionInput {
            transaction_id: Hash32::from_bytes([0x10; 32]),
            index: 0,
        };
        let mut utxo_set = UtxoSet::new();
        utxo_set.insert(
            inp.clone(),
            TransactionOutput {
                address: Address::Enterprise(EnterpriseAddress {
                    payment: Credential::Script(native_sh),
                    network: dugite_primitives::network::NetworkId::Mainnet,
                }),
                value: Value::lovelace(3_000_000),
                datum: OutputDatum::None,
                script_ref: None,
                is_legacy: false,
                raw_cbor: None,
            },
        );

        // Spend redeemer at index 0 — native-script-locked input, so this is extra.
        let tx = Transaction {
            hash: Hash32::ZERO,
            era: Era::Conway,
            body: TransactionBody {
                inputs: vec![inp],
                outputs: vec![],
                fee: Lovelace(0),
                ttl: None,
                certificates: vec![],
                withdrawals: BTreeMap::new(),
                auxiliary_data_hash: None,
                validity_interval_start: None,
                mint: BTreeMap::new(),
                script_data_hash: None,
                collateral: vec![],
                required_signers: vec![],
                network_id: None,
                collateral_return: None,
                total_collateral: None,
                reference_inputs: vec![],
                update: None,
                voting_procedures: BTreeMap::new(),
                proposal_procedures: vec![],
                treasury_value: None,
                donation: None,
                sub_transactions: vec![],
                starting_account_balance_intervals: Vec::new(),
                required_top_level_guards: Vec::new(),
                account_balance_intervals: vec![],
                direct_deposits: BTreeMap::new(),
                guards: Vec::new(),
            },
            witness_set: TransactionWitnessSet {
                vkey_witnesses: vec![],
                native_scripts: vec![],
                bootstrap_witnesses: vec![],
                plutus_v1_scripts: vec![],
                plutus_v2_scripts: vec![],
                plutus_v3_scripts: vec![],
                plutus_v4_scripts: Vec::new(),
                plutus_data: vec![],
                redeemers: vec![Redeemer {
                    tag: RedeemerTag::Spend,
                    index: 0,
                    data: PlutusData::Integer(num_bigint::BigInt::from(0i128)),
                    ex_units: ExUnits { mem: 1, steps: 1 },
                }],
                raw_redeemers_cbor: None,
                raw_plutus_data_cbor: None,
                original_script_data_hash: None,
            },
            is_valid: true,
            auxiliary_data: None,
            raw_cbor: None,
            raw_body_cbor: None,
            raw_witness_cbor: None,
        };

        // script_versions empty → native_sh version 0 → index 0 NOT a valid Spend purpose.
        let sv = plutus_script_version_map(&tx, &utxo_set);
        assert!(sv.is_empty());

        let mut errors: Vec<ValidationError> = Vec::new();
        check_extra_redeemers(&tx, &utxo_set, &sv, 9, &mut errors);

        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::ExtraRedeemer { tag, index: 0 } if tag == "Spend"
            )),
            "Spend redeemer for native-script-locked input must be ExtraRedeemer; got: {errors:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Pre-PV9 duplicate wire inputs: each index-addressed consumer must see the
    // sorted, deduplicated `Set TxIn` (cardano-ledger f649f975 `decodeSet`,
    // `Set.fromList` below PV9). `[S,S]` alone cannot pin a site that skips the
    // dedup but still lines up, so the cases below also place a key-locked input
    // BEFORE the script input.
    // -----------------------------------------------------------------------

    fn dup_script_hash() -> Hash28 {
        Hash28::from_bytes([0x5C; 28])
    }

    fn dup_script_output() -> TransactionOutput {
        TransactionOutput {
            address: Address::Enterprise(dugite_primitives::address::EnterpriseAddress {
                network: dugite_primitives::network::NetworkId::Mainnet,
                payment: Credential::Script(dup_script_hash()),
            }),
            value: Value::lovelace(5_000_000),
            datum: OutputDatum::None,
            script_ref: None,
            is_legacy: false,
            raw_cbor: None,
        }
    }

    fn spend_redeemer(index: u32) -> Redeemer {
        Redeemer {
            tag: RedeemerTag::Spend,
            index,
            data: PlutusData::Integer(0.into()),
            ex_units: ExUnits { mem: 1, steps: 1 },
        }
    }

    /// `K` (0x10, key/Byron-locked) sorts before `S` (0x38, script-locked).
    fn dup_fixture(
        wire: Vec<TransactionInput>,
        redeemers: Vec<Redeemer>,
    ) -> (Transaction, UtxoSet) {
        let mut utxo = UtxoSet::new();
        utxo.insert(input(0x10), ada_output(2_000_000));
        utxo.insert(input(0x38), dup_script_output());
        let mut tx = make_plutus_tx(300_000, vec![]);
        tx.body.inputs = wire;
        tx.witness_set.redeemers = redeemers;
        (tx, utxo)
    }

    fn plutus_versions() -> std::collections::HashMap<Hash28, u8> {
        std::collections::HashMap::from([(dup_script_hash(), 2u8)])
    }

    /// Wire `[K,K,S]`, Spend redeemer at index 1 = the script input's position
    /// in the SET `[K,S]`. Without the dedup `S` would sit at index 2.
    #[test]
    fn pre_pv9_duplicate_key_input_does_not_shift_the_spend_redeemer_index() {
        let (tx, utxo) = dup_fixture(
            vec![input(0x10), input(0x10), input(0x38)],
            vec![spend_redeemer(1)],
        );
        let mut errors = Vec::new();
        super::check_extra_redeemers(&tx, &utxo, &plutus_versions(), 9, &mut errors);
        super::check_script_redeemers(&tx, &utxo, &plutus_versions(), 9, &mut errors);
        assert!(errors.is_empty(), "got {errors:?}");
    }

    /// Wire `[S,S]` with redeemers at 0 AND 1: the set has one input, so the
    /// index-1 redeemer is extra (Haskell `ExtraRedeemers`).
    #[test]
    fn pre_pv9_duplicate_script_input_makes_the_second_spend_redeemer_extra() {
        let (tx, utxo) = dup_fixture(
            vec![input(0x38), input(0x38)],
            vec![spend_redeemer(0), spend_redeemer(1)],
        );
        let mut errors = Vec::new();
        super::check_extra_redeemers(&tx, &utxo, &plutus_versions(), 9, &mut errors);
        assert!(
            errors.iter().any(|e| matches!(
                e,
                ValidationError::ExtraRedeemer { tag, index: 1 } if tag == "Spend"
            )),
            "got {errors:?}"
        );
        assert!(
            !errors
                .iter()
                .any(|e| matches!(e, ValidationError::ExtraRedeemer { index: 0, .. })),
            "the index-0 redeemer is the real one; got {errors:?}"
        );
    }

    /// `redeemer_script_version_map` is keyed by (tag, index) over the SET: wire
    /// `[S,S]` yields exactly `{(Spend,0)}`. Its production callers read only
    /// `.values()`, so only the keys can pin the dedup.
    #[test]
    fn pre_pv9_redeemer_script_version_map_is_keyed_over_the_input_set() {
        let (tx, utxo) = dup_fixture(vec![input(0x38), input(0x38)], vec![spend_redeemer(0)]);
        let map = super::redeemer_script_version_map(&tx, &utxo, &plutus_versions());
        let keys: std::collections::BTreeSet<(u8, u32)> = map.keys().copied().collect();
        assert_eq!(keys, std::collections::BTreeSet::from([(0u8, 0u32)]));

        // And with a key input ahead of it: `[K,K,S]` puts S at set index 1.
        let (tx, utxo) = dup_fixture(
            vec![input(0x10), input(0x10), input(0x38)],
            vec![spend_redeemer(1)],
        );
        let map = super::redeemer_script_version_map(&tx, &utxo, &plutus_versions());
        let keys: std::collections::BTreeSet<(u8, u32)> = map.keys().copied().collect();
        assert_eq!(keys, std::collections::BTreeSet::from([(0u8, 1u32)]));
    }

    // -----------------------------------------------------------------------
    // Redeemer index space follows LEDGER order, not dugite container order.
    //
    // Reward = position in `Map AccountAddress Coin`: (network, credential with
    // Script < Key, hash). Vote = position in `Map Voter _`: Committee < DRep <
    // StakePool, Script < Key inside each. Mint = `Set PolicyID` byte order,
    // Spend = `Set TxIn`. cardano-ledger f649f9751074d2ab3de033fc3912f29c9862c1f5:
    // Address.hs:183-187, Credential.hs:98-101, Alonzo/UTxO.hs:385-392,
    // Conway/Governance/Procedures.hs:338-342, Conway/UTxO.hs:85-87.
    // -----------------------------------------------------------------------

    mod ledger_order {
        use std::collections::{BTreeMap, HashMap};

        use dugite_primitives::credentials::Credential;
        use dugite_primitives::hash::{Hash28, Hash32};
        use dugite_primitives::transaction::{
            ExUnits, GovActionId, PlutusData, Redeemer, RedeemerTag, Transaction, Vote, Voter,
            VotingProcedure,
        };
        use dugite_primitives::value::{AssetName, Lovelace};

        use super::{input, make_plutus_tx};
        use crate::utxo::UtxoSet;
        use crate::validation::collateral::{
            check_extra_redeemers, check_redeemer_indices, check_script_redeemers,
        };
        use crate::validation::ValidationError;

        fn rdm(tag: RedeemerTag, index: u32) -> Redeemer {
            Redeemer {
                tag,
                index,
                data: PlutusData::Integer(num_bigint::BigInt::from(0i128)),
                ex_units: ExUnits {
                    mem: 100,
                    steps: 100,
                },
            }
        }

        fn acct(header: u8, fill: u8) -> Vec<u8> {
            let mut v = vec![header];
            v.extend_from_slice(&[fill; 28]);
            v
        }

        fn h28(fill: u8) -> Hash28 {
            Hash28::from_bytes([fill; 28])
        }

        /// Every redeemer-index error the Phase 1 checks can raise for `tx`.
        fn redeemer_errors(
            tx: &Transaction,
            utxo: &UtxoSet,
            plutus: &[Hash28],
        ) -> Vec<ValidationError> {
            let versions: HashMap<Hash28, u8> = plutus.iter().map(|h| (*h, 3u8)).collect();
            let mut errors = Vec::new();
            check_redeemer_indices(tx, &mut errors);
            check_script_redeemers(tx, utxo, &versions, 9, &mut errors);
            check_extra_redeemers(tx, utxo, &versions, 9, &mut errors);
            errors
        }

        fn withdrawal_tx(accounts: &[Vec<u8>], redeemer_indices: &[u32]) -> Transaction {
            let mut tx = make_plutus_tx(200_000, vec![input(0xC0)]);
            tx.body.withdrawals = accounts
                .iter()
                .map(|a| (a.clone(), Lovelace(0)))
                .collect::<BTreeMap<_, _>>();
            tx.witness_set.redeemers = redeemer_indices
                .iter()
                .map(|i| rdm(RedeemerTag::Reward, *i))
                .collect();
            tx
        }

        /// One key account (byte order: first) and one Plutus script account
        /// (byte order: second). Ledger order is script first.
        #[test]
        fn reward_script_account_is_index_zero_not_one() {
            let key = acct(0xe0, 0x11);
            let script = acct(0xf0, 0x99);
            let plutus = [h28(0x99)];
            let utxo = UtxoSet::new();

            let ok = withdrawal_tx(&[key.clone(), script.clone()], &[0]);
            {
                let e = redeemer_errors(&ok, &utxo, &plutus);
                assert!(e.is_empty(), "{e:?}");
            }

            let byte_order = withdrawal_tx(&[key, script], &[1]);
            let errors = redeemer_errors(&byte_order, &utxo, &plutus);
            assert!(errors.iter().any(|e| matches!(
                e,
                ValidationError::MissingRedeemer { tag, index: 0, .. } if tag == "Reward"
            )));
            assert!(errors.iter().any(|e| matches!(
                e,
                ValidationError::ExtraRedeemer { tag, index: 1 } if tag == "Reward"
            )));
        }

        /// Five accounts: in byte order the scripts are always last (3 and 4);
        /// in ledger order they lead (0 and 1).
        #[test]
        fn reward_many_accounts_script_accounts_lead() {
            let accounts = [
                acct(0xe0, 0x01),
                acct(0xe0, 0x02),
                acct(0xe0, 0x03),
                acct(0xf0, 0x40),
                acct(0xf0, 0x30),
            ];
            let plutus = [h28(0x30), h28(0x40)];
            let utxo = UtxoSet::new();
            // Ledger: [script 0x30, script 0x40, key 1, key 2, key 3].
            let ok = withdrawal_tx(&accounts, &[0, 1]);
            {
                let e = redeemer_errors(&ok, &utxo, &plutus);
                assert!(e.is_empty(), "{e:?}");
            }
            let byte_order = withdrawal_tx(&accounts, &[3, 4]);
            assert!(!redeemer_errors(&byte_order, &utxo, &plutus).is_empty());
            // With only 0x40 Plutus, its ledger index is 1 (after script 0x30).
            let only_40 = [h28(0x40)];
            let ok = withdrawal_tx(&accounts, &[1]);
            {
                let e = redeemer_errors(&ok, &utxo, &only_40);
                assert!(e.is_empty(), "{e:?}");
            }
            let wrong = withdrawal_tx(&accounts, &[0]);
            assert!(!redeemer_errors(&wrong, &utxo, &only_40).is_empty());
        }

        /// Network id is the FIRST component of `AccountAddress`. A mainnet key
        /// account sorts AFTER a testnet script account, and a testnet key
        /// account sorts BEFORE a mainnet script account.
        #[test]
        fn reward_network_id_precedes_credential_type() {
            let utxo = UtxoSet::new();
            // testnet script (0xf0) < mainnet key (0xe1): script first.
            let a = [acct(0xe1, 0x11), acct(0xf0, 0x99)];
            let ok = withdrawal_tx(&a, &[0]);
            {
                let e = redeemer_errors(&ok, &utxo, &[h28(0x99)]);
                assert!(e.is_empty(), "{e:?}");
            }
            // testnet key (0xe0) < mainnet script (0xf1): key first, so the
            // script is index 1 (this one coincides with byte order).
            let b = [acct(0xe0, 0x11), acct(0xf1, 0x99)];
            let ok = withdrawal_tx(&b, &[1]);
            {
                let e = redeemer_errors(&ok, &utxo, &[h28(0x99)]);
                assert!(e.is_empty(), "{e:?}");
            }
            let wrong = withdrawal_tx(&b, &[0]);
            assert!(!redeemer_errors(&wrong, &utxo, &[h28(0x99)]).is_empty());
        }

        fn voter_tx(voters: &[Voter], redeemer_indices: &[u32]) -> Transaction {
            let mut tx = make_plutus_tx(200_000, vec![input(0xC0)]);
            let proc = VotingProcedure {
                vote: Vote::Yes,
                anchor: None,
            };
            let action = GovActionId {
                transaction_id: Hash32::ZERO,
                action_index: 0,
            };
            let mut vp: BTreeMap<Voter, BTreeMap<GovActionId, VotingProcedure>> = BTreeMap::new();
            for v in voters {
                vp.entry(v.clone())
                    .or_default()
                    .insert(action.clone(), proc.clone());
            }
            tx.body.voting_procedures = vp;
            tx.witness_set.redeemers = redeemer_indices
                .iter()
                .map(|i| rdm(RedeemerTag::Vote, *i))
                .collect();
            tx
        }

        fn key(b: u8) -> Credential {
            Credential::VerificationKey(h28(b))
        }
        fn script(b: u8) -> Credential {
            Credential::Script(h28(b))
        }

        /// The preprod shape: DRep key `0c`, DRep scripts `ae` and `d1`.
        /// Ledger order: `ae`, `d1`, `0c`. Derived order: `0c`, `ae`, `d1`.
        #[test]
        fn vote_drep_scripts_precede_drep_key() {
            let voters = [
                Voter::DRep(key(0x0c)),
                Voter::DRep(script(0xae)),
                Voter::DRep(script(0xd1)),
            ];
            let utxo = UtxoSet::new();
            // Only `d1` is Plutus: ledger index 1.
            let plutus = [h28(0xd1)];
            {
                let e = redeemer_errors(&voter_tx(&voters, &[1]), &utxo, &plutus);
                assert!(e.is_empty(), "{e:?}");
            }
            // The derived-order index (2) is wrong.
            let errors = redeemer_errors(&voter_tx(&voters, &[2]), &utxo, &plutus);
            assert!(errors.iter().any(|e| matches!(
                e,
                ValidationError::MissingRedeemer { tag, index: 1, .. } if tag == "Vote"
            )));
            assert!(errors.iter().any(|e| matches!(
                e,
                ValidationError::ExtraRedeemer { tag, index: 2 } if tag == "Vote"
            )));
        }

        /// Committee, DRep and SPO voters mixing key and script credentials.
        #[test]
        fn vote_committee_drep_spo_mixed_credentials() {
            let voters = [
                Voter::StakePool(Hash32::from_bytes([0x07; 32])),
                Voter::DRep(key(0x01)),
                Voter::DRep(script(0x02)),
                Voter::ConstitutionalCommittee(key(0x03)),
                Voter::ConstitutionalCommittee(script(0x04)),
                Voter::DRep(script(0x05)),
            ];
            // Ledger order:
            //  0 CC script 04 | 1 CC key 03 | 2 DRep script 02 | 3 DRep script 05
            //  4 DRep key 01  | 5 SPO
            // Derived order would be 0 CC key | 1 CC script | 2 DRep key |
            // 3 DRep script 02 | 4 DRep script 05 | 5 SPO.
            let plutus = [h28(0x02), h28(0x04), h28(0x05)];
            let utxo = UtxoSet::new();
            {
                let e = redeemer_errors(&voter_tx(&voters, &[0, 2, 3]), &utxo, &plutus);
                assert!(e.is_empty(), "{e:?}");
            }
            let derived = redeemer_errors(&voter_tx(&voters, &[1, 3, 4]), &utxo, &plutus);
            assert!(
                !derived.is_empty(),
                "derived-order indices must be rejected"
            );
        }

        /// Mint indexes `Set PolicyID` in byte order of the policy hash.
        #[test]
        fn mint_index_is_sorted_policy_position() {
            let mut tx = make_plutus_tx(200_000, vec![input(0xC0)]);
            let plutus_script = vec![0x01u8, 0x02, 0x03];
            let plutus_policy = dugite_primitives::hash::blake2b_224_tagged(2, &plutus_script);
            tx.witness_set.plutus_v2_scripts = vec![plutus_script];
            let mut policies = vec![h28(0x00), h28(0xff), plutus_policy];
            for p in &policies {
                tx.body
                    .mint
                    .insert(*p, BTreeMap::from([(AssetName(b"t".to_vec()), 1i64)]));
            }
            policies.sort();
            let expected = policies.iter().position(|p| *p == plutus_policy).unwrap() as u32;
            let utxo = UtxoSet::new();
            let versions: HashMap<Hash28, u8> = HashMap::from([(plutus_policy, 2u8)]);

            tx.witness_set.redeemers = vec![rdm(RedeemerTag::Mint, expected)];
            let mut errors = Vec::new();
            check_script_redeemers(&tx, &utxo, &versions, 9, &mut errors);
            check_extra_redeemers(&tx, &utxo, &versions, 9, &mut errors);
            assert!(errors.is_empty(), "{errors:?}");

            tx.witness_set.redeemers = vec![rdm(RedeemerTag::Mint, (expected + 1) % 3)];
            let mut errors = Vec::new();
            check_script_redeemers(&tx, &utxo, &versions, 9, &mut errors);
            assert!(!errors.is_empty());
        }

        /// Spend indexes `Set TxIn` sorted by (TxId, TxIx), not wire order.
        #[test]
        fn spend_index_is_sorted_txin_position() {
            use dugite_primitives::address::{Address, EnterpriseAddress};
            use dugite_primitives::network::NetworkId;
            use dugite_primitives::transaction::{OutputDatum, TransactionOutput};
            use dugite_primitives::value::Value;

            let script_hash = h28(0x77);
            let mut utxo = UtxoSet::new();
            let script_in = input(0xF9); // sorts after 0x10
            let key_in = input(0x10);
            utxo.insert(
                script_in.clone(),
                TransactionOutput {
                    address: Address::Enterprise(EnterpriseAddress {
                        network: NetworkId::Mainnet,
                        payment: Credential::Script(script_hash),
                    }),
                    value: Value::lovelace(5_000_000),
                    datum: OutputDatum::None,
                    script_ref: None,
                    is_legacy: false,
                    raw_cbor: None,
                },
            );
            let mut tx = make_plutus_tx(200_000, vec![input(0xC0)]);
            // Wire order puts the script input FIRST; sorted order puts it second.
            tx.body.inputs = vec![script_in, key_in];
            tx.witness_set.redeemers = vec![rdm(RedeemerTag::Spend, 1)];
            {
                let e = redeemer_errors(&tx, &utxo, &[script_hash]);
                assert!(e.is_empty(), "{e:?}");
            }
            tx.witness_set.redeemers = vec![rdm(RedeemerTag::Spend, 0)];
            assert!(!redeemer_errors(&tx, &utxo, &[script_hash]).is_empty());
        }

        /// `redeemer_script_version_map` is keyed by (tag, index) and feeds the
        /// PV11 V3 checks; its Reward and Vote keys are ledger positions too.
        #[test]
        fn version_map_keys_reward_and_vote_in_ledger_order() {
            use crate::validation::collateral::redeemer_script_version_map;

            let utxo = UtxoSet::new();
            let versions: HashMap<Hash28, u8> = HashMap::from([(h28(0x99), 2u8), (h28(0xd1), 3u8)]);

            let tx = withdrawal_tx(&[acct(0xe0, 0x11), acct(0xf0, 0x99)], &[0]);
            let map = redeemer_script_version_map(&tx, &utxo, &versions);
            assert_eq!(map.get(&(3u8, 0u32)), Some(&2u8));
            assert!(!map.contains_key(&(3u8, 1u32)));

            let voters = [
                Voter::DRep(key(0x0c)),
                Voter::DRep(script(0xae)),
                Voter::DRep(script(0xd1)),
            ];
            let tx = voter_tx(&voters, &[1]);
            let map = redeemer_script_version_map(&tx, &utxo, &versions);
            assert_eq!(map.get(&(4u8, 1u32)), Some(&3u8));
            assert!(!map.contains_key(&(4u8, 2u32)));
        }
    }
    // -----------------------------------------------------------------------
    // Before PV9 a repeated script certificate answers to the redeemer index of
    // its FIRST occurrence (cardano-ledger f649f975 `getAlonzoScriptsNeeded` /
    // `addUniqueTxCertPurpose`); Conway (PV9+) is plain list position
    // (`getConwayScriptsNeeded`, `zipAsIxItem`). The whole-certificate equality
    // is the dedup key, so certificates that differ in ANY field stay separate.
    // -----------------------------------------------------------------------
    mod pre_pv9_cert_index {
        use super::*;
        use crate::validation::collateral::{
            cert_redeemer_indices, check_extra_redeemers, check_script_redeemers,
            plutus_script_version_map,
        };

        fn plutus_cert_script() -> (Vec<u8>, Hash28) {
            let script = vec![0x30u8, 0x31, 0x32];
            let sh = dugite_primitives::hash::blake2b_224_tagged(1, &script);
            (script, sh)
        }

        fn delegate(sh: Hash28, pool: u8) -> Certificate {
            Certificate::StakeDelegation {
                credential: Credential::Script(sh),
                pool_hash: Hash28::from_bytes([pool; 28]),
            }
        }

        fn key_delegate(key: u8, pool: u8) -> Certificate {
            Certificate::StakeDelegation {
                credential: Credential::VerificationKey(Hash28::from_bytes([key; 28])),
                pool_hash: Hash28::from_bytes([pool; 28]),
            }
        }

        fn cert_redeemer(index: u32) -> Redeemer {
            Redeemer {
                tag: RedeemerTag::Cert,
                index,
                data: PlutusData::Integer(0.into()),
                ex_units: ExUnits { mem: 1, steps: 1 },
            }
        }

        /// `(missing Cert indices, extra Cert indices)` at `pv`.
        fn cert_verdict(
            certs: Vec<Certificate>,
            redeemers: &[u32],
            pv: u64,
        ) -> (Vec<u32>, Vec<u32>) {
            let (script, _) = plutus_cert_script();
            let utxo = UtxoSet::new();
            let mut tx = make_bare_tx(redeemers.iter().map(|i| cert_redeemer(*i)).collect());
            tx.witness_set.plutus_v1_scripts = vec![script];
            tx.body.certificates = certs;
            let sv = plutus_script_version_map(&tx, &utxo);
            let mut errors: Vec<ValidationError> = Vec::new();
            check_script_redeemers(&tx, &utxo, &sv, pv, &mut errors);
            check_extra_redeemers(&tx, &utxo, &sv, pv, &mut errors);
            let mut missing = Vec::new();
            let mut extra = Vec::new();
            for e in &errors {
                match e {
                    ValidationError::MissingRedeemer { tag, index, .. } if tag == "Cert" => {
                        missing.push(*index)
                    }
                    ValidationError::ExtraRedeemer { tag, index } if tag == "Cert" => {
                        extra.push(*index)
                    }
                    _ => {}
                }
            }
            (missing, extra)
        }

        /// The issue's own example from the Haskell source:
        /// `[c0, c1, c2, c3, c4, c5]` with `c1 == c4` gives purposes at
        /// `0, 1, 2, 1, 5` (c3 is not script-witnessed).
        #[test]
        fn index_table_matches_the_haskell_source_example() {
            let c = |p: u8| delegate(Hash28::from_bytes([0xA0; 28]), p);
            let certs = vec![c(0), c(1), c(2), key_delegate(0x03, 3), c(1), c(5)];
            assert_eq!(
                cert_redeemer_indices(&certs, 8),
                vec![0, 1, 2, 3, 1, 5],
                "the counter keeps advancing; only the repeat takes the first index"
            );
            assert_eq!(cert_redeemer_indices(&certs, 9), vec![0, 1, 2, 3, 4, 5]);
        }

        #[test]
        fn first_pv_with_positional_indices_is_nine() {
            let (_, sh) = plutus_cert_script();
            let certs = vec![delegate(sh, 1), delegate(sh, 1)];
            for pv in [5, 6, 7, 8] {
                assert_eq!(cert_redeemer_indices(&certs, pv), vec![0, 0], "pv {pv}");
            }
            for pv in [9, 10, 11] {
                assert_eq!(cert_redeemer_indices(&certs, pv), vec![0, 1], "pv {pv}");
            }
        }

        /// Alonzo (PV5, PV6) and Babbage (PV7, PV8): Cert#0 alone is exact.
        #[test]
        fn duplicate_cert_needs_only_the_first_index_before_pv9() {
            let (_, sh) = plutus_cert_script();
            for pv in [5, 6, 7, 8] {
                let (missing, extra) =
                    cert_verdict(vec![delegate(sh, 1), delegate(sh, 1)], &[0], pv);
                assert!(
                    missing.is_empty() && extra.is_empty(),
                    "pv {pv}: {missing:?} {extra:?}"
                );
            }
        }

        /// The false-accept direction: a redeemer at the repeat's position is extra.
        #[test]
        fn duplicate_cert_redeemer_at_the_repeat_is_extra_before_pv9() {
            let (_, sh) = plutus_cert_script();
            for pv in [5, 6, 7, 8] {
                let (missing, extra) =
                    cert_verdict(vec![delegate(sh, 1), delegate(sh, 1)], &[0, 1], pv);
                assert!(missing.is_empty(), "pv {pv}: {missing:?}");
                assert_eq!(extra, vec![1], "pv {pv}");

                let (missing, extra) =
                    cert_verdict(vec![delegate(sh, 1), delegate(sh, 1)], &[1], pv);
                assert_eq!(missing, vec![0, 0], "pv {pv}");
                assert_eq!(extra, vec![1], "pv {pv}");
            }
        }

        /// A missing redeemer for a repeat is reported at the first index, once
        /// per occurrence, as `MissingRedeemers` carries both list entries.
        #[test]
        fn duplicate_cert_without_redeemer_is_missing_per_occurrence_at_the_first_index() {
            let (_, sh) = plutus_cert_script();
            let (missing, extra) = cert_verdict(vec![delegate(sh, 1), delegate(sh, 1)], &[], 8);
            assert_eq!(missing, vec![0, 0]);
            assert!(extra.is_empty());
        }

        /// Conway: unchanged, one redeemer per position.
        #[test]
        fn duplicate_cert_is_positional_from_pv9() {
            let (_, sh) = plutus_cert_script();
            for pv in [9, 10, 11] {
                let (missing, extra) =
                    cert_verdict(vec![delegate(sh, 1), delegate(sh, 1)], &[0], pv);
                assert_eq!(missing, vec![1], "pv {pv}");
                assert!(extra.is_empty(), "pv {pv}");

                let (missing, extra) =
                    cert_verdict(vec![delegate(sh, 1), delegate(sh, 1)], &[0, 1], pv);
                assert!(missing.is_empty() && extra.is_empty(), "pv {pv}");
            }
        }

        /// Non-duplicates are untouched at every PV: certificates that differ in
        /// the pool are distinct, so each needs its own redeemer.
        #[test]
        fn distinct_certs_are_positional_at_every_pv() {
            let (_, sh) = plutus_cert_script();
            for pv in [5, 6, 7, 8, 9, 10] {
                let certs = || vec![delegate(sh, 1), delegate(sh, 2)];
                let (missing, extra) = cert_verdict(certs(), &[0, 1], pv);
                assert!(missing.is_empty() && extra.is_empty(), "pv {pv}");
                let (missing, extra) = cert_verdict(certs(), &[0], pv);
                assert_eq!(missing, vec![1], "pv {pv}");
                assert!(extra.is_empty(), "pv {pv}");
            }
        }

        /// A repeat that is NOT the immediately following certificate still
        /// takes the first index, and certificates in between keep their own.
        #[test]
        fn non_adjacent_repeat_takes_the_first_index_before_pv9() {
            let (_, sh) = plutus_cert_script();
            let certs = vec![delegate(sh, 1), delegate(sh, 2), delegate(sh, 1)];
            let (missing, extra) = cert_verdict(certs.clone(), &[0, 1], 8);
            assert!(
                missing.is_empty() && extra.is_empty(),
                "{missing:?} {extra:?}"
            );
            let (missing, extra) = cert_verdict(certs, &[0, 1, 2], 8);
            assert!(missing.is_empty());
            assert_eq!(extra, vec![2]);
        }
    }
}
