//! Fuzz the `dugite-node` genesis parsers (issue #975).
//!
//! ## Why this is not merely untrusted-input hardening
//!
//! A genesis parse bug is a **consensus divergence**. v2.2.0 fixed exactly
//! that: float→rational conversion used a fixed 1e6 denominator and rounded
//! into it, which is exact only for values expressible in millionths. Mainnet's
//! real `priceSteps` is `0.0000721`; `round(0.0000721 * 1e6) = 72` gives
//! `9/125000 = 0.000072` — a 0.14% error silently applied to every script fee
//! dugite computed. The same conversion feeds `a0`, `rho`, `tau` and every
//! governance voting threshold.
//!
//! `crates/dugite-node/src/genesis.rs` has seven `load*` entry points and
//! nothing fuzzed any of them, because the module was only reachable from
//! `main.rs`. #975 exposed it through the lib target.
//!
//! ## Properties
//!
//! - no parser panics on arbitrary input (they may only return `Err`)
//! - `ShelleyGenesis::validate` never panics on a value that deserialised —
//!   it exists to reject degenerate genesis files at startup rather than
//!   dividing by zero later in consensus (#545 E8/E9, #546)
//! - **every Alonzo price is the exact value of its JSON text**, reduced, with
//!   a non-zero denominator. This is the v2.2.0 property stated directly: a
//!   conversion that silently rounds is the defect, and a conversion that is
//!   merely *a* rational is not enough. Prices are read from the exact text,
//!   never through `f64`, and a value Haskell refuses must fail to parse.
//! - **a Shelley/Conway ratio field (activeSlotsCoeff, a0, rho, tau, d, the voting thresholds,
//!   a staking pool's margin) is read exactly or refused**, exactly as Haskell reads it. `reference_ratio` re-implements `FromJSON
//!   (BoundedRatio b Word64)` (Scientific, `normalize`, "too precise"/"too big", `boundRational`,
//!   `UnitInterval`/`PositiveUnitInterval` bounds) with big integers; a literal it refuses must
//!   stop the parse, and one it accepts must load as exactly its ratio. The old f64 path loaded
//!   `6.78e66` as `3689348814741910323/200000` and `0.30000000000000001` as `3/10`.
//!
//! Seeded from every network's real genesis JSON, so the mutator works from a
//! document that parses rather than from random bytes.
//!
//! Run with: cargo +nightly fuzz run fuzz_genesis_parse -- -max_total_time=300

#![no_main]

// The node's parsers are compiled in directly rather than reached through the
// `dugite-node` crate.
//
// Depending on the crate pulls in `mithril-client`, whose native deps and
// `inventory`/`typetag` static initializers do not survive sancov
// instrumentation (`ld: initializer pointer has no target`) — it broke the
// build of every target in this workspace, not just this one. `genesis.rs` has
// no `crate::` references at all, so compiling the file directly costs nothing
// and keeps the fuzz workspace buildable everywhere. `dugite-node`'s own
// lib.rs uses the same `#[path]` technique for the N2C encoder.
// These files are `pub` in dugite-node, but inside a fuzz binary they are a
// private module, so every item this target does not call trips dead_code.
// That is an artefact of the inclusion, not a finding.
#[allow(dead_code)]
#[path = "../../crates/dugite-node/src/genesis.rs"]
mod genesis;

