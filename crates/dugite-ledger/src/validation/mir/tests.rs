//! Unit tests for MIR validation predicates.
//!
//! Each predicate has at least one positive (accept) and one negative
//! (reject) test.  Integration tests via `validate_transaction_with_context`
//! live in `validation/tests.rs`.

use std::collections::HashSet;

use dugite_primitives::credentials::Credential;
use dugite_primitives::hash::Hash28;
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::transaction::{Certificate, MIRSource, MIRTarget, Transaction, VKeyWitness};
use dugite_primitives::value::Lovelace;

use super::*;
use crate::validation::ValidationContext;

// ---------------------------------------------------------------------------
// Test fixtures
// ---------------------------------------------------------------------------

/// Build a `ProtocolParameters` instance with a specific protocol version.
fn params_with_pv(pv: u64) -> ProtocolParameters {
    let mut p = ProtocolParameters::mainnet_defaults();
    p.protocol_version_major = pv;
    p.active_slots_coeff = dugite_primitives::transaction::Rational {
        numerator: 1,
        denominator: 20,
    }; // f = 1/20 (mainnet)
    p
}

/// Build a `Credential::VerificationKey` from a 28-byte literal — convenient
/// shorthand for tests.
fn cred(bytes: [u8; 28]) -> Credential {
    Credential::VerificationKey(Hash28::from_bytes(bytes))
}

/// Build a distribute-to-stake-credentials MIR certificate.
fn mir_cert_distribute(source: MIRSource, deltas: Vec<(Credential, i64)>) -> Certificate {
    Certificate::MoveInstantaneousRewards {
        source,
        target: MIRTarget::StakeCredentials(deltas),
    }
}

/// Build a pot-to-pot transfer MIR certificate.
fn mir_cert_transfer(source: MIRSource, coin: u64) -> Certificate {
    Certificate::MoveInstantaneousRewards {
        source,
        target: MIRTarget::OtherAccountingPot(coin),
    }
}

