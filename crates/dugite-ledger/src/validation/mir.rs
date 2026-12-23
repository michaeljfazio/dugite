//! MIR (Move Instantaneous Rewards) validation rules.
//!
//! Reference: `eras/shelley/impl/src/Cardano/Ledger/Shelley/Rules/Deleg.hs`.
//!
//! MIR certificates exist only in Shelley–Babbage (`AtMostEra "Babbage"`).
//! Conway has removed `MIRCert` entirely — at PV >= 9 every MIR predicate is
//! a no-op (`Ok(())`).  Several sub-rules are further gated by Alonzo's
//! `hardforkAlonzoAllowMIRTransfer = pvMajor pv > 4` switch:
//!
//! | Predicate                            | Era gate                         |
//! |--------------------------------------|----------------------------------|
//! | `MIRCertificateTooLateInEpoch`       | All MIR eras (Shelley–Babbage)   |
//! | `InsufficientForInstantaneousRewards`| All MIR eras                     |
//! | `MIRTransferNotCurrentlyAllowed`     | Shelley–Mary only (PV ≤ 4)       |
//! | `MIRNegativesNotCurrentlyAllowed`    | Shelley–Mary only (PV ≤ 4)       |
//! | `MIRProducesNegativeUpdate`          | Alonzo–Babbage only (PV >= 5)    |
//! | `InsufficientForTransferDELEG`       | Alonzo–Babbage only (PV >= 5)    |
//! | `MIRNegativeTransfer`                | Alonzo–Babbage only (PV >= 5)    |
//!
//! The rules on amounts (`InsufficientForInstantaneousRewards`,
//! `InsufficientForTransferDELEG`, `MIRProducesNegativeUpdate`) are judged by [`MirPots`], the
//! pots and `dsIRewards` as the certificates before this one left them.

use std::collections::HashMap;

use dugite_primitives::hash::Hash32;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::transaction::{Certificate, MIRSource, MIRTarget, Transaction};
use dugite_primitives::value::Lovelace;

use super::{ValidationContext, ValidationError};

/// One pot of [`MirPots`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct MirPot {
    /// The pot plus this epoch's transfers: `casReserves <> deltaReserves`, `casTreasury <>
    /// deltaTreasury`.
    balance: i128,
    /// `iRReserves` or `iRTreasury`: what this epoch's certificates pay out of the pot.
    rewards: HashMap<Hash32, i128>,
}

/// The pots and `dsIRewards`, which the MIR certificates of an epoch change one after another.
/// The pots themselves move only at the end of the epoch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MirPots {
    reserves: MirPot,
    treasury: MirPot,
}

impl MirPots {
    /// The pots of an epoch without a MIR certificate so far.
    pub fn new(treasury: Lovelace, reserves: Lovelace) -> Self {
        let pot = |balance: Lovelace| MirPot {
            balance: balance.0.into(),
            rewards: HashMap::new(),
        };
        MirPots {
            reserves: pot(reserves),
            treasury: pot(treasury),
        }
    }

    /// The state `ls` is in. The ledger counts a transfer once, in the direction it goes:
    /// `deltaReserves` is what comes from the treasury less what goes to it.
    pub(crate) fn of(ls: &crate::state::LedgerState) -> Self {
        let mut pots = Self::new(ls.epochs.treasury, ls.epochs.reserves);
        let to_treasury = ls.certs.pending_mir_delta_reserves - ls.certs.pending_mir_delta_treasury;
        pots.reserves.balance -= to_treasury;
        pots.treasury.balance += to_treasury;
        pots.reserves.rewards = ls.certs.pending_mir_reserves.clone();
        pots.treasury.rewards = ls.certs.pending_mir_treasury.clone();
        pots
    }

    /// The MIR branch of DELEG at protocol version `pv` (`Shelley/Rules/Deleg.hs` L374-426),
    /// without the rules that need no amounts: the new state, and why the certificate is refused.
    /// Haskell's `?!` records a failure and goes on, so the state changes in either case.
    pub(crate) fn apply(
        &mut self,
        source: &MIRSource,
        target: &MIRTarget,
        pv: u64,
    ) -> Vec<ValidationError> {
        let (pot, opposite) = match source {
            MIRSource::Reserves => (&mut self.reserves, &mut self.treasury),
            MIRSource::Treasury => (&mut self.treasury, &mut self.reserves),
        };
        let lovelace = |amount: i128| u64::try_from(amount.max(0)).unwrap_or(u64::MAX);
        let mut errors = Vec::new();
        match target {
            MIRTarget::StakeCredentials(amounts) => {
                for (credential, amount) in amounts {
                    let reward = pot.rewards.entry(credential.to_typed_hash32()).or_insert(0);
                    // `Map.unionWith (<>)` from Alonzo on, before it the left-biased `Map.union`.
                    let earlier = if allows_transfers(pv) { *reward } else { 0 };
                    *reward = earlier + i128::from(*amount);
                }
                if allows_transfers(pv) {
                    let negative = pot.rewards.iter().filter(|(_, reward)| **reward < 0);
                    let mut credentials: Vec<String> = negative.map(|(k, _)| k.to_hex()).collect();
                    if !credentials.is_empty() {
                        credentials.sort();
                        errors.push(ValidationError::MIRProducesNegativeUpdate { credentials });
                    }
                }
                // `updateReservesAndTreasury`: everything the epoch pays so far, against the pot.
                let required: i128 = pot.rewards.values().sum();
                if required > pot.balance {
                    errors.push(ValidationError::InsufficientForInstantaneousRewards {
                        pot: source.clone(),
                        required: lovelace(required),
                        available: lovelace(pot.balance),
                    });
                }
            }
            MIRTarget::OtherAccountingPot(coin) if allows_transfers(pv) => {
                // `availableAfterMIR` (`LedgerState/NewEpochState.hs` L37-41).
                let available = pot.balance - pot.rewards.values().sum::<i128>();
                let requested = i128::from(*coin);
                if requested > available {
                    errors.push(ValidationError::InsufficientForTransferDELEG {
                        pot: source.clone(),
                        requested: *coin,
                        available: lovelace(available),
                    });
                }
                pot.balance -= requested;
                opposite.balance += requested;
            }
            // `MIRTransferNotCurrentlyAllowed`: the state stays as it is.
            MIRTarget::OtherAccountingPot(_) => {}
        }
        errors
    }
}

