use super::{LedgerError, LedgerState};
use dugite_primitives::protocol_params::ProtocolParameters;
use dugite_primitives::transaction::{ProtocolParamUpdate, Rational};

impl LedgerState {
    /// Validate that a governance threshold rational is in the range [0, 1]
    /// with a non-zero denominator.
    pub(crate) fn validate_threshold(name: &str, r: &Rational) -> Result<(), LedgerError> {
        if r.denominator == 0 {
            return Err(LedgerError::InvalidProtocolParam(format!(
                "{}: zero denominator",
                name
            )));
        }
        if r.numerator > r.denominator {
            return Err(LedgerError::InvalidProtocolParam(format!(
                "{}: threshold {}/{} exceeds 1",
                name, r.numerator, r.denominator
            )));
        }
        Ok(())
    }

    /// Apply a single ProtocolParamUpdate to the current protocol parameters.
    /// Each field in the update, if Some, overwrites the corresponding parameter.
    /// Used by both pre-Conway update proposals and Conway governance actions.
    /// Returns an error if any governance threshold is out of range [0, 1].
    ///
    /// #802: this function is ATOMIC — every fallible `validate_threshold`
    /// check below runs BEFORE the first field write, so an `Err` return
    /// leaves `self.epochs.protocol_params` completely untouched. This
    /// matches Haskell, where `UnitInterval`-typed fields cannot even be
    /// decoded off the wire out of `[0, 1]` (`BoundedRatio`'s `DecCBOR`
    /// instance rejects `numerator > denominator` at decode time) and Conway
    /// `ENACT` (`PredicateFailure (ENACT era) = Void`) is a total function
    /// that never re-validates at apply time. `rho`/`tau`/`d` are
    /// `UnitInterval`-typed and get the same `[0, 1]` bound here as a
    /// defense-in-depth backstop. `a0` is `NonNegativeInterval`-typed — it
    /// has no upper bound in Haskell (only `numerator >= 0`, which the u64
    /// representation already guarantees) and is intentionally NOT
    /// bounds-checked.
    pub(crate) fn apply_protocol_param_update(
        &mut self,
        update: &ProtocolParamUpdate,
    ) -> Result<(), LedgerError> {
        if let Some(ref v) = update.rho {
            Self::validate_threshold("rho", v)?;
        }
        if let Some(ref v) = update.tau {
            Self::validate_threshold("tau", v)?;
        }
        if let Some(ref v) = update.d {
            Self::validate_threshold("d", v)?;
        }
        if let Some(ref v) = update.dvt_pp_network_group {
            Self::validate_threshold("dvt_pp_network_group", v)?;
        }
        if let Some(ref v) = update.dvt_pp_economic_group {
            Self::validate_threshold("dvt_pp_economic_group", v)?;
        }
        if let Some(ref v) = update.dvt_pp_technical_group {
            Self::validate_threshold("dvt_pp_technical_group", v)?;
        }
        if let Some(ref v) = update.dvt_pp_gov_group {
            Self::validate_threshold("dvt_pp_gov_group", v)?;
        }
        if let Some(ref v) = update.dvt_hard_fork {
            Self::validate_threshold("dvt_hard_fork", v)?;
        }
        if let Some(ref v) = update.dvt_no_confidence {
            Self::validate_threshold("dvt_no_confidence", v)?;
        }
        if let Some(ref v) = update.dvt_committee_normal {
            Self::validate_threshold("dvt_committee_normal", v)?;
        }
        if let Some(ref v) = update.dvt_committee_no_confidence {
            Self::validate_threshold("dvt_committee_no_confidence", v)?;
        }
        if let Some(ref v) = update.dvt_constitution {
            Self::validate_threshold("dvt_constitution", v)?;
        }
        if let Some(ref v) = update.dvt_treasury_withdrawal {
            Self::validate_threshold("dvt_treasury_withdrawal", v)?;
        }
        if let Some(ref v) = update.pvt_motion_no_confidence {
            Self::validate_threshold("pvt_motion_no_confidence", v)?;
        }
        if let Some(ref v) = update.pvt_committee_normal {
            Self::validate_threshold("pvt_committee_normal", v)?;
        }
        if let Some(ref v) = update.pvt_committee_no_confidence {
            Self::validate_threshold("pvt_committee_no_confidence", v)?;
        }
        if let Some(ref v) = update.pvt_hard_fork {
            Self::validate_threshold("pvt_hard_fork", v)?;
        }
        if let Some(ref v) = update.pvt_pp_security_group {
            Self::validate_threshold("pvt_pp_security_group", v)?;
        }

        apply_dijkstra_params(&mut self.epochs.protocol_params, update)?;
        // --- All fallible checks passed: apply every field unconditionally. ---
        if let Some(v) = update.min_fee_a {
            self.epochs.protocol_params.min_fee_a = v;
        }
        if let Some(v) = update.min_fee_b {
            self.epochs.protocol_params.min_fee_b = v;
        }
        if let Some(v) = update.max_block_body_size {
            self.epochs.protocol_params.max_block_body_size = v;
        }
        if let Some(v) = update.max_tx_size {
            self.epochs.protocol_params.max_tx_size = v;
        }
        if let Some(v) = update.max_block_header_size {
            self.epochs.protocol_params.max_block_header_size = v;
        }
        if let Some(v) = update.key_deposit {
            self.epochs.protocol_params.key_deposit = v;
        }
        if let Some(v) = update.pool_deposit {
            self.epochs.protocol_params.pool_deposit = v;
        }
        if let Some(v) = update.e_max {
            self.epochs.protocol_params.e_max = v;
        }
        if let Some(v) = update.n_opt {
            self.epochs.protocol_params.n_opt = v;
        }
        if let Some(ref v) = update.a0 {
            self.epochs.protocol_params.a0 = v.clone();
        }
        if let Some(ref v) = update.rho {
            self.epochs.protocol_params.rho = v.clone();
        }
        if let Some(ref v) = update.tau {
            self.epochs.protocol_params.tau = v.clone();
        }
        if let Some(ref v) = update.d {
            self.epochs.protocol_params.d = v.clone();
        }
        if let Some(v) = update.min_pool_cost {
            self.epochs.protocol_params.min_pool_cost = v;
        }
        if let Some(v) = update.min_utxo_value {
            self.epochs.protocol_params.min_utxo_value = v;
        }
        if let Some(v) = update.ada_per_utxo_byte {
            // Key-17 disambiguation (Alonzo `coinsPerUTxOWord` vs Babbage+
            // `coinsPerUTxOByte`, issue #919) — must run BEFORE
            // `update.protocol_version_major` is applied below, so it reads
            // the protocol version IN FORCE when this update was proposed.
            self.epochs.protocol_params.apply_key17_update(v);
        }
        if let Some(ref v) = update.cost_models {
            if let Some(ref v1) = v.plutus_v1 {
                self.epochs.protocol_params.cost_models.plutus_v1 = Some(v1.clone());
            }
            if let Some(ref v2) = v.plutus_v2 {
                self.epochs.protocol_params.cost_models.plutus_v2 = Some(v2.clone());
            }
            if let Some(ref v3) = v.plutus_v3 {
                self.epochs.protocol_params.cost_models.plutus_v3 = Some(v3.clone());
            }
            if let Some(ref v4) = v.plutus_v4 {
                self.epochs.protocol_params.cost_models.plutus_v4 = Some(v4.clone());
            }
            // #770: per-language merge of unknown-language entries (keys ≥ 4),
            // mirroring Haskell `updateCostModels` (`Map.union new old`).
            for (key, costs) in &v.unknown_cost_models {
                self.epochs
                    .protocol_params
                    .cost_models
                    .unknown_cost_models
                    .insert(*key, costs.clone());
            }
        }
        if let Some(ref v) = update.execution_costs {
            self.epochs.protocol_params.execution_costs = v.clone();
        }
        if let Some(v) = update.max_tx_ex_units {
            self.epochs.protocol_params.max_tx_ex_units = v;
        }
        if let Some(v) = update.max_block_ex_units {
            self.epochs.protocol_params.max_block_ex_units = v;
        }
        if let Some(v) = update.max_val_size {
            self.epochs.protocol_params.max_val_size = v;
        }
        if let Some(v) = update.collateral_percentage {
            self.epochs.protocol_params.collateral_percentage = v;
        }
        if let Some(v) = update.max_collateral_inputs {
            self.epochs.protocol_params.max_collateral_inputs = v;
        }
        if let Some(v) = &update.min_fee_ref_script_cost_per_byte {
            self.epochs.protocol_params.min_fee_ref_script_cost_per_byte = v.clone();
        }
        if let Some(v) = update.drep_deposit {
            self.epochs.protocol_params.drep_deposit = v;
        }
        if let Some(v) = update.gov_action_lifetime {
            self.epochs.protocol_params.gov_action_lifetime = v;
        }
        if let Some(v) = update.gov_action_deposit {
            self.epochs.protocol_params.gov_action_deposit = v;
        }
        if let Some(ref v) = update.dvt_pp_network_group {
            self.epochs.protocol_params.dvt_pp_network_group = v.clone();
        }
        if let Some(ref v) = update.dvt_pp_economic_group {
            self.epochs.protocol_params.dvt_pp_economic_group = v.clone();
        }
        if let Some(ref v) = update.dvt_pp_technical_group {
            self.epochs.protocol_params.dvt_pp_technical_group = v.clone();
        }
        if let Some(ref v) = update.dvt_pp_gov_group {
            self.epochs.protocol_params.dvt_pp_gov_group = v.clone();
        }
        if let Some(ref v) = update.dvt_hard_fork {
            self.epochs.protocol_params.dvt_hard_fork = v.clone();
        }
        if let Some(ref v) = update.dvt_no_confidence {
            self.epochs.protocol_params.dvt_no_confidence = v.clone();
        }
        if let Some(ref v) = update.dvt_committee_normal {
            self.epochs.protocol_params.dvt_committee_normal = v.clone();
        }
        if let Some(ref v) = update.dvt_committee_no_confidence {
            self.epochs.protocol_params.dvt_committee_no_confidence = v.clone();
        }
        if let Some(ref v) = update.dvt_constitution {
            self.epochs.protocol_params.dvt_constitution = v.clone();
        }
        if let Some(ref v) = update.dvt_treasury_withdrawal {
            self.epochs.protocol_params.dvt_treasury_withdrawal = v.clone();
        }
        if let Some(ref v) = update.pvt_motion_no_confidence {
            self.epochs.protocol_params.pvt_motion_no_confidence = v.clone();
        }
        if let Some(ref v) = update.pvt_committee_normal {
            self.epochs.protocol_params.pvt_committee_normal = v.clone();
        }
        if let Some(ref v) = update.pvt_committee_no_confidence {
            self.epochs.protocol_params.pvt_committee_no_confidence = v.clone();
        }
        if let Some(ref v) = update.pvt_hard_fork {
            self.epochs.protocol_params.pvt_hard_fork = v.clone();
        }
        if let Some(ref v) = update.pvt_pp_security_group {
            self.epochs.protocol_params.pvt_pp_security_group = v.clone();
        }
        if let Some(v) = update.min_committee_size {
            self.epochs.protocol_params.committee_min_size = v;
        }
        if let Some(v) = update.committee_term_limit {
            self.epochs.protocol_params.committee_max_term_length = v;
        }
        if let Some(v) = update.drep_activity {
            self.epochs.protocol_params.drep_activity = v;
        }
        if let Some(v) = update.protocol_version_major {
            self.epochs.protocol_params.protocol_version_major = v;
        }
        if let Some(v) = update.protocol_version_minor {
            self.epochs.protocol_params.protocol_version_minor = v;
        }
        Ok(())
    }
}