/// Judge one certificate.
fn validate_mir_cert(
    cert: &Certificate,
    params: &ProtocolParameters,
    current_slot: u64,
    ctx: &ValidationContext,
) -> Result<(), Vec<ValidationError>> {
    let errors = validate_mir_certs(std::slice::from_ref(cert), params, current_slot, ctx);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Default lenient test context — no MIR-specific state plumbed.
fn ctx_lenient() -> ValidationContext {
    ValidationContext::default()
}

/// MIR-aware test context with mainnet epoch geometry and a generous
/// pot balance.
fn ctx_full(treasury: u64, reserves: u64) -> ValidationContext {
    ValidationContext::default()
        .with_pots(Lovelace(treasury), Lovelace(reserves))
        .with_epoch_geometry(432_000, 432) // preview-style k=432
}

// ---------------------------------------------------------------------------
// MIRCertificateTooLateInEpoch
// ---------------------------------------------------------------------------

#[test]
fn test_mir_too_late_in_epoch() {
    // params: pv=5 (Alonzo), f=1/20; ctx: k=432, epoch_length=432_000.
    // stability_window = ceil(3*432*20 / 1) = 25_920.
    // current_epoch=0, first_slot_next_epoch=432_000, deadline=432_000-25_920=406_080.
    // current_slot=406_080 (== deadline) → reject (boundary inclusive).
    let params = params_with_pv(5);
    let ctx = ctx_full(1_000_000, 1_000_000);
    let cert = mir_cert_distribute(MIRSource::Reserves, vec![]);
    let errors = validate_mir_cert(&cert, &params, 406_080, &ctx).unwrap_err();
    assert!(errors
        .iter()
        .any(|e| matches!(e, ValidationError::MIRCertificateTooLateInEpoch { .. })));
}

#[test]
fn test_mir_in_time() {
    let params = params_with_pv(5);
    let ctx = ctx_full(1_000_000, 1_000_000);
    let cert = mir_cert_distribute(MIRSource::Reserves, vec![]);
    // current_slot well before the deadline → accept.
    assert!(validate_mir_cert(&cert, &params, 100_000, &ctx).is_ok());
}

#[test]
fn test_mir_too_late_skipped_when_geometry_missing() {
    // No epoch_length / security_param on the context → predicate skipped.
    let params = params_with_pv(5);
    let ctx = ValidationContext::default().with_pots(Lovelace(1_000_000), Lovelace(1_000_000));
    let cert = mir_cert_distribute(MIRSource::Reserves, vec![]);
    assert!(validate_mir_cert(&cert, &params, 999_999_999, &ctx).is_ok());
}

// ---------------------------------------------------------------------------
// InsufficientForInstantaneousRewards
// ---------------------------------------------------------------------------

#[test]
fn test_mir_insufficient_for_instantaneous_rewards() {
    let params = params_with_pv(5);
    // pot has 100, request 1000.
    let ctx = ctx_full(1_000_000, 100);
    let cert = mir_cert_distribute(MIRSource::Reserves, vec![(cred([1u8; 28]), 1000)]);
    let errors = validate_mir_cert(&cert, &params, 0, &ctx).unwrap_err();
    assert!(errors.iter().any(|e| matches!(
        e,
        ValidationError::InsufficientForInstantaneousRewards { .. }
    )));
}

#[test]
fn test_mir_sufficient_for_instantaneous_rewards() {
    let params = params_with_pv(5);
    // pot has 100, request 50 → ok.
    let ctx = ctx_full(1_000_000, 100);
    let cert = mir_cert_distribute(MIRSource::Reserves, vec![(cred([1u8; 28]), 50)]);
    assert!(validate_mir_cert(&cert, &params, 0, &ctx).is_ok());
}

#[test]
fn test_mir_insufficient_skipped_without_pot_balance() {
    // No pots on the context → InsufficientForInstantaneousRewards must
    // not fire even when sum(deltas) is huge.
    let params = params_with_pv(5);
    let ctx = ctx_lenient();
    let cert = mir_cert_distribute(MIRSource::Reserves, vec![(cred([1u8; 28]), i64::MAX / 2)]);
    let result = validate_mir_cert(&cert, &params, 0, &ctx);
    if let Err(ref errs) = result {
        assert!(
            !errs.iter().any(|e| matches!(
                e,
                ValidationError::InsufficientForInstantaneousRewards { .. }
            )),
            "predicate should be skipped without pot balance"
        );
    }
}

// ---------------------------------------------------------------------------
// MIRTransferNotCurrentlyAllowed (pre-Alonzo)
// ---------------------------------------------------------------------------

#[test]
fn test_mir_transfer_pre_alonzo_disallowed() {
    let params = params_with_pv(4); // Mary
    let ctx = ctx_full(1_000_000, 1_000_000);
    let cert = mir_cert_transfer(MIRSource::Reserves, 100);
    let errors = validate_mir_cert(&cert, &params, 0, &ctx).unwrap_err();
    assert!(errors
        .iter()
        .any(|e| matches!(e, ValidationError::MIRTransferNotCurrentlyAllowed)));
}

#[test]
fn test_mir_transfer_alonzo_allowed() {
    let params = params_with_pv(5); // Alonzo
    let ctx = ctx_full(1_000_000, 1_000_000);
    let cert = mir_cert_transfer(MIRSource::Reserves, 100);
    assert!(validate_mir_cert(&cert, &params, 0, &ctx).is_ok());
}

// ---------------------------------------------------------------------------
// MIRNegativesNotCurrentlyAllowed (pre-Alonzo)
// ---------------------------------------------------------------------------

#[test]
fn test_mir_negatives_pre_alonzo_rejected() {
    let params = params_with_pv(4); // Mary
    let ctx = ctx_full(1_000_000, 1_000_000);
    let cert = mir_cert_distribute(MIRSource::Reserves, vec![(cred([1u8; 28]), -100)]);
    let errors = validate_mir_cert(&cert, &params, 0, &ctx).unwrap_err();
    assert!(errors
        .iter()
        .any(|e| matches!(e, ValidationError::MIRNegativesNotCurrentlyAllowed)));
}

/// From Alonzo on a certificate may take back what an earlier one of the epoch gives.
#[test]
fn test_mir_negatives_alonzo_allowed() {
    let params = params_with_pv(5); // Alonzo
    let ctx = ctx_full(1_000_000, 1_000_000);
    let give_and_take = |taken: i64| {
        let certs = [100, -taken].map(|amount| {
            mir_cert_distribute(MIRSource::Reserves, vec![(cred([1u8; 28]), amount)])
        });
        validate_mir_certs(&certs, &params, 0, &ctx)
    };
    assert!(give_and_take(100).is_empty());
    let errors = give_and_take(101);
    assert!(
        matches!(
            errors.as_slice(),
            [ValidationError::MIRProducesNegativeUpdate { credentials }] if credentials.len() == 1
        ),
        "{errors:?}"
    );
}

// ---------------------------------------------------------------------------
// The state the certificates before this one left (`dsIRewards`)
// ---------------------------------------------------------------------------

/// A credential's reward out of one pot takes nothing from its reward out of the other.
#[test]
fn a_negative_amount_needs_a_reward_from_the_same_pot() {
    let params = params_with_pv(5);
    let ctx = ctx_full(1_000_000, 1_000_000);
    let who = || cred([7u8; 28]);
    let certs = [
        mir_cert_distribute(MIRSource::Treasury, vec![(who(), 500)]),
        mir_cert_distribute(MIRSource::Reserves, vec![(who(), -100)]),
    ];
    let errors = validate_mir_certs(&certs, &params, 0, &ctx);
    assert!(
        matches!(
            errors.as_slice(),
            [ValidationError::MIRProducesNegativeUpdate { .. }]
        ),
        "{errors:?}"
    );
}

/// Up to Mary a credential's later amount replaces the earlier one (`Map.union`), from Alonzo on
/// it adds to it (`Map.unionWith (<>)`). What the pot must hold follows from that.
#[test]
fn the_pot_must_hold_what_the_epoch_pays_so_far() {
    let ctx = ctx_full(0, 100);
    let pays = |pv, second_to: u8, second| {
        let certs = [(1, 60), (second_to, second)].map(|(who, amount)| {
            mir_cert_distribute(MIRSource::Reserves, vec![(cred([who; 28]), amount)])
        });
        validate_mir_certs(&certs, &params_with_pv(pv), 0, &ctx)
    };
    let too_much = |errors: &[ValidationError], sum| {
        matches!(
            errors,
            [ValidationError::InsufficientForInstantaneousRewards { required, available: 100, .. }]
                if *required == sum
        )
    };
    for pv in [4, 5] {
        assert!(pays(pv, 2, 40).is_empty(), "version {pv}");
        assert!(too_much(&pays(pv, 2, 41), 101), "version {pv}");
    }
    assert!(pays(4, 1, 100).is_empty());
    assert!(too_much(&pays(4, 1, 101), 101));
    assert!(pays(5, 1, 40).is_empty());
    assert!(too_much(&pays(5, 1, 41), 101));
}

/// `availableAfterMIR`: the pot, less the epoch's rewards out of it, with the epoch's transfers.
#[test]
fn a_transfer_takes_what_rewards_and_transfers_leave() {
    let params = params_with_pv(5);
    let ctx = ctx_full(50, 100);
    let reward = || mir_cert_distribute(MIRSource::Reserves, vec![(cred([1u8; 28]), 30)]);
    let to = mir_cert_transfer;
    let judge = |certs: &[Certificate]| validate_mir_certs(certs, &params, 0, &ctx);
    let short_of = |errors: &[ValidationError], left| {
        matches!(
            errors,
            [ValidationError::InsufficientForTransferDELEG { available, .. }] if *available == left
        )
    };
    use MIRSource::{Reserves, Treasury};
    assert!(judge(&[reward(), to(Reserves, 70)]).is_empty());
    assert!(short_of(&judge(&[reward(), to(Reserves, 71)]), 70));
    assert!(judge(&[to(Reserves, 60), to(Reserves, 40)]).is_empty());
    assert!(short_of(&judge(&[to(Reserves, 60), to(Reserves, 41)]), 40));
    // What came from the other pot can go back.
    assert!(judge(&[to(Reserves, 100), to(Treasury, 150)]).is_empty());
    assert!(short_of(
        &judge(&[to(Reserves, 100), to(Treasury, 151)]),
        150
    ));
    // A reward after a transfer finds the pot without it.
    let errors = judge(&[to(Reserves, 71), reward()]);
    assert!(
        matches!(
            errors.as_slice(),
            [ValidationError::InsufficientForInstantaneousRewards {
                required: 30,
                available: 29,
                ..
            }]
        ),
        "{errors:?}"
    );
}

/// Up to Mary a refused transfer moves nothing.
#[test]
fn a_transfer_before_alonzo_leaves_the_pots() {
    let mut pots = MirPots::new(Lovelace(5), Lovelace(7));
    let transfer = MIRTarget::OtherAccountingPot(3);
    assert!(pots.apply(&MIRSource::Reserves, &transfer, 4).is_empty());
    assert_eq!(pots, MirPots::new(Lovelace(5), Lovelace(7)));
}

/// [`MirPots`] follows a certificate as the ledger does.
#[test]
fn the_pots_after_a_certificate_are_the_ledgers() {
    use MIRSource::{Reserves, Treasury};
    let pay =
        |source, who: u8, amount| mir_cert_distribute(source, vec![(cred([who; 28]), amount)]);
    let mary = [
        pay(Reserves, 1, 9),
        pay(Treasury, 1, 8),
        pay(Reserves, 1, 4),
    ];
    let alonzo = [
        pay(Reserves, 1, 9),
        pay(Reserves, 1, -4),
        mir_cert_transfer(Reserves, 20),
        pay(Treasury, 2, 8),
        mir_cert_transfer(Treasury, 6),
    ];
    for (pv, certs) in [(4, &mary[..]), (5, &alonzo[..])] {
        let mut ledger = crate::state::LedgerState::new(params_with_pv(pv));
        ledger.epochs.treasury = Lovelace(1_000);
        ledger.epochs.reserves = Lovelace(2_000);
        let mut pots = MirPots::of(&ledger);
        for cert in certs {
            let before = pots.clone();
            let Certificate::MoveInstantaneousRewards { source, target } = cert else {
                unreachable!()
            };
            assert!(pots.apply(source, target, pv).is_empty(), "{cert:?}");
            ledger.process_certificate(cert);
            assert_ne!(pots, before, "{cert:?} did something");
            assert_eq!(pots, MirPots::of(&ledger), "{cert:?}");
        }
    }
}

// ---------------------------------------------------------------------------
// InsufficientForTransferDELEG (Alonzo+)
// ---------------------------------------------------------------------------

#[test]
fn test_mir_insufficient_for_transfer_deleg_alonzo() {
    let params = params_with_pv(5); // Alonzo
    let ctx = ctx_full(1_000_000, 100); // reserves = 100
    let cert = mir_cert_transfer(MIRSource::Reserves, 1000); // request 1000
    let errors = validate_mir_cert(&cert, &params, 0, &ctx).unwrap_err();
    assert!(errors
        .iter()
        .any(|e| matches!(e, ValidationError::InsufficientForTransferDELEG { .. })));
}

#[test]
fn test_mir_sufficient_for_transfer_deleg_alonzo() {
    let params = params_with_pv(5);
    let ctx = ctx_full(1_000_000, 1_000_000);
    let cert = mir_cert_transfer(MIRSource::Reserves, 1000);
    assert!(validate_mir_cert(&cert, &params, 0, &ctx).is_ok());
}

// ---------------------------------------------------------------------------
// MIRNegativeTransfer (Alonzo+) — unreachable via the typed surface
// ---------------------------------------------------------------------------

#[test]
fn test_mir_negative_transfer_unreachable_via_u64() {
    // `OtherAccountingPot(u64)` cannot be negative, so this predicate is
    // unreachable through the public type system.  The variant exists for
    // parity with Haskell's `DeltaCoin`-typed payload.  We exercise the
    // structural error variant directly to ensure it remains constructible.
    let err = ValidationError::MIRNegativeTransfer {
        pot: MIRSource::Reserves,
        amount: -1,
    };
    assert!(format!("{err}").contains("MIRNegativeTransfer"));
}

// ---------------------------------------------------------------------------
// Conway short-circuit — no MIR errors at PV >= 9
// ---------------------------------------------------------------------------

#[test]
fn test_mir_conway_no_op() {
    let params = params_with_pv(9); // Conway
                                    // Build a clearly-invalid MIR cert (insufficient pot, too late, etc.)
    let ctx = ctx_full(0, 0);
    let cert = mir_cert_distribute(MIRSource::Reserves, vec![(cred([1u8; 28]), 1_000_000)]);
    // PV 9: Conway has no MIR — the predicate must short-circuit Ok.
    assert!(validate_mir_cert(&cert, &params, 9_999_999, &ctx).is_ok());
}

// ---------------------------------------------------------------------------
// stability_window helper
// ---------------------------------------------------------------------------

#[test]
fn test_stability_window_mainnet() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.active_slots_coeff = dugite_primitives::transaction::Rational {
        numerator: 1,
        denominator: 20,
    }; // f = 1/20
       // k=2160 → ceil(3*2160*20/1) = 129_600.
    let sw = compute_stability_window(&params, Some(2160)).expect("must compute");
    assert_eq!(sw, 129_600);
}

