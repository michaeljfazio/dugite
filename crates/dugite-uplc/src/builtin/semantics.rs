//! `BuiltinSemanticsVariant` — the per-(language, protocol-version) flag that
//! selects between alternative *result-level* denotations for a small set of
//! builtins.
//!
//! ## Why this exists
//!
//! A handful of Plutus builtins changed their **observable result** (not just
//! their cost) across protocol versions. The canonical example — and the only
//! one this type currently gates — is `consByteString`:
//!
//! * **Lenient** (`fromIntegral :: Integer -> Word8`, modular/Euclidean): the
//!   integer argument is reduced mod 256 to a byte and NEVER errors
//!   (256 → 0x00, 257 → 0x01, -1 → 0xFF, -256 → 0x00).
//! * **Strict** (`Word8` argument): the integer must be in `0..=255` or the
//!   builtin raises a `BuiltinFailure`.
//!
//! IntersectMBO/plutus encodes this with the `BuiltinSemanticsVariant`
//! associated type of `DefaultFun` (variants A through G). The mapping from
//! `(LedgerPlutusVersion, MajorProtocolVersion)` to a variant is given by
//! `PlutusLedgerApi.Common.Versions`
//! (Note [Mapping of protocol versions and ledger languages to semantics
//! variants]) and the per-language `EvaluationContext.hs`:
//!
//! ```text
//!   PlutusV1, PlutusV2:  pv < changPV (9)      -> A   (lenient consByteString)
//!                        changPV <= pv < vanRossemPV (11) -> B   (lenient)
//!                        vanRossemPV <= pv < dijkstraPV (12) -> D (lenient)
//!                        pv >= dijkstraPV       -> F   (lenient)
//!   PlutusV3, PlutusV4:  pv < vanRossemPV       -> C   (strict consByteString)
//!                        vanRossemPV <= pv < dijkstraPV -> E (strict)
//!                        pv >= dijkstraPV       -> G   (strict)
//! ```
//!
//! Source for the A-G mapping: plutus-core 1.71.0.0 (the version
//! cardano-node 11.2.x resolves, via `cardano-api ^>=11.12`'s
//! `plutus-core ^>=1.71`), `PlutusLedgerApi/MachineParameters.hs`
//! (`machineParametersFor`, `builtinSemVar`).
//!
//! Net load-bearing rule: **`consByteString` is strict iff the script language
//! is PlutusV3** — V1/V2 are lenient at every protocol version.
//!
//! Source: IntersectMBO/plutus `Builtins.hs`
//! (`consByteStringMeaning_V1`/`consByteStringMeaning_V2`) — see
//! <https://github.com/IntersectMBO/plutus/blob/d3c8d752/plutus-core/plutus-core/src/PlutusCore/Default/Builtins.hs>
//! (commit `d3c8d752`, cross-checked with `bddbf4b1`): the V1/V2 meaning uses
//! `BS.cons . fromIntegral` (lenient) while the V3 meaning takes a `Word8`
//! argument (strict, range-checked by the unlifting layer).
//!
//! The cost-model SHAPE differences between these variants are handled
//! independently in [`crate::cost_apply`] (see `is_variant_b`); this type only
//! governs the *result* of `consByteString`.

use crate::redeemer_resolve::ScriptLanguage;

/// First protocol version at which the Chang/Conway hard fork is active
/// (PlutusV1/V2 move from variant A → B). Mirrors `changPV` in
/// `PlutusLedgerApi.Common.Versions`.
pub const CHANG_PV: u32 = 9;

/// First protocol version at which the Plomin/van Rossem hard fork is active
/// (PlutusV1/V2 move B → D, PlutusV3 moves C → E). Mirrors `vanRossemPV`.
pub const VAN_ROSSEM_PV: u32 = 11;

/// First protocol version at which the Dijkstra hard fork is active
/// (PlutusV1/V2 move D → F, PlutusV3/V4 move E → G). Mirrors `dijkstraPV`.
pub const DIJKSTRA_PV: u32 = 12;