use genesis::{AlonzoGenesis, ByronGenesis, ConwayGenesis, ShelleyGenesis};
use libfuzzer_sys::fuzz_target;
use serde_json::value::RawValue;
use std::collections::{BTreeMap, HashMap};

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };

    // Byron: parse only — no rational conversion on this path.
    let _ = serde_json::from_str::<ByronGenesis>(text);

    // Shelley / Conway ratio fields (activeSlotsCoeff, a0, rho, tau, decentralisationParam,
    // the voting thresholds, a staking pool's margin) are read from their exact JSON text, as
    // Haskell reads them. Each present numeric literal is judged by an independent reference
    // (`reference_ratio`, below) and dugite must agree with it.
    let conway = serde_json::from_str::<ConwayGenesis>(text);
    let shelley = serde_json::from_str::<ShelleyGenesis>(text);
    check_ratio_fields(text, &shelley, &conway);

    if let Ok(conway) = &conway {
        let mut params = dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults();
        conway.apply_to_protocol_params(&mut params);
    }

    if let Ok(shelley) = &shelley {
        // Must return Err, never panic, on a degenerate genesis.
        let _ = shelley.validate();
        let mut params = dugite_primitives::protocol_params::ProtocolParameters::mainnet_defaults();
        shelley.apply_to_protocol_params(&mut params);
    }

    if let Ok(alonzo) = serde_json::from_str::<AlonzoGenesis>(text) {
        for (name, price) in [
            ("priceMem", &alonzo.execution_prices.pr_mem),
            ("priceSteps", &alonzo.execution_prices.pr_steps),
        ] {
            let rational = price.to_rational();
            assert!(
                rational.denominator != 0,
                "{name}: zero denominator would divide by zero in fee calculation",
            );
            // Haskell holds a `NonNegativeInterval` as a reduced `Ratio Word64`.
            assert_eq!(
                gcd(rational.numerator, rational.denominator),
                1,
                "{name}: price {}/{} is not reduced",
                rational.numerator,
                rational.denominator,
            );
        }
        // Exactness: every price that parsed must be the exact value of its
        // JSON text, re-read here independently of the parser under test.
        check_exact(text, &alonzo);
    }
});

#[derive(Clone, Copy, PartialEq)]
enum Bounds {
    NonNegative,
    Unit,
    PositiveUnit,
}

#[derive(Debug, PartialEq)]
enum Verdict {
    /// not a plain JSON number literal (object spelling, string, ...): not judged here
    Skip,
    Refuse,
    Ratio(u64, u64),
}

/// Haskell's `FromJSON (BoundedRatio b Word64)` (cardano-ledger 95b369053fd3, `BaseTypes.hs`
/// L438-463), written out independently of the code under test, with big integers: the literal
/// is an exact `Scientific`, `normalize`d; negative, more than 19 decimals, or an exponent above
/// 19 is refused; then `boundRational`: a reduced term outside Word64, or a value outside the
/// type's bounds, is refused.
fn reference_ratio(lit: &str, bounds: Bounds) -> Verdict {
    use num_bigint::BigUint;
    let lit = lit.trim();
    let (negative, rest) = match lit.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, lit),
    };
    let (mantissa, exp) = match rest.split_once(['e', 'E']) {
        Some((m, e)) => {
            // aeson 2.2.5.1 holds the exponent in an `Int`: only its low 64 bits count.
            let digits = e.trim_start_matches(['+', '-']);
            let Some(big) = BigUint::parse_bytes(digits.as_bytes(), 10) else {
                return Verdict::Skip;
            };
            let low = u64::try_from(big % (BigUint::from(1u8) << 64u32)).unwrap() as i64;
            let low = if e.starts_with('-') {
                low.wrapping_neg()
            } else {
                low
            };
            (m, low)
        }
        None => (rest, 0),
    };
    let (int_part, frac_part) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if int_part.is_empty()
        || !int_part.bytes().all(|c| c.is_ascii_digit())
        || !frac_part.bytes().all(|c| c.is_ascii_digit())
        || (mantissa.contains('.') && frac_part.is_empty())
    {
        return Verdict::Skip;
    }
    let mut coeff = BigUint::parse_bytes(format!("{int_part}{frac_part}").as_bytes(), 10).unwrap();
    let mut exp10 = exp.wrapping_sub(frac_part.len() as i64);
    let ten = BigUint::from(10u8);
    let zero = BigUint::from(0u8);
    if coeff == zero {
        exp10 = 0;
    } else {
        while &coeff % &ten == zero {
            coeff /= &ten;
            exp10 = exp10.wrapping_add(1);
        }
    }
    if negative && coeff != zero {
        return Verdict::Refuse; // "negative"
    }
    let (mut n, mut d) = if exp10 <= 0 {
        if exp10 < -19 {
            return Verdict::Refuse; // "too precise"
        }
        (coeff, ten.pow((-exp10) as u32))
    } else {
        if exp10 > 19 {
            return Verdict::Refuse; // "too big"
        }
        (coeff * ten.pow(exp10 as u32), BigUint::from(1u8))
    };
    let (mut a, mut b) = (n.clone(), d.clone());
    while b != zero {
        let t = &a % &b;
        a = b;
        b = t;
    }
    if a > BigUint::from(1u8) {
        n /= &a;
        d /= &a;
    }
    let (Ok(n), Ok(d)) = (u64::try_from(&n), u64::try_from(&d)) else {
        return Verdict::Refuse; // outside Word64
    };
    let (n128, d128) = (u128::from(n), u128::from(d));
    let above_one = n128 > d128;
    let below_epsilon = n128 * 10u128.pow(19) < d128; // < 1 % 10^19
    let outside = match bounds {
        Bounds::NonNegative => false,
        Bounds::Unit => above_one,
        Bounds::PositiveUnit => above_one || below_epsilon,
    };
    if outside {
        Verdict::Refuse
    } else {
        Verdict::Ratio(n, d)
    }
}