#[test]
fn test_stability_window_preview_k_432() {
    let mut params = ProtocolParameters::mainnet_defaults();
    params.active_slots_coeff = dugite_primitives::transaction::Rational {
        numerator: 1,
        denominator: 20,
    };
    let sw = compute_stability_window(&params, Some(432)).expect("must compute");
    assert_eq!(sw, 25_920);
}

#[test]
fn test_stability_window_none_when_k_missing() {
    let params = ProtocolParameters::mainnet_defaults();
    assert!(compute_stability_window(&params, None).is_none());
}

// ---------------------------------------------------------------------------
// Non-MIR cert short-circuit
// ---------------------------------------------------------------------------

#[test]
fn test_validate_mir_cert_non_mir_is_ok() {
    let params = params_with_pv(5);
    let ctx = ctx_full(1_000_000, 1_000_000);
    let cert = Certificate::StakeRegistration(cred([1u8; 28]));
    assert!(validate_mir_cert(&cert, &params, 0, &ctx).is_ok());
}

// ---------------------------------------------------------------------------
// #804: `check_mir_genesis_quorum` — whole-transaction UTXOW predicate
// `validateMIRInsufficientGenesisSigs`.
// ---------------------------------------------------------------------------

/// Build a minimal transaction carrying the given certificates and VKey
/// witnesses (vkey bytes only — signatures are irrelevant to this check).
fn tx_with_certs_and_witnesses(certs: Vec<Certificate>, vkeys: Vec<[u8; 32]>) -> Transaction {
    let mut tx =
        Transaction::empty_with_hash(dugite_primitives::hash::Hash32::from_bytes([0xAAu8; 32]));
    tx.body.certificates = certs;
    tx.witness_set.vkey_witnesses = vkeys
        .into_iter()
        .map(|vkey| VKeyWitness {
            vkey: vkey.to_vec(),
            signature: vec![0u8; 64],
        })
        .collect();
    tx
}