/// The Plutus `BuiltinSemanticsVariant DefaultFun` selected for a script.
///
/// Derived once from `(ScriptLanguage, major_pv)` via
/// [`SemanticsVariant::for_script`] and threaded into the CEK denotation
/// layer. A small `Copy` value — pass it by value everywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SemanticsVariant {
    /// PlutusV1/V2, `pv < changPV`. Lenient `consByteString`.
    A,
    /// PlutusV1/V2, `changPV <= pv < vanRossemPV`. Lenient `consByteString`.
    B,
    /// PlutusV3, `pv < vanRossemPV`. Strict `consByteString`.
    C,
    /// PlutusV1/V2, `vanRossemPV <= pv < dijkstraPV`. Lenient `consByteString`.
    D,
    /// PlutusV3, `vanRossemPV <= pv < dijkstraPV`. Strict `consByteString`.
    E,
    /// PlutusV1/V2, `pv >= dijkstraPV`. Lenient `consByteString`. Differs from
    /// `D` only in that `CInteger` argument bounds no longer apply.
    F,
    /// PlutusV3/V4, `pv >= dijkstraPV`. Strict `consByteString`. Differs from
    /// `E` only in that `CInteger` argument bounds no longer apply.
    G,
}

/// The latest / most-conservative variant. Standalone callers — the UPLC
/// conformance harness and the CEK unit tests, none of which carry a
/// `(language, pv)` context — default to this so their `consByteString`
/// behaviour stays STRICT (matching the V3-generated conformance vectors).
pub const LATEST: SemanticsVariant = SemanticsVariant::E;

impl Default for SemanticsVariant {
    /// STRICT / latest. See [`LATEST`].
    fn default() -> Self {
        LATEST
    }
}

impl SemanticsVariant {
    /// The latest / most-conservative variant (STRICT `consByteString`).
    pub const LATEST: SemanticsVariant = LATEST;

    /// Map `(language, major_pv)` to the Plutus `BuiltinSemanticsVariant`,
    /// mirroring IntersectMBO/plutus EXACTLY (`machineParametersFor`,
    /// plutus-ledger-api 1.71.0.0):
    ///
    /// * PlutusV1 | PlutusV2 → `A` (pv < 9), `B` (9 ≤ pv < 11),
    ///   `D` (11 ≤ pv < 12), `F` (pv ≥ 12)
    /// * PlutusV3 | PlutusV4 → `C` (pv < 11), `E` (11 ≤ pv < 12), `G` (pv ≥ 12)
    ///
    /// PlutusV4 (Dijkstra) has no variant of its own: Haskell maps it to the
    /// same variant as PlutusV3 at every protocol version (`PlutusV4 -> E`
    /// below van Rossem, which is vacuous because V4 only exists from PV 12).
    pub fn for_script(language: ScriptLanguage, major_pv: u32) -> Self {
        match language {
            ScriptLanguage::PlutusV1 | ScriptLanguage::PlutusV2 => {
                if major_pv < CHANG_PV {
                    SemanticsVariant::A
                } else if major_pv < VAN_ROSSEM_PV {
                    SemanticsVariant::B
                } else if major_pv < DIJKSTRA_PV {
                    SemanticsVariant::D
                } else {
                    SemanticsVariant::F
                }
            }
            ScriptLanguage::PlutusV3 | ScriptLanguage::PlutusV4 => {
                if major_pv < VAN_ROSSEM_PV {
                    SemanticsVariant::C
                } else if major_pv < DIJKSTRA_PV {
                    SemanticsVariant::E
                } else {
                    SemanticsVariant::G
                }
            }
        }
    }

    /// Whether `consByteString` uses the STRICT (Word8, range-checked)
    /// denotation. `true` for the PlutusV3 variants (`C`, `E`, `G`); `false` for
    /// the lenient PlutusV1/V2 variants (`A`, `B`, `D`, `F`).
    pub fn cons_byte_string_strict(self) -> bool {
        matches!(
            self,
            SemanticsVariant::C | SemanticsVariant::E | SemanticsVariant::G
        )
    }

    /// Plutus `ensurableByteString` (`PlutusCore/Default/Builtins.hs`): `true`
    /// for D, E, F and G (PV ≥ `VAN_ROSSEM_PV`). Under these variants the
    /// `ByteString` arguments of the bounded builtins are unlifted as
    /// `CByteString` (at most 65536 bytes), and the other D-onward semantic
    /// changes (`writeBits` input cap, `constrData` `Word64` tag, ...) apply.
    pub fn ensurable_byte_string(self) -> bool {
        matches!(
            self,
            SemanticsVariant::D | SemanticsVariant::E | SemanticsVariant::F | SemanticsVariant::G
        )
    }

