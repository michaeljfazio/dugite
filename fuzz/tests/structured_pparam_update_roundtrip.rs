//! `fuzz_structured_pparam_update`'s round trip as a deterministic test, on the real
//! `encode_protocol_param_update` / `ppu_from_cbor` pair, for the Dijkstra key set.
//!
//! Dijkstra key 37 (`ref_script_cost_multiplier`) is a `PositiveInterval` upstream
//! (`dppRefScriptCostMultiplier :: ... PositiveInterval`, cardano-ledger `95b369053fd3`,
//! `Dijkstra/PParams.hs` L235 and L414), whose domain is `[1 % 10^19, maxBound]`
//! (`positiveIntervalEpsilon`, `BaseTypes.hs` L504-510). The decoder refuses a value below the
//! epsilon, so a generator drawing `0/1` or `1/u64::MAX` for it builds a value Haskell cannot
//! decode: the target panicked on the EMPTY input ("the PPU encoder emitted bytes its own
//! decoder rejects: BoundedRatio: PositiveInterval below 1 % 10^19").

use dugite_fuzz::{Gen, PpuShape};
use dugite_primitives::transaction::ProtocolParamUpdate;
use dugite_serialization::decode::{ppu_from_cbor, pre_conway_ppu_from_cbor};
use dugite_serialization::{encode_pre_conway_protocol_param_update, encode_protocol_param_update};

fn seed_bytes(seed: u64, len: usize) -> Vec<u8> {
    // xorshift64*: a fixed, platform-independent byte stream
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56) as u8
        })
        .collect()
}

const SHAPES: [PpuShape; 5] = [
    PpuShape::ShelleyFamily,
    PpuShape::Alonzo,
    PpuShape::Babbage,
    PpuShape::Conway,
    PpuShape::Dijkstra,
];

fn round_trip(shape: PpuShape, ppu: &ProtocolParamUpdate, what: &str) {
    let decoded = if matches!(shape, PpuShape::Conway | PpuShape::Dijkstra) {
        ppu_from_cbor(&encode_protocol_param_update(ppu), shape.era())
    } else {
        pre_conway_ppu_from_cbor(&encode_pre_conway_protocol_param_update(ppu), shape.era())
    };
    let decoded = decoded.unwrap_or_else(|e| {
        panic!("{what} {shape:?}: the encoder emitted bytes its decoder rejects: {e}")
    });
    assert!(
        *ppu == decoded,
        "{what} {shape:?}: not intact after the round trip"
    );
}

/// Round-trips the update every era's generator draws from `data`; returns the Dijkstra
/// multiplier and the Conway rho.
type Ratio = Option<(u64, u64)>;

fn assert_round_trips(data: &[u8], what: &str) -> (Ratio, Ratio) {
    let mut gen = Gen::new(data);
    let (mut multiplier, mut rho) = (None, None);
    for shape in SHAPES {
        let ppu = gen.ppu_for(shape);
        round_trip(shape, &ppu, what);
        if shape == PpuShape::Dijkstra {
            multiplier = ppu
                .dijkstra
                .ref_script_cost_multiplier
                .map(|r| (r.numerator, r.denominator));
        }
        if shape == PpuShape::Conway {
            rho = ppu.rho.map(|r| (r.numerator, r.denominator));
        }
    }
    (multiplier, rho)
}

/// The crash input of the nightly run (the empty input, `crash-da39a3ee...`).
#[test]
fn the_empty_input_round_trips() {
    assert_round_trips(&[], "empty input");
}

/// Over a fixed stream of inputs the multiplier is always inside the `PositiveInterval`
/// domain, and the domain is still covered: both edges and an interior value are generated.
#[test]
fn generated_multipliers_cover_the_whole_positive_interval_domain() {
    const EPS_DEN: u128 = 10_000_000_000_000_000_000;
    let (mut min_edge, mut max_edge, mut one, mut interior, mut some) = (0, 0, 0, 0, 0);
    let (mut rho_zero, mut rho_one, mut rho_interior) = (0, 0, 0);
    for seed in 0..4000u64 {
        let (multiplier, rho) =
            assert_round_trips(&seed_bytes(seed, 8192), &format!("seed {seed}"));
        if let Some((n, d)) = rho {
            assert!(n <= d, "rho {n}/{d} is above 1");
            match (n, d) {
                (0, 1) => rho_zero += 1,
                (1, 1) => rho_one += 1,
                _ => rho_interior += 1,
            }
        }
        let Some((n, d)) = multiplier else {
            continue;
        };
        some += 1;
        assert!(
            u128::from(n) * EPS_DEN >= u128::from(d),
            "{n}/{d} is below 1 % 10^19"
        );
        match (n, d) {
            (1, 10_000_000_000_000_000_000) => min_edge += 1,
            (u64::MAX, 1) => max_edge += 1,
            (1, 1) => one += 1,
            _ => interior += 1,
        }
    }
    assert!(some > 0, "no multiplier was generated");
    assert!(min_edge > 0, "the lower edge 1 % 10^19 was never generated");
    assert!(
        max_edge > 0,
        "the upper edge maxBound % 1 was never generated"
    );
    assert!(one > 0, "1 % 1 was never generated");
    assert!(interior > 0, "no interior value was generated");
    // the UnitInterval fields keep their whole [0, 1] domain too
    assert!(
        rho_zero > 0 && rho_one > 0 && rho_interior > 0,
        "rho domain not covered"
    );
}