/// A tx with no MIR certificate must never trigger the quorum check, even
/// with zero witnesses and a nonzero quorum configured.
#[test]
fn test_mir_genesis_quorum_no_mir_cert_is_noop() {
    let params = params_with_pv(5);
    let ctx = ValidationContext::default()
        .with_genesis_delegate_keys(HashSet::from([Hash28::from_bytes([0x01; 28])]))
        .with_update_quorum(1);
    let tx = tx_with_certs_and_witnesses(vec![], vec![]);

    let mut errors = Vec::new();
    check_mir_genesis_quorum(&tx, &params, &ctx, &mut errors);
    assert!(errors.is_empty(), "no MIR cert => no-op, got {errors:?}");
}

/// Conway+ (PV >= 9) must never fire this predicate — MIR is structurally
/// removed (`isInstantaneousRewards` is `AtMostEra "Babbage"` in Haskell).
#[test]
fn test_mir_genesis_quorum_conway_is_noop() {
    let params = params_with_pv(9);
    let ctx = ValidationContext::default()
        .with_genesis_delegate_keys(HashSet::new())
        .with_update_quorum(5);
    let tx =
        tx_with_certs_and_witnesses(vec![mir_cert_transfer(MIRSource::Reserves, 1_000)], vec![]);

    let mut errors = Vec::new();
    check_mir_genesis_quorum(&tx, &params, &ctx, &mut errors);
    assert!(errors.is_empty(), "Conway+ => no-op, got {errors:?}");
}