    /// Plutus `ensurableInteger`: `true` for D and E only. Under these
    /// variants the `Integer` arguments of the bounded builtins are unlifted as
    /// `CInteger` (within `-2^262143 ..= 2^262143 - 1`). F and G (PV ≥
    /// `DIJKSTRA_PV`) drop the integer bound but keep the bytestring one.
    pub fn ensurable_integer(self) -> bool {
        matches!(self, SemanticsVariant::D | SemanticsVariant::E)
    }

    /// Whether the bitwise builtins enforce the `maximumInputLength` (4096-byte
    /// input) cap on `writeBits`. Mirrors Plutus `ensurableByteString`
    /// (Builtins.hs): true for D, E, F and G.
    pub fn bitwise_max_input_enforced(self) -> bool {
        self.ensurable_byte_string()
    }

    /// Whether `shiftByteString`/`rotateByteString` read their amount as a
    /// Haskell `Int` (an amount outside `Int64` is an evaluation failure)
    /// rather than an unbounded `Integer`. Mirrors Plutus
    /// `ensurableByteString` (`IntersectMBO/plutus` @ `1.72.0.0`,
    /// `PlutusCore/Default/Builtins.hs` L2255-2284 and L2813-2820): `Int` for
    /// D, E, F and G (PV >= `VAN_ROSSEM_PV`), `IntegerCostedLiterally` for A/B/C.
    /// Only PlutusV3 at PV 9-10 (variant C) reaches the `Integer` branch: the
    /// two builtins are not available to V1/V2 before PV11.
    pub fn bitwise_shift_amount_is_int(self) -> bool {
        self.ensurable_byte_string()
    }

    /// Whether `appendString`/`equalsString`/`encodeUtf8` size their `Text`
    /// argument(s) by UTF-8 byte-length ÷ 4 (`TextCostedByByteLength`).
    /// `true` for D-G (PV ≥ `VAN_ROSSEM_PV`); `false` for A/B/C
    /// (PV < `VAN_ROSSEM_PV`), which use plain `ExMemoryUsage Text` =
    /// character count. See issue #819 and
    /// `PlutusCore/Default/Builtins.hs:1499-1579`
    /// (`*_V1` char-count vs `*_V2` byte/4).
    pub fn text_costed_by_byte_length(self) -> bool {
        self.ensurable_byte_string()
    }

    /// Whether `constrData`'s tag argument is unlifted as `Word64` (range
    /// `0..=2^64-1`, a genuine evaluation failure outside that range).
    /// `true` for D-G (PV ≥ `VAN_ROSSEM_PV`); `false` for A/B/C, where the
    /// argument type is plain `Integer` (no bound). See issues #828.5/#859
    /// — `Data::Constr`'s tag field is an arbitrary-precision `BigInt`
    /// (matching Haskell's `Integer` exactly), so the A/B/C branch holds
    /// precisely the same domain as Haskell with no representational gap.
    pub fn constr_data_requires_word64(self) -> bool {
        self.ensurable_byte_string()
    }
}

/// The built-in caser: what `case` does when its scrutinee is a constant
/// rather than a SOP `Constr` value.
///
/// Haskell selects it once per script, independently of the builtin
/// semantics variant, from the major protocol version and the program's
/// declared Plutus Core version. plutus 1.71.0.0,
/// `plutus-ledger-api/src/PlutusLedgerApi/Common/Eval.hs` L144-148:
///
/// ```haskell
/// defaultCaserBuiltinFor pv plcVersion
///   | pv < vanRossemPV = unavailableCaserBuiltin $ getMajorProtocolVersion pv
///   | pv < dijkstraPV || plcVersion < plcVersion120 = CaserBuiltin caseBuiltinNoData
///   | otherwise = CaserBuiltin caseBuiltin
/// ```
///
/// `caseBuiltinNoData` and `caseBuiltin` differ only on a `Data` scrutinee
/// (`plutus-core/src/PlutusCore/Default/Universe.hs` L1026-1054): the first
/// fails with "Casing on data is not supported", the second delegates to
/// `caseBuiltinData`. `case` on a `Constr` value never consults the caser.
/// `Version`'s `Ord` is lexicographic on (major, minor, patch)
/// (`plutus-core/src/PlutusCore/Version.hs` L53-55).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaserBuiltin {
    /// `unavailableCaserBuiltin` (PV < `VAN_ROSSEM_PV`): every `case` on a
    /// constant fails.
    Unavailable,
    /// `caseBuiltinNoData`: unit, bool, integer, list and pair are caseable;
    /// `Data` is not. Every network cardano-node 11.2.x runs (PV 11).
    NoData,
    /// `caseBuiltin`: also cases on `Data` (`caseBuiltinData`). Requires
    /// PV >= `DIJKSTRA_PV` and a program declaring version >= 1.2.0.
    Full,
}