/// The literal at `path` in `text`, exactly as written (never through `f64`).
fn raw_literal(text: &str, path: &[&str]) -> Option<String> {
    type RawMap = HashMap<String, Box<RawValue>>;
    let mut cur = text.to_string();
    for key in path {
        let map = serde_json::from_str::<RawMap>(&cur).ok()?;
        cur = map.get(*key)?.get().to_string();
    }
    Some(cur)
}

fn check_ratio_fields(
    text: &str,
    shelley: &Result<ShelleyGenesis, serde_json::Error>,
    conway: &Result<ConwayGenesis, serde_json::Error>,
) {
    use Bounds::*;
    let r = |x: &genesis::AlonzoRational| (x.numerator(), x.denominator());

    let judge = |path: &[&str], bounds: Bounds, parsed: bool, got: Option<(u64, u64)>| {
        let Some(lit) = raw_literal(text, path) else {
            return;
        };
        let verdict = reference_ratio(&lit, bounds);
        // Both directions, on the parser itself: what the reference accepts must parse to the
        // same ratio, and what it refuses must be refused, whatever else is in the document.
        let direct = genesis::parse_bounded_ratio_word64(
            &lit,
            match bounds {
                NonNegative => genesis::RatioBounds::NonNegative,
                Unit => genesis::RatioBounds::Unit,
                PositiveUnit => genesis::RatioBounds::PositiveUnit,
            },
        );
        match (&verdict, &direct) {
            (Verdict::Skip, _) => {}
            (Verdict::Refuse, Ok(v)) => panic!(
                "{path:?} = {lit}: Haskell refuses this, the parser accepted {}/{}",
                v.numerator(),
                v.denominator()
            ),
            (Verdict::Ratio(n, d), Err(e)) => {
                panic!("{path:?} = {lit}: Haskell reads {n}/{d}, the parser refused it: {e}")
            }
            (Verdict::Ratio(n, d), Ok(v)) => assert_eq!(
                (v.numerator(), v.denominator()),
                (*n, *d),
                "{path:?} = {lit}: parsed to a different ratio than Haskell's"
            ),
            (Verdict::Refuse, Err(_)) => {}
        }
        match verdict {
            Verdict::Skip => {}
            // Haskell refuses it, so the document must not parse
            Verdict::Refuse => assert!(
                !parsed,
                "{path:?} = {lit}: Haskell refuses this value but the genesis parsed",
            ),
            Verdict::Ratio(n, d) => {
                if let Some(got) = got {
                    assert_eq!(
                        got,
                        (n, d),
                        "{path:?} = {lit}: loaded as {}/{}, Haskell reads {n}/{d}",
                        got.0,
                        got.1
                    );
                }
            }
        }
    };

    let (s_ok, c_ok) = (shelley.is_ok(), conway.is_ok());
    let s = shelley.as_ref().ok();
    let c = conway.as_ref().ok();

    judge(
        &["activeSlotsCoeff"],
        PositiveUnit,
        s_ok,
        s.map(|g| {
            // held as the exact ratio: pin the verdict and that the stored ratio is the reference's
            match reference_ratio(
                &raw_literal(text, &["activeSlotsCoeff"]).unwrap(),
                PositiveUnit,
            ) {
                Verdict::Ratio(n, d) => {
                    assert_eq!(
                        (
                            g.active_slots_coeff.numerator(),
                            g.active_slots_coeff.denominator()
                        ),
                        (n, d)
                    );
                    (n, d)
                }
                _ => (0, 0),
            }
        }),
    );
    let pp = |k: &'static str| ["protocolParams", k];
    for (key, bounds, pick) in [
        ("a0", NonNegative, 0),
        ("rho", Unit, 1),
        ("tau", Unit, 2),
        ("decentralisationParam", Unit, 3),
    ] {
        judge(
            &pp(key),
            bounds,
            s_ok,
            s.map(|g| {
                let p = &g.protocol_params;
                r(match pick {
                    0 => &p.a0,
                    1 => &p.rho,
                    2 => &p.tau,
                    _ => &p.decentralisation_param,
                })
            }),
        );
    }
    if let Some(dvt) = c.map(|g| &g.d_rep_voting_thresholds) {
        for (key, v) in [
            ("motionNoConfidence", &dvt.motion_no_confidence),
            ("committeeNormal", &dvt.committee_normal),
            ("committeeNoConfidence", &dvt.committee_no_confidence),
            ("updateToConstitution", &dvt.update_to_constitution),
            ("hardForkInitiation", &dvt.hard_fork_initiation),
            ("ppNetworkGroup", &dvt.pp_network_group),
            ("ppEconomicGroup", &dvt.pp_economic_group),
            ("ppTechnicalGroup", &dvt.pp_technical_group),
            ("ppGovGroup", &dvt.pp_gov_group),
            ("treasuryWithdrawal", &dvt.treasury_withdrawal),
        ] {
            judge(&["dRepVotingThresholds", key], Unit, c_ok, Some(r(v)));
        }
    }
    if let Some(pvt) = c.map(|g| &g.pool_voting_thresholds) {
        for (key, v) in [
            ("motionNoConfidence", &pvt.motion_no_confidence),
            ("committeeNormal", &pvt.committee_normal),
            ("committeeNoConfidence", &pvt.committee_no_confidence),
            ("hardForkInitiation", &pvt.hard_fork_initiation),
            ("ppSecurityGroup", &pvt.pp_security_group),
        ] {
            judge(&["poolVotingThresholds", key], Unit, c_ok, Some(r(v)));
        }
    }
    // `ucppMinFeeRefScriptCostPerByte :: NonNegativeInterval` and the committee's
    // `committeeThreshold :: UnitInterval` (cardano-ledger 95b369053fd3 `Conway/PParams.hs`
    // L756 and `Conway/Governance/Procedures.hs` L616).
    judge(
        &["minFeeRefScriptCostPerByte"],
        NonNegative,
        c_ok,
        c.map(|g| r(&g.min_fee_ref_script_cost_per_byte)),
    );
    judge(
        &["committee", "threshold"],
        Unit,
        c_ok,
        c.map(|g| g.committee_threshold()),
    );
    // genesis staking pools' `margin :: UnitInterval`
    if let Some(pools) = raw_literal(text, &["staking", "pools"]) {
        if let Ok(map) = serde_json::from_str::<BTreeMap<String, Box<RawValue>>>(&pools) {
            // `ListMap` keeps the pools in ascending order of the raw key too.
            for (i, id) in map.keys().enumerate() {
                let got = s
                    .and_then(|g| g.staking.as_ref())
                    .and_then(|st| st.pools.iter().nth(i))
                    .map(|(_, p)| r(&p.margin));
                judge(
                    &["staking", "pools", id.as_str(), "margin"],
                    Unit,
                    s_ok,
                    got,
                );
            }
        }
    }
    // The refuse direction needs no parsed value: a refused literal must stop the parse.
    if !c_ok {
        for key in [
            "motionNoConfidence",
            "committeeNormal",
            "committeeNoConfidence",
            "updateToConstitution",
            "hardForkInitiation",
            "ppNetworkGroup",
            "ppEconomicGroup",
            "ppTechnicalGroup",
            "ppGovGroup",
            "treasuryWithdrawal",
        ] {
            judge(&["dRepVotingThresholds", key], Unit, false, None);
        }
        for key in [
            "motionNoConfidence",
            "committeeNormal",
            "committeeNoConfidence",
            "hardForkInitiation",
            "ppSecurityGroup",
        ] {
            judge(&["poolVotingThresholds", key], Unit, false, None);
        }
        judge(&["minFeeRefScriptCostPerByte"], NonNegative, false, None);
        judge(&["committee", "threshold"], Unit, false, None);
    }
    if !s_ok {
        judge(&["activeSlotsCoeff"], PositiveUnit, false, None);
        for (key, bounds) in [
            ("a0", NonNegative),
            ("rho", Unit),
            ("tau", Unit),
            ("decentralisationParam", Unit),
        ] {
            judge(&pp(key), bounds, false, None);
        }
    }
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

/// For the plain-decimal spelling (the one the v2.2.0 defect lived in), the
/// loaded price must equal the decimal TEXT exactly, compared by
/// cross-multiplication. Only the object-map document shape is checked, and
/// only literals small enough for `u128` arithmetic.
fn check_exact(text: &str, alonzo: &AlonzoGenesis) {
    type RawMap = HashMap<String, Box<RawValue>>;
    let Ok(top) = serde_json::from_str::<RawMap>(text) else {
        return;
    };
    let Some(prices) = top.get("executionPrices") else {
        return;
    };
    let Ok(prices) = serde_json::from_str::<RawMap>(prices.get()) else {
        return;
    };
    for (keys, price) in [
        (["prMem", "priceMemory"], &alonzo.execution_prices.pr_mem),
        (["prSteps", "priceSteps"], &alonzo.execution_prices.pr_steps),
    ] {
        let Some(raw) = keys.iter().find_map(|k| prices.get(*k)) else {
            continue;
        };
        let lit = raw.get().trim();
        if !lit.bytes().all(|c| c.is_ascii_digit() || c == b'.') {
            continue;
        }
        let (int_part, frac_part) = lit.split_once('.').unwrap_or((lit, ""));
        let digits = format!("{int_part}{frac_part}");
        if digits.trim_start_matches('0').len() > 30 || frac_part.len() > 30 {
            continue;
        }
        let (Ok(num), Some(den)) = (
            digits.parse::<u128>(),
            10u128.checked_pow(frac_part.len() as u32),
        ) else {
            continue;
        };
        let r = price.to_rational();
        assert!(
            num.checked_mul(r.denominator as u128) == (r.numerator as u128).checked_mul(den),
            "price {lit} loaded as {}/{}: the conversion is not exact.\n\
             This is the v2.2.0 defect: a 1e6-denominator conversion turns \
             mainnet's priceSteps 0.0000721 into 9/125000.",
            r.numerator,
            r.denominator,
        );
    }
}