/// `hardforkAlonzoAllowMIRTransfer`.
fn allows_transfers(pv: u64) -> bool {
    pv > 4
}

/// Every failure of the MIR certificates among `certs`, each judged in the state the ones before
/// it left.
///
/// `params` and `current_slot` are passed in directly (matching the rest of the validation
/// surface); the epochs and the pots come from the context, and a rule whose part of it is
/// missing refuses nothing. Conway and later have no MIR.
pub(crate) fn validate_mir_certs(
    certs: &[Certificate],
    params: &ProtocolParameters,
    current_slot: u64,
    ctx: &ValidationContext,
) -> Vec<ValidationError> {
    let pv = params.protocol_version_major;
    let mut errors = Vec::new();
    if pv >= 9 {
        return errors;
    }
    let mut pots: Option<MirPots> = None;
    for cert in certs {
        let Certificate::MoveInstantaneousRewards { source, target } = cert else {
            continue;
        };
        check_slot_not_too_late(params, current_slot, ctx, &mut errors);
        match target {
            // `MIRNegativeTransfer` cannot happen: the amount of a transfer is unsigned here.
            MIRTarget::OtherAccountingPot(_) if !allows_transfers(pv) => {
                errors.push(ValidationError::MIRTransferNotCurrentlyAllowed);
            }
            MIRTarget::StakeCredentials(amounts)
                if !allows_transfers(pv) && amounts.iter().any(|(_, amount)| *amount < 0) =>
            {
                errors.push(ValidationError::MIRNegativesNotCurrentlyAllowed);
            }
            _ => {}
        }
        if pots.is_none() {
            pots = ctx.mir_pots.as_deref().cloned();
        }
        if let Some(pots) = &mut pots {
            super::checks_run::mir_pots();
            errors.extend(pots.apply(source, target, pv));
        }
    }
    errors
}

// ---------------------------------------------------------------------------
// `MIRCertificateTooLateInEpoch` — all MIR eras
// ---------------------------------------------------------------------------

/// Reject MIR certs submitted within `stabilityWindow` slots of the next
/// epoch boundary.
///
/// Reference: Haskell `checkSlotNotTooLate` in
/// `eras/shelley/impl/src/Cardano/Ledger/Shelley/Rules/Deleg.hs`:
/// ```text
/// tooLate = firstSlotOfNextEpoch - stabilityWindow
/// stabilityWindow = ceil(3 * k / f)
/// reject when currentSlot >= tooLate
/// ```
///
/// It has no protocol version gate and runs before the version-gated branches
/// (`Deleg.hs` L374-375).
///
/// Skipped when the context says nothing about the chain's epochs
/// ([`epoch_and_last_windows`]).
pub(crate) fn check_slot_not_too_late(
    params: &ProtocolParameters,
    current_slot: u64,
    ctx: &ValidationContext,
    errors: &mut Vec<ValidationError>,
) {
    let Some((_, too_late)) = epoch_and_last_windows(params, current_slot, ctx, 1) else {
        return;
    };
    super::checks_run::mir_deadline();
    if current_slot >= too_late {
        errors.push(ValidationError::MIRCertificateTooLateInEpoch {
            current_slot,
            deadline: too_late,
        });
    }
}

// ---------------------------------------------------------------------------
// `validateMIRInsufficientGenesisSigs` — whole-transaction, UTXOW-level (#804)
// ---------------------------------------------------------------------------