impl CaserBuiltin {
    /// `defaultCaserBuiltinFor pv plcVersion` (see the type's docs).
    pub fn for_program(
        major_pv: u32,
        version: &(
            num_bigint::BigUint,
            num_bigint::BigUint,
            num_bigint::BigUint,
        ),
    ) -> Self {
        if major_pv < VAN_ROSSEM_PV {
            return CaserBuiltin::Unavailable;
        }
        let v120 = (
            num_bigint::BigUint::from(1u32),
            num_bigint::BigUint::from(2u32),
            num_bigint::BigUint::from(0u32),
        );
        // Tuple `Ord` is lexicographic, as Haskell's `Ord Version` is.
        if major_pv < DIJKSTRA_PV || *version < v120 {
            CaserBuiltin::NoData
        } else {
            CaserBuiltin::Full
        }
    }

    /// Whether `case` on any constant is available (`false` only for
    /// `unavailableCaserBuiltin`).
    pub fn case_on_constant_available(self) -> bool {
        !matches!(self, CaserBuiltin::Unavailable)
    }

    /// Whether `case` on a `Data` constant is available (`caseBuiltin`, not
    /// `caseBuiltinNoData`).
    pub fn case_on_data_available(self) -> bool {
        matches!(self, CaserBuiltin::Full)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn for_script_maps_v1_v2_to_lenient_variants() {
        // PlutusV1 / V2 → A (pv<9), B (9..11), D (pv>=11) — all lenient.
        assert_eq!(
            SemanticsVariant::for_script(ScriptLanguage::PlutusV1, 8),
            SemanticsVariant::A
        );
        assert_eq!(
            SemanticsVariant::for_script(ScriptLanguage::PlutusV2, 8),
            SemanticsVariant::A
        );
        assert_eq!(
            SemanticsVariant::for_script(ScriptLanguage::PlutusV1, 9),
            SemanticsVariant::B
        );
        assert_eq!(
            SemanticsVariant::for_script(ScriptLanguage::PlutusV2, 10),
            SemanticsVariant::B
        );
        assert_eq!(
            SemanticsVariant::for_script(ScriptLanguage::PlutusV1, 11),
            SemanticsVariant::D
        );
        assert_eq!(
            SemanticsVariant::for_script(ScriptLanguage::PlutusV2, 11),
            SemanticsVariant::D
        );
        // From the Dijkstra PV the V1/V2 variant is F.
        assert_eq!(
            SemanticsVariant::for_script(ScriptLanguage::PlutusV1, 12),
            SemanticsVariant::F
        );
        assert_eq!(
            SemanticsVariant::for_script(ScriptLanguage::PlutusV2, 12),
            SemanticsVariant::F
        );
    }

    /// Issue #1000 (PlutusV4/Dijkstra): V4 must map to EXACTLY the same
    /// variant as V3 at every PV — `IntersectMBO/plutus`'s
    /// `BuiltinSemanticsVariant DefaultFun` has exactly 5 constructors
    /// (A-E), no V4-specific F, and cardano-ledger's `PlutusV4` wraps V3's
    /// evaluation context verbatim. Also pins that V4's REAL range (PV >=
    /// 12, Dijkstra's introduction PV) always lands on `E` — V4 can never
    /// actually observe `C` on a real chain, even though the formula is
    /// written generally to mirror V3's.
    #[test]
    fn for_script_maps_v4_identically_to_v3() {
        for pv in 0u32..=15 {
            assert_eq!(
                SemanticsVariant::for_script(ScriptLanguage::PlutusV3, pv),
                SemanticsVariant::for_script(ScriptLanguage::PlutusV4, pv),
                "V3 and V4 must select the identical variant at pv={pv}"
            );
        }
        // V4's real range (PV >= 12) always resolves to G.
        for pv in 12u32..=15 {
            assert_eq!(
                SemanticsVariant::for_script(ScriptLanguage::PlutusV4, pv),
                SemanticsVariant::G
            );
        }
    }

    #[test]
    fn for_script_maps_v3_to_strict_variants() {
        // PlutusV3 → C (pv<11), E (pv>=11) — both strict.
        assert_eq!(
            SemanticsVariant::for_script(ScriptLanguage::PlutusV3, 8),
            SemanticsVariant::C
        );
        assert_eq!(
            SemanticsVariant::for_script(ScriptLanguage::PlutusV3, 10),
            SemanticsVariant::C
        );
        assert_eq!(
            SemanticsVariant::for_script(ScriptLanguage::PlutusV3, 11),
            SemanticsVariant::E
        );
        assert_eq!(
            SemanticsVariant::for_script(ScriptLanguage::PlutusV3, 12),
            SemanticsVariant::G
        );
    }

    #[test]
    fn cons_byte_string_strict_only_for_v3_variants() {
        assert!(!SemanticsVariant::A.cons_byte_string_strict());
        assert!(!SemanticsVariant::B.cons_byte_string_strict());
        assert!(!SemanticsVariant::D.cons_byte_string_strict());
        assert!(SemanticsVariant::C.cons_byte_string_strict());
        assert!(SemanticsVariant::E.cons_byte_string_strict());
        assert!(SemanticsVariant::G.cons_byte_string_strict());
        assert!(!SemanticsVariant::F.cons_byte_string_strict());
    }

    /// `ensurableInteger` is D/E only; `ensurableByteString` is D/E/F/G
    /// (`PlutusCore/Default/Builtins.hs` L2806-2820, plutus-core 1.71.0.0).
    #[test]
    fn ensurable_predicates_match_the_haskell_tables() {
        use SemanticsVariant::*;
        for (v, int, bs) in [
            (A, false, false),
            (B, false, false),
            (C, false, false),
            (D, true, true),
            (E, true, true),
            (F, false, true),
            (G, false, true),
        ] {
            assert_eq!(v.ensurable_integer(), int, "ensurableInteger {v:?}");
            assert_eq!(v.ensurable_byte_string(), bs, "ensurableByteString {v:?}");
        }
    }

    #[test]
    fn bitwise_max_input_enforced_only_for_d_through_g() {
        // `writeBits` enforces the 4096-byte maximumInputLength cap only under
        // variants D and E (Plutus `ensurable`). A/B/C impose no cap.
        assert!(!SemanticsVariant::A.bitwise_max_input_enforced());
        assert!(!SemanticsVariant::B.bitwise_max_input_enforced());
        assert!(!SemanticsVariant::C.bitwise_max_input_enforced());
        assert!(SemanticsVariant::D.bitwise_max_input_enforced());
        assert!(SemanticsVariant::E.bitwise_max_input_enforced());
        assert!(SemanticsVariant::F.bitwise_max_input_enforced());
        assert!(SemanticsVariant::G.bitwise_max_input_enforced());
    }

    #[test]
    fn bitwise_shift_amount_is_int_only_for_d_through_g() {
        // Plutus `ensurableByteString`: D-G read the shift/rotate amount as
        // `Int`; A/B/C as an unbounded `Integer`.
        assert!(!SemanticsVariant::A.bitwise_shift_amount_is_int());
        assert!(!SemanticsVariant::B.bitwise_shift_amount_is_int());
        assert!(!SemanticsVariant::C.bitwise_shift_amount_is_int());
        assert!(SemanticsVariant::D.bitwise_shift_amount_is_int());
        assert!(SemanticsVariant::E.bitwise_shift_amount_is_int());
        assert!(SemanticsVariant::F.bitwise_shift_amount_is_int());
        assert!(SemanticsVariant::G.bitwise_shift_amount_is_int());
    }

    #[test]
    fn default_and_latest_are_strict() {
        assert_eq!(SemanticsVariant::default(), SemanticsVariant::E);
        assert_eq!(SemanticsVariant::LATEST, SemanticsVariant::E);
        assert!(SemanticsVariant::default().cons_byte_string_strict());
    }

    fn ver(
        major: u32,
        minor: u32,
        patch: u32,
    ) -> (
        num_bigint::BigUint,
        num_bigint::BigUint,
        num_bigint::BigUint,
    ) {
        (major.into(), minor.into(), patch.into())
    }

    /// `defaultCaserBuiltinFor` (plutus 1.71.0.0 `Eval.hs` L144-148), every
    /// branch in both directions of each boundary.
    #[test]
    fn caser_for_program_matches_default_caser_builtin_for() {
        // Below vanRossemPV: unavailable whatever the program version.
        for pv in [5u32, 9, 10] {
            for v in [ver(1, 0, 0), ver(1, 1, 0), ver(1, 2, 0), ver(2, 0, 0)] {
                assert_eq!(CaserBuiltin::for_program(pv, &v), CaserBuiltin::Unavailable);
            }
        }
        // vanRossemPV (Conway PV 11): never Data, even for a 1.2.0 program.
        for v in [
            ver(1, 0, 0),
            ver(1, 1, 0),
            ver(1, 2, 0),
            ver(1, 3, 0),
            ver(2, 0, 0),
        ] {
            assert_eq!(CaserBuiltin::for_program(11, &v), CaserBuiltin::NoData);
        }
        // dijkstraPV and later: Data only from program version 1.2.0.
        for pv in [12u32, 13] {
            assert_eq!(
                CaserBuiltin::for_program(pv, &ver(1, 0, 0)),
                CaserBuiltin::NoData
            );
            assert_eq!(
                CaserBuiltin::for_program(pv, &ver(1, 1, 0)),
                CaserBuiltin::NoData
            );
            assert_eq!(
                CaserBuiltin::for_program(pv, &ver(1, 1, 99)),
                CaserBuiltin::NoData
            );
            assert_eq!(
                CaserBuiltin::for_program(pv, &ver(0, 9, 9)),
                CaserBuiltin::NoData
            );
            assert_eq!(
                CaserBuiltin::for_program(pv, &ver(1, 2, 0)),
                CaserBuiltin::Full
            );
            assert_eq!(
                CaserBuiltin::for_program(pv, &ver(1, 2, 1)),
                CaserBuiltin::Full
            );
            assert_eq!(
                CaserBuiltin::for_program(pv, &ver(2, 0, 0)),
                CaserBuiltin::Full
            );
        }
        // Both sides of each boundary, written as (pv, version, expected).
        // The version comparison is component-wise and numeric
        // (`Version.hs` L54-56), not textual: 1.10.0 > 1.2.0 and
        // 1.1.10 < 1.2.0, so neither a string comparison nor a
        // single-component check passes this table.
        use CaserBuiltin::{Full, NoData, Unavailable};
        for (pv, v, want) in [
            (10, ver(1, 2, 0), Unavailable),
            (11, ver(1, 2, 0), NoData),
            (11, ver(1, 1, 0), NoData),
            (12, ver(1, 1, 0), NoData),
            (12, ver(1, 2, 0), Full),
            (12, ver(1, 1, 10), NoData),
            (12, ver(1, 1, u32::MAX), NoData),
            (12, ver(1, 10, 0), Full),
            (12, ver(1, 20, 0), Full),
            (12, ver(0, 99, 99), NoData),
            (12, ver(0, u32::MAX, u32::MAX), NoData),
            (12, ver(2, 0, 0), Full),
            (12, ver(10, 0, 0), Full),
            (u32::MAX, ver(1, 2, 0), Full),
            (u32::MAX, ver(1, 1, 0), NoData),
            (0, ver(1, 2, 0), Unavailable),
        ] {
            assert_eq!(CaserBuiltin::for_program(pv, &v), want, "pv={pv} v={v:?}");
        }
        // Components beyond any machine integer (Haskell `Natural`).
        let huge = num_bigint::BigUint::from(u128::MAX) * 3u8;
        assert_eq!(
            CaserBuiltin::for_program(12, &(1u32.into(), huge.clone(), num_bigint::BigUint::ZERO)),
            Full
        );
        assert_eq!(
            CaserBuiltin::for_program(12, &(1u32.into(), 1u32.into(), huge)),
            NoData
        );

        assert!(!CaserBuiltin::Unavailable.case_on_constant_available());
        assert!(CaserBuiltin::NoData.case_on_constant_available());
        assert!(!CaserBuiltin::NoData.case_on_data_available());
        assert!(CaserBuiltin::Full.case_on_data_available());
    }
}