/// The part of an update only Dijkstra has. Such an update cannot come from an earlier era (its
/// decoder knows none of the keys), so one without a Dijkstra ledger to apply to is an error.
pub(crate) fn apply_dijkstra_params(
    params: &mut ProtocolParameters,
    update: &ProtocolParamUpdate,
) -> Result<(), LedgerError> {
    match &mut params.dijkstra {
        Some(current) => current.apply(&update.dijkstra),
        None if update.dijkstra.is_empty() => {}
        None => {
            return Err(LedgerError::InvalidProtocolParam(
                "a Dijkstra parameter in an update of a ledger that has none".into(),
            ))
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------

    /// Create a fresh `LedgerState` with mainnet default protocol parameters.
    fn make_state() -> LedgerState {
        LedgerState::new(ProtocolParameters::mainnet_defaults())
    }

    // -----------------------------------------------------------------------
    // apply_protocol_param_update tests
    // -----------------------------------------------------------------------

    /// Applying an update with only `min_fee_a` set must change exactly that
    /// field and leave every other parameter at its default value.
    #[test]
    fn test_apply_partial_update() {
        let mut state = make_state();
        let defaults = ProtocolParameters::mainnet_defaults();

        let update = ProtocolParamUpdate {
            min_fee_a: Some(50),
            ..Default::default()
        };

        state
            .apply_protocol_param_update(&update)
            .expect("partial update should succeed");

        // The targeted field must have changed.
        assert_eq!(state.epochs.protocol_params.min_fee_a, 50);

        // Every other scalar field must be untouched.
        assert_eq!(state.epochs.protocol_params.min_fee_b, defaults.min_fee_b);
        assert_eq!(
            state.epochs.protocol_params.max_block_body_size,
            defaults.max_block_body_size
        );
        assert_eq!(
            state.epochs.protocol_params.max_tx_size,
            defaults.max_tx_size
        );
        assert_eq!(
            state.epochs.protocol_params.key_deposit,
            defaults.key_deposit
        );
        assert_eq!(
            state.epochs.protocol_params.pool_deposit,
            defaults.pool_deposit
        );
        assert_eq!(state.epochs.protocol_params.n_opt, defaults.n_opt);
    }

    /// Applying an update with multiple fields set must change exactly those
    /// fields and leave every other parameter at its default value.
    #[test]
    fn test_apply_full_update() {
        let mut state = make_state();
        let defaults = ProtocolParameters::mainnet_defaults();

        let update = ProtocolParamUpdate {
            min_fee_a: Some(100),
            min_fee_b: Some(200_000),
            max_tx_size: Some(32768),
            ..Default::default()
        };

        state
            .apply_protocol_param_update(&update)
            .expect("multi-field update should succeed");

        assert_eq!(state.epochs.protocol_params.min_fee_a, 100);
        assert_eq!(state.epochs.protocol_params.min_fee_b, 200_000);
        assert_eq!(state.epochs.protocol_params.max_tx_size, 32768);

        // Fields not mentioned in the update remain unchanged.
        assert_eq!(
            state.epochs.protocol_params.max_block_body_size,
            defaults.max_block_body_size
        );
        assert_eq!(
            state.epochs.protocol_params.max_block_header_size,
            defaults.max_block_header_size
        );
        assert_eq!(
            state.epochs.protocol_params.key_deposit,
            defaults.key_deposit
        );
    }

    /// #802: an update combining an out-of-range `rho` (numerator > denominator)
    /// with an earlier-processed plain field (`min_fee_a`) must be rejected AS
    /// A WHOLE, leaving every field — including `min_fee_a`, which the old
    /// non-atomic implementation would have already written before reaching
    /// the `rho` check — completely unchanged.
    #[test]
    fn test_apply_update_atomic_rejection_on_invalid_rho() {
        let mut state = make_state();
        let defaults = ProtocolParameters::mainnet_defaults();

        let update = ProtocolParamUpdate {
            min_fee_a: Some(999_999),
            rho: Some(Rational {
                numerator: 3,
                denominator: 2,
            }), // invalid: 3/2 exceeds 1
            ..Default::default()
        };

        let err = state
            .apply_protocol_param_update(&update)
            .expect_err("rho numerator > denominator must be rejected");
        assert!(matches!(err, LedgerError::InvalidProtocolParam(_)));

        // Atomicity: NOTHING was mutated, not even fields ordered before
        // `rho` in the update-application sequence.
        assert_eq!(
            state.epochs.protocol_params.min_fee_a, defaults.min_fee_a,
            "min_fee_a must be unchanged when the update is rejected"
        );
        assert_eq!(
            state.epochs.protocol_params.rho, defaults.rho,
            "rho must be unchanged when the update is rejected"
        );
    }

    /// #802: `tau` and `d` get the same unit-interval bound as `rho`; `a0`
    /// (`NonNegativeInterval`) must NOT be bounds-checked — Haskell has no
    /// upper bound on it.
    #[test]
    fn test_apply_update_rejects_out_of_range_tau_and_d_but_not_a0() {
        let mut state = make_state();

        let bad_tau = ProtocolParamUpdate {
            tau: Some(Rational {
                numerator: 2,
                denominator: 1,
            }),
            ..Default::default()
        };
        assert!(state.apply_protocol_param_update(&bad_tau).is_err());

        let bad_d = ProtocolParamUpdate {
            d: Some(Rational {
                numerator: 5,
                denominator: 4,
            }),
            ..Default::default()
        };
        assert!(state.apply_protocol_param_update(&bad_d).is_err());

        // a0 (NonNegativeInterval) has no upper bound in Haskell — a "ratio"
        // greater than 1 must be accepted, not rejected.
        let large_a0 = ProtocolParamUpdate {
            a0: Some(Rational {
                numerator: 100,
                denominator: 1,
            }),
            ..Default::default()
        };
        state
            .apply_protocol_param_update(&large_a0)
            .expect("a0 > 1 must be accepted — NonNegativeInterval has no upper bound");
        assert_eq!(
            state.epochs.protocol_params.a0,
            Rational {
                numerator: 100,
                denominator: 1,
            }
        );
    }

    /// An update with all fields set to `None` is a legal no-op and must not
    /// modify any parameter.
    #[test]
    fn test_noop_update() {
        let mut state = make_state();
        let defaults = ProtocolParameters::mainnet_defaults();

        // Default::default() produces an all-None ProtocolParamUpdate.
        let update = ProtocolParamUpdate::default();

        let result = state.apply_protocol_param_update(&update);
        assert!(result.is_ok(), "no-op update must not return an error");

        // Spot-check a handful of fields to confirm nothing changed.
        assert_eq!(state.epochs.protocol_params.min_fee_a, defaults.min_fee_a);
        assert_eq!(state.epochs.protocol_params.min_fee_b, defaults.min_fee_b);
        assert_eq!(
            state.epochs.protocol_params.max_tx_size,
            defaults.max_tx_size
        );
        assert_eq!(state.epochs.protocol_params.n_opt, defaults.n_opt);
        assert_eq!(
            state.epochs.protocol_params.key_deposit,
            defaults.key_deposit
        );
    }

    // -----------------------------------------------------------------------
    // validate_threshold tests
    // -----------------------------------------------------------------------

    /// A valid threshold with numerator < denominator must return `Ok(())`.
    #[test]
    fn test_threshold_valid() {
        let r = Rational {
            numerator: 1,
            denominator: 2,
        };
        assert!(
            LedgerState::validate_threshold("test", &r).is_ok(),
            "1/2 is a valid threshold in [0, 1]"
        );
    }

    /// A threshold where numerator > denominator must return an `Err` containing
    /// `LedgerError::InvalidProtocolParam`.
    #[test]
    fn test_threshold_num_exceeds_denom() {
        let r = Rational {
            numerator: 3,
            denominator: 2,
        };
        let err = LedgerState::validate_threshold("test", &r)
            .expect_err("3/2 exceeds 1 and must be rejected");

        // Verify the error variant and that the message names the parameter.
        match err {
            LedgerError::InvalidProtocolParam(msg) => {
                assert!(
                    msg.contains("test"),
                    "error message should name the parameter; got: {msg}"
                );
                assert!(
                    msg.contains("exceeds"),
                    "error message should mention 'exceeds'; got: {msg}"
                );
            }
            other => panic!("expected InvalidProtocolParam, got: {other:?}"),
        }
    }

    /// A threshold with a zero denominator must return an `Err` containing
    /// `LedgerError::InvalidProtocolParam`.
    #[test]
    fn test_threshold_zero_denominator() {
        let r = Rational {
            numerator: 1,
            denominator: 0,
        };
        let err = LedgerState::validate_threshold("test", &r)
            .expect_err("denominator 0 is invalid and must be rejected");

        match err {
            LedgerError::InvalidProtocolParam(msg) => {
                assert!(
                    msg.contains("test"),
                    "error message should name the parameter; got: {msg}"
                );
                assert!(
                    msg.contains("zero denominator"),
                    "error message should mention 'zero denominator'; got: {msg}"
                );
            }
            other => panic!("expected InvalidProtocolParam, got: {other:?}"),
        }
    }
}