/// Whole-transaction check: if `tx` carries at least one
/// `MoveInstantaneousRewards` certificate, at least
/// [`ValidationContext::update_quorum`] of the CURRENT genesis-delegate
/// (hot/delegate) keys — [`ValidationContext::genesis_delegate_keys`] —
/// must appear among the transaction's VKey witnesses.
///
/// Unlike every other predicate in this module, this is NOT a per-certificate
/// check folded into [`validate_mir_certs`] — it is a property of the whole
/// transaction (a single set of witnesses is checked against ALL MIR certs
/// in the tx collectively), matching Haskell's `validateMIRInsufficientGenesisSigs`
/// living in the UTXOW rule rather than DELEG.
///
/// Returns `Ok(())` (no-op) when:
/// - the protocol version is Conway+ (`>= 9`) — MIR certs are structurally
///   impossible there (`isInstantaneousRewards` is `AtMostEra "Babbage"` in
///   Haskell; `babbageUtxowMirTransition` is not in Conway's `transitionRules`
///   at all);
/// - `tx` has no `MoveInstantaneousRewards` certificate;
/// - [`ValidationContext::genesis_delegate_keys`] or
///   [`ValidationContext::update_quorum`] is `None` (lenient default —
///   callers without genesis-delegate plumbing cannot evaluate the quorum).
///
/// Reference: Haskell `validateMIRInsufficientGenesisSigs` in
/// `eras/shelley/impl/src/Cardano/Ledger/Shelley/Rules/Utxow.hs`:
/// ```text
/// genDelegates = Set.fromList $ asWitness . genDelegKeyHash <$> Map.elems genMapping
/// genSig = Set.intersection genDelegates witsKeyHashes
/// -- witsKeyHashes = keyHashWitnessesTxWits: vkey AND bootstrap witness hashes
/// failureUnless (not (null mirCerts) ==> Set.size genSig >= fromIntegral quorum)
/// ```
pub fn check_mir_genesis_quorum(
    tx: &Transaction,
    params: &ProtocolParameters,
    ctx: &ValidationContext,
    errors: &mut Vec<ValidationError>,
) {
    if params.protocol_version_major >= 9 {
        return;
    }
    let has_mir_cert = tx
        .body
        .certificates
        .iter()
        .any(|c| matches!(c, Certificate::MoveInstantaneousRewards { .. }));
    if !has_mir_cert {
        return;
    }
    let (Some(genesis_delegate_keys), Some(quorum)) =
        (ctx.genesis_delegate_keys.as_ref(), ctx.update_quorum)
    else {
        return;
    };

    super::checks_run::mir_quorum();

    // `witsKeyHashes = keyHashWitnessesTxWits` (Shelley `Rules/Utxow.hs` L306;
    // cardano-ledger-core `Core.hs` L552-554): the vkey witness hashes UNION the
    // bootstrap witness key hashes, the same set the missing-witness check uses
    // (issue #1272). Only well-formed vkeys are hashed, as there.
    let vkey_witness_hashes = super::phase1::provided_witness_key_hashes(tx);

    let signers: Vec<dugite_primitives::hash::Hash28> = genesis_delegate_keys
        .intersection(&vkey_witness_hashes)
        .copied()
        .collect();

    if (signers.len() as u64) < quorum {
        let mut signer_hexes: Vec<String> = signers.iter().map(|h| h.to_hex()).collect();
        signer_hexes.sort(); // deterministic for diagnostic stability
        errors.push(ValidationError::MIRInsufficientGenesisSigs {
            present: signers.len(),
            required: quorum,
            signers: signer_hexes,
        });
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// The epoch of `slot`, and the start of that epoch's last `windows` stability windows.
///
/// From the ledger's own epochs ([`ValidationContext::clock`]). A context without them can give
/// an epoch length and `k` instead, for a chain whose epochs all have that length; with neither
/// the answer is `None`.
pub(crate) fn epoch_and_last_windows(
    params: &ProtocolParameters,
    slot: u64,
    ctx: &ValidationContext,
    windows: u64,
) -> Option<(u64, u64)> {
    if let Some(clock) = &ctx.clock {
        let slot = dugite_primitives::time::SlotNo(slot);
        return Some(clock.epoch_and_last_windows(slot, windows));
    }
    let epoch_length = ctx.epoch_length?;
    let window = compute_stability_window(params, ctx.security_param)?;
    let epoch = ctx.current_epoch.unwrap_or_else(|| slot / epoch_length);
    let next = epoch.saturating_add(1).saturating_mul(epoch_length);
    Some((epoch, next.saturating_sub(window.saturating_mul(windows))))
}

/// Compute `stabilityWindow = ceil(3 * k / f)` from the protocol parameters
/// and the supplied security parameter `k`.
///
/// Reference: Haskell `stabilityWindow` in
/// `cardano-ledger-shelley`/`cardano-protocol-tpraos`.
///
/// Returns `None` when either `security_param` or the active-slot
/// coefficient is unavailable.
pub(crate) fn compute_stability_window(
    params: &ProtocolParameters,
    security_param: Option<u64>,
) -> Option<u64> {
    let k = security_param?;
    let (f_num, f_den) = params.active_slot_coeff_rational();
    if f_num == 0 {
        return None;
    }
    Some(dugite_primitives::protocol_params::ceiling_div_by_rational(
        3, k, f_num, f_den,
    ))
}

#[cfg(test)]
mod tests;
