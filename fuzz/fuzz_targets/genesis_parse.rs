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
use std::collections::HashMap;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };

    // Byron / Conway: parse only — no rational conversion on this path.
    let _ = serde_json::from_str::<ByronGenesis>(text);
    let _ = serde_json::from_str::<ConwayGenesis>(text);

    if let Ok(shelley) = serde_json::from_str::<ShelleyGenesis>(text) {
        // Must return Err, never panic, on a degenerate genesis.
        let _ = shelley.validate();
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