/// Missing context (no `genesis_delegate_keys` / `update_quorum` plumbed)
/// must be lenient, matching every other predicate in this module.
#[test]
fn test_mir_genesis_quorum_missing_context_is_lenient() {
    let params = params_with_pv(5);
    let ctx = ValidationContext::default(); // no genesis_delegate_keys, no update_quorum
    let tx =
        tx_with_certs_and_witnesses(vec![mir_cert_transfer(MIRSource::Reserves, 1_000)], vec![]);

    let mut errors = Vec::new();
    check_mir_genesis_quorum(&tx, &params, &ctx, &mut errors);
    assert!(
        errors.is_empty(),
        "missing context => lenient skip, got {errors:?}"
    );
}

/// A MIR-bearing tx witnessed by FEWER than `update_quorum` genesis-delegate
/// keys must be rejected with `MIRInsufficientGenesisSigs`.
#[test]
fn test_mir_genesis_quorum_below_threshold_rejected() {
    let params = params_with_pv(5);
    let vkey_a = [0xA1u8; 32];
    let delegate_a = dugite_primitives::hash::blake2b_224(&vkey_a);
    // 3 genesis-delegate keys registered; quorum = 2; only 1 (delegate_a)
    // witnesses the tx.
    let genesis_delegate_keys = HashSet::from([
        delegate_a,
        Hash28::from_bytes([0xB2; 28]),
        Hash28::from_bytes([0xB3; 28]),
    ]);
    let ctx = ValidationContext::default()
        .with_genesis_delegate_keys(genesis_delegate_keys)
        .with_update_quorum(2);
    let tx = tx_with_certs_and_witnesses(
        vec![mir_cert_transfer(MIRSource::Reserves, 1_000)],
        vec![vkey_a],
    );

    let mut errors = Vec::new();
    check_mir_genesis_quorum(&tx, &params, &ctx, &mut errors);
    assert!(
        errors.iter().any(|e| matches!(
            e,
            ValidationError::MIRInsufficientGenesisSigs {
                present: 1,
                required: 2,
                ..
            }
        )),
        "expected MIRInsufficientGenesisSigs(present=1, required=2), got {errors:?}"
    );
}

/// A MIR-bearing tx witnessed by AT LEAST `update_quorum` genesis-delegate
/// keys must be accepted.
#[test]
fn test_mir_genesis_quorum_met_accepted() {
    let params = params_with_pv(5);
    let vkey_a = [0xC1u8; 32];
    let vkey_b = [0xC2u8; 32];
    let delegate_a = dugite_primitives::hash::blake2b_224(&vkey_a);
    let delegate_b = dugite_primitives::hash::blake2b_224(&vkey_b);
    let genesis_delegate_keys = HashSet::from([delegate_a, delegate_b]);
    let ctx = ValidationContext::default()
        .with_genesis_delegate_keys(genesis_delegate_keys)
        .with_update_quorum(2);
    let tx = tx_with_certs_and_witnesses(
        vec![mir_cert_transfer(MIRSource::Reserves, 1_000)],
        vec![vkey_a, vkey_b],
    );

    let mut errors = Vec::new();
    check_mir_genesis_quorum(&tx, &params, &ctx, &mut errors);
    assert!(
        errors.is_empty(),
        "quorum met (2 >= 2) => accepted, got {errors:?}"
    );
}
