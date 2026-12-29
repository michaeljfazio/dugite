//! Term-level flat codec (UPLC-2 part 2).
//!
//! Encodes and decodes a [`Term`] / [`Constant`] / [`Program`] to the
//! flat wire format. The encoding rules are the *normative* Haskell
//! `IntersectMBO/plutus:plutus-core/untyped-plutus-core/.../Flat.hs`
//! `encodeTerm` / `decodeTerm` / `encode (Some (ValueOf uni))`.
//!
//! ## Term tags (4 bits, MSB-first)
//!
//! | Tag | Constructor | Wire form (`ann` always omitted: `()` = 0 bits)          |
//! |-----|-------------|-----------------------------------------------------------|
//! | 0   | Var         | `tag` + varint(`db_index`)                                |
//! | 1   | Delay       | `tag` + term                                              |
//! | 2   | Lam         | `tag` + 0-bit binder + term                               |
//! | 3   | App         | `tag` + term + term                                       |
//! | 4   | Constant    | `tag` + universe-tag list + value bytes                   |
//! | 5   | Force       | `tag` + term                                              |
//! | 6   | Error       | `tag`                                                     |
//! | 7   | Builtin     | `tag` + 7-bit builtin id                                  |
//! | 8   | Constr      | `tag` + varint(`constr_tag`) + cons-list(term) (v1.1.0+)  |
//! | 9   | Case        | `tag` + term + cons-list(term) (v1.1.0+)                  |
//!
//! ## Constant universe-tag list (4-bit cons-prefixed)
//!
//! The flat constant encoding is a cons-bit-prefixed list of 4-bit
//! universe tags followed by the encoded value(s). Single-atom tags
//! we currently support:
//!
//! | Tag | Universe                | Value encoding                          |
//! |-----|-------------------------|-----------------------------------------|
//! | 0   | Integer                 | zig-zag varint (arbitrary precision)    |
//! | 1   | ByteString              | filler-aligned chunked byte string      |
//! | 2   | String                  | byte string of UTF-8 bytes              |
//! | 3   | Unit                    | (no bits)                               |
//! | 4   | Bool                    | 1 bit                                   |
//!
//! Compound tags (5=List, 6=Pair, 12=Array) use the Apply connector (7)
//! and are fully supported, as are the atomic tags 8=Data and 13=Value.
//! BLS atomic tags (9/10/11) are not wired for the flat constant payload
//! (BLS constants do not appear in flat-encoded scripts).
//!
//! ## Defensive properties
//!
//! - **Depth-bounded recursion** via an explicit [`FLAT_MAX_DEPTH`]
//!   counter on every term recursion.
//! - **No `unwrap` / `panic!`** on adversarial bytes — every error
//!   surfaces as [`UplcError::FlatDecode`].
//! - **Unknown term tags** (10..=15) and unknown universe tags
//!   (14..=15) return typed errors.
//! - **Pre-allocations clamped** via `safe_alloc_capacity` against the
//!   remaining bit budget of the input.

use super::bits::{BitReader, BitWriter};
use super::{FlatResult, FLAT_MAX_DEPTH};
use crate::data::Data;
use crate::redeemer_resolve::ScriptLanguage;
use crate::term::{BuiltinId, ConstBox, Constant, Term, TypeTag};

use crate::UplcError;
use std::rc::Rc;

use num_bigint::{BigInt, Sign};

/// Width of the term-constructor tag, in bits. Matches the Haskell
/// `termTagWidth = 4`.
const TERM_TAG_WIDTH: u8 = 4;

/// Width of the builtin discriminant, in bits. Matches the Haskell
/// `builtinTagWidth = 7`.
const BUILTIN_TAG_WIDTH: u8 = 7;

/// Width of an atomic universe-tag, in bits.
const CONST_TAG_WIDTH: u8 = 4;

/// PLC core version at which `Constr`/`Case` term syntax was introduced.
/// Mirrors Haskell `plcVersion110`, which gates `decodeTerm`'s tag-8/9
/// handlers: `unless (version >= plcVersion110) $ fail "'constr' is not
/// allowed before version 1.1.0"` (`UntypedPlutusCore/Core/Instance/Flat.hs`).
///
/// A function rather than a `const` because the version triple is
/// `BigUint`-typed (#842 residual) and `BigUint::from` isn't `const fn`.
fn plc_version_1_1_0() -> (
    num_bigint::BigUint,
    num_bigint::BigUint,
    num_bigint::BigUint,
) {
    (
        num_bigint::BigUint::from(1u8),
        num_bigint::BigUint::from(1u8),
        num_bigint::BigUint::ZERO,
    )
}

/// First protocol version at which `maxBoundsByPV` applies — the van Rossem
/// intra-era hard fork (`vanRossemPV = MajorProtocolVersion 11` in
/// `PlutusLedgerApi.Common.ProtocolVersions`). Below this PV both bounds are
/// `maxBound`, i.e. no limit at all.
pub(crate) const VAN_ROSSEM_PV: u32 = 11;

/// Cap on a `Constr`'s NUMBER OF FIELDS once `maxBoundsByPV` is active
/// (PV >= 11) — `MaxBounds { mbConstr = 1024 }`.
///
/// This bounds the field count, NOT the tag. `UntypedPlutusCore.Core.Instance.
/// Flat.decodeTerm` applies the predicate to `length fields`:
///
/// ```haskell
/// handleTerm 8 = do
///   unless (version >= PLC.plcVersion110) $ fail ...
///   Constr
///     <$> decode          -- annotation
///     <*> decode          -- the tag: a Word64, NEVER bounded
///     <*> ( do
///             fields <- decodeListWith go
///             case constrPred (length fields) of
///               Nothing -> pure fields
///               Just e -> fail e
///         )
/// ```
///
/// and `SerialisedScript.scriptCBORDecoder` supplies
/// `checkConstr n | n <= maxBoundConstr = Nothing | otherwise = Just $
/// "constr with " ++ show n ++ " fields is not available in protocol version" …`.
///
/// Bounding the tag instead would diverge from consensus in BOTH directions:
/// a valid script with tag > 1024 would be falsely rejected (halting chain
/// advance, cf. issue #898), and a script with > 1024 fields would be falsely
/// accepted (forking away from the network).
const MAX_CONSTR_FIELDS: usize = 1024;

/// Cap on a constant's TYPE size once `maxBoundsByPV` is active (PV >= 11) —
/// `MaxBounds { mbHeader = 32 }`.
///
/// `SerialisedScript.scriptCBORDecoder` supplies
/// `checkConstant (Some (ValueOf uni _)) | defaultUniSize uni <= maxBoundHeader
/// = Nothing | otherwise = Just $ "Constant of type … is not available in
/// protocol version …"`, and `PlutusCore.Default.Universe` defines
///
/// ```haskell
/// defaultUniSize :: forall k (a :: k). DefaultUni (Esc a) -> Int
/// defaultUniSize = \case
///   DefaultUniApply uniF uniA -> defaultUniSize uniF + defaultUniSize uniA + 1
///   _ -> 1
/// ```
///
/// That recurrence is exactly the flat universe-tag ATOM COUNT (`encodeUni
/// (DefaultUniApply f a) = 7 : encodeUni f ++ encodeUni a`, base types being a
/// single atom), so this bound is equivalently "at most 32 universe-tag atoms".
/// See [`uni_size`].
const MAX_CONSTANT_UNI_SIZE: usize = 32;

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Decode a single [`Term`] from a flat bit stream, with no protocol-version
/// bound on a constant's type (see [`decode_term_for_pv`]).
pub fn decode_term(r: &mut BitReader<'_>) -> FlatResult<Term> {
    decode_term_for_pv(r, None)
}

/// Decode a single [`Term`] as plutus' `scriptCBORDecoder` does for `major_pv`:
/// from protocol version 11 a constant whose type is larger than
/// `mbHeader = 32` is refused as soon as its TYPE has been read, BEFORE its
/// value is decoded.
///
/// `IntersectMBO/plutus` @ `1.71.0.0`,
/// `UntypedPlutusCore/Core/Instance/Flat.hs` L148-155 (`handleTerm 4`):
///
/// ```haskell
/// SomeTypeIn (Kinded uni) <- decodeKindedUniFlat @uni
/// case checkStar uni of
///   Just Refl ->
///     case constantPred (SomeTypeIn uni) of
///       Nothing -> Constant ann . Some . ValueOf uni <$> decodeValue uni
///       Just e -> fail e
/// ```
///
/// The order matters for cost: the value of a constant of an unbounded type
/// can be far larger than its encoding (a list of deeply nested pairs), so
/// the bound has to stop the decode before the value is built, not after.
/// `None` applies no bound (below PV11 `maxBoundsByPV` is `maxBound`).
pub fn decode_term_for_pv(r: &mut BitReader<'_>, major_pv: Option<u32>) -> FlatResult<Term> {
    let _intern = InternScope::open();
    let _pv = PvScope::set(major_pv);
    decode_term_depth(r, 0)
}

/// Encode a [`Term`] into a [`BitWriter`].
pub fn encode_term(w: &mut BitWriter, t: &Term) -> FlatResult<()> {
    encode_term_depth(w, t, 0)
}

/// Decode a [`Constant`] from a flat bit stream.
pub fn decode_constant(r: &mut BitReader<'_>) -> FlatResult<Constant> {
    let _intern = InternScope::open();
    decode_constant_in_scope(r)
}

/// Read a constant's type, apply the protocol-version bound to it, then read
/// its value (the order of `handleTerm 4`).
fn decode_constant_in_scope(r: &mut BitReader<'_>) -> FlatResult<Constant> {
    let type_tag = decode_type_tag(r)?;
    if let Some(major_pv) = DECODE_PV.with(|c| c.get()) {
        if major_pv >= VAN_ROSSEM_PV {
            let size = uni_size(&type_tag);
            if size > MAX_CONSTANT_UNI_SIZE {
                return Err(UplcError::FlatDecode(format!(
                    "constant of type size {size} is not available in protocol \
                     version {major_pv} (maximum {MAX_CONSTANT_UNI_SIZE} from \
                     protocol version {VAN_ROSSEM_PV})"
                )));
            }
        }
    }
    decode_constant_value(r, &type_tag)
}

thread_local! {
    /// The protocol version of the decode in progress, if the caller gave one.
    static DECODE_PV: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

/// Sets [`DECODE_PV`] for one decode and restores the previous value.
struct PvScope(Option<u32>);

impl PvScope {
    fn set(major_pv: Option<u32>) -> PvScope {
        PvScope(DECODE_PV.with(|c| c.replace(major_pv)))
    }
}

impl Drop for PvScope {
    fn drop(&mut self) {
        DECODE_PV.with(|c| c.set(self.0));
    }
}

/// Encode a [`Constant`] into a [`BitWriter`].
///
/// NOT stack-safe for a deeply nested value: the value is encoded by recursion
/// (`encode_constant_value`), one frame per nesting level. The node only
/// DECODES scripts (every decode path is guarded against depth); encoding is
/// for building scripts in tools and tests, which run it on a large stack.
pub fn encode_constant(w: &mut BitWriter, c: &Constant) -> FlatResult<()> {
    let tag = constant_type_tag(c)?;
    encode_type_tag(w, &tag)?;
    encode_constant_value(w, c)
}

// ---------------------------------------------------------------------------
// Availability / version validation (issue #821)
// ---------------------------------------------------------------------------
//
// Haskell enforces builtin-availability, the `constr`/`case` PLC-1.1.0
// syntax gate, and the `Constr` tag bound at *deserialisation* time, as
// part of the flat decode itself (`scriptCBORDecoder`'s `decodeProgram
// checkConstant checkBuiltin checkConstr`, `UntypedPlutusCore/Core/
// Instance/Flat.hs`) — an ill-formed script never reaches evaluation
// (phase-1 failure).
//
// dugite's `decode_term`/`Program::from_flat` above are a **pure function
// of the script bytes only** — they know nothing about which ledger
// language or protocol version the script is being evaluated under — and
// the decoded `Program` is memoized by raw bytes in
// `crate::eval_redeemer::SCRIPT_DECODE_CACHE`. Folding a (language,
// major_pv)-dependent accept/reject decision into that decode (or its
// cache) would be wrong: byte-identical flat bytes can be well-formed
// under one (language, pv) and ill-formed under another (e.g. a script
// referencing `bls12_381_G1_add` decodes to the same `Term` tree
// regardless of context, but is only *available* to a PlutusV1 script
// from protocol version 11 onward). So this validation runs as a
// SEPARATE pass over the already-decoded term tree, unconditionally,
// every time a `Program` — cache hit or not — is about to be evaluated.
// See `crate::eval_redeemer::eval_resolved_redeemer`, the call site.
//
// A single generic `UplcError::FlatDecode` covers all three sub-gates,
// matching Haskell's own granularity: builtin-unavailability, the constr
// field-count bound, and the constant-universe-header bound (both from
// PV11, `maxBoundsByPV` in plutus 1.71.0.0; the header bound is checked
// again at decode time, see [`decode_constant_in_scope`]) all
// surface as the same generic `CBORDeserialiseError (OtherReason msg)`
// there too — only ledger-language-unavailability gets a typed
// constructor (`LedgerLanguageNotAvailableError`), which this crate has
// no need to distinguish from the rest given `PhaseTwoError::
// ScriptEvaluationFailed` is itself a single opaque variant.

/// Validate a decoded program's term tree against the availability rules
/// for `(language, major_pv)`. Call this once per evaluation attempt,
/// after `decode_script_bytes` returns — regardless of whether the
/// `Program` came from the decode cache or was freshly decoded (see the
/// module-level note above for why this cannot be folded into the cache).
///
/// Checks (in Haskell terms):
/// 1. Every `Builtin` reference is available for `(language, major_pv)`
///    (`builtinsAvailableIn`, see [`BuiltinId::is_available_in`]).
/// 2. `Constr`/`Case` term nodes require the program's declared version to
///    be `>= 1.1.0` (`decodeTerm`'s `plcVersion110` check). The *textual*
///    parser already enforces this (`syn/parser.rs`); this is the flat
///    (consensus) path's equivalent.
/// 3. From protocol version 11 (`vanRossemPV`), a `Constr`'s FIELD COUNT is
///    bounded at 1024 (`maxBoundsByPV`'s `mbConstr`). The tag is unbounded —
///    see [`MAX_CONSTR_FIELDS`].
/// 4. The program's declared version is in `plcVersionsAvailableIn language
///    major_pv` (`mkTermToEvaluate`, see [`validate_plc_version_available`]).
///    Unlike 1-3 this is an evaluation-time check in Haskell too.
pub fn validate_program_availability(
    term: &Term,
    version: &(
        num_bigint::BigUint,
        num_bigint::BigUint,
        num_bigint::BigUint,
    ),
    language: ScriptLanguage,
    major_pv: u32,
) -> FlatResult<()> {
    validate_program_decoder_rules(term, version, language, major_pv)?;
    // Last, as in Haskell: the decoder's checks above run at deserialisation,
    // the program-version check only afterwards, in `mkTermToEvaluate`.
    validate_plc_version_available(version, language, major_pv)
}

/// Only the rules plutus applies while DESERIALISING a script
/// (`scriptCBORDecoder`, `PlutusLedgerApi/Common/SerialisedScript.hs`): the
/// constant-type size bound (`checkConstant`), builtin availability
/// (`checkBuiltin`), the `constr` field-count bound (`checkConstr`) and the
/// `constr`/`case` needs-1.1.0 rule. It does NOT check that the declared
/// program version is in `plcVersionsAvailableIn` — that is
/// [`validate_plc_version_available`], run by `mkTermToEvaluate` in phase 2.
///
/// This is what the ledger's phase-1 `validScript` (`isValidPlutus` →
/// `deserialiseScript`) runs, so a script with a disallowed program version
/// is still well-formed there.
pub fn validate_program_decoder_rules(
    term: &Term,
    version: &(
        num_bigint::BigUint,
        num_bigint::BigUint,
        num_bigint::BigUint,
    ),
    language: ScriptLanguage,
    major_pv: u32,
) -> FlatResult<()> {
    let version_1_1_0_or_later = version >= &plc_version_1_1_0();
    validate_term_depth(term, language, major_pv, version_1_1_0_or_later, 0)
}

/// A protocol major version and the Plutus Core program versions
/// (`major.minor.patch`) a ledger language gains at it.
type PlcVersionsIntroduced = (u32, &'static [(u8, u8, u8)]);

/// The Plutus Core program versions each ledger language gains at each
/// protocol major version — Haskell `plcVersionsIntroducedIn`.
///
/// `IntersectMBO/plutus` @ `1.71.0.0` (cardano-node 11.2.x, the version dugite
/// matches; the table below is unchanged from `1.70.0.0` for every protocol
/// version up to 11),
/// `plutus-ledger-api/src/PlutusLedgerApi/Common/Versions.hs` L362-382:
///
/// ```haskell
/// PlutusV1 -> [ (alonzoPV, [plcVersion100]), (vanRossemPV, [plcVersion110]) ]
/// PlutusV2 -> [ (vasilPV,  [plcVersion100]), (vanRossemPV, [plcVersion110]) ]
/// PlutusV3 -> [ (changPV,  [plcVersion100, plcVersion110]) ]
/// PlutusV4 -> [ (dijkstraPV, [plcVersion100, plcVersion110]) ]
/// ```
///
/// with alonzo = 5, vasil = 7, chang = 9, vanRossem = 11, dijkstra = 12
/// (`ProtocolVersions.hs`).
///
/// Not yet followed: plutus `1.71.0.0` (pre-release cardano-node 11.2.x) adds
/// `(dijkstraPV, [plcVersion120])` to every language. The machine side of
/// 1.2.0 that cardano-node runs, `case` on Data under `defaultCaserBuiltinFor`
/// (`Eval.hs` L144-148), is implemented as
/// [`crate::builtin::semantics::CaserBuiltin`]; the version stays unavailable
/// here until dugite implements the Dijkstra protocol version (12) it belongs to.
const fn plc_versions_introduced_in(language: ScriptLanguage) -> &'static [PlcVersionsIntroduced] {
    const V100: (u8, u8, u8) = (1, 0, 0);
    const V110: (u8, u8, u8) = (1, 1, 0);
    match language {
        ScriptLanguage::PlutusV1 => &[(5, &[V100]), (11, &[V110])],
        ScriptLanguage::PlutusV2 => &[(7, &[V100]), (11, &[V110])],
        ScriptLanguage::PlutusV3 => &[(9, &[V100, V110])],
        ScriptLanguage::PlutusV4 => &[(12, &[V100, V110])],
    }
}

/// Whether a program declaring `version` may run as `language` at `major_pv`
/// — Haskell `v \`Set.member\` plcVersionsAvailableIn ll pv`, where
/// `plcVersionsAvailableIn = collectUpTo . plcVersionsIntroducedIn` is the
/// union of every entry introduced at a protocol version `<= major_pv`.
/// Membership is of the exact triple: `1.0.1` and `2.0.0` are never available.
pub fn plc_version_available_in(
    version: &(
        num_bigint::BigUint,
        num_bigint::BigUint,
        num_bigint::BigUint,
    ),
    language: ScriptLanguage,
    major_pv: u32,
) -> bool {
    plc_versions_introduced_in(language)
        .iter()
        .filter(|(introduced, _)| *introduced <= major_pv)
        .flat_map(|(_, versions)| versions.iter())
        .any(|&(a, b, c)| {
            version.0 == num_bigint::BigUint::from(a)
                && version.1 == num_bigint::BigUint::from(b)
                && version.2 == num_bigint::BigUint::from(c)
        })
}

/// Reject a program whose declared Plutus Core version is not available for
/// its ledger language at `major_pv`.
///
/// `IntersectMBO/plutus` @ `1.71.0.0` (cardano-node 11.2.x),
/// `plutus-ledger-api/src/PlutusLedgerApi/Common/Eval.hs` L123-127
/// (`mkTermToEvaluate`; the same check at `1.63.0.0`, `1.70.0.0`, `1.72.0.0`):
///
/// ```haskell
/// -- check that the Plutus Core language version is available
/// -- See Note [Checking the Plutus Core language version]
/// unless (v `Set.member` plcVersionsAvailableIn ll pv) $
///   throwing _ScriptDecodeError $
///     PlutusCoreLanguageNotAvailableError v ll pv
/// ```
///
/// The Note says: "this check has been in `mkTermToEvaluate`, which makes it a
/// phase 2 failure". `deserialiseScript` (the phase-1 `validScript` path) never
/// reads the version, so a script with a disallowed version is well-formed:
/// cardano-ledger turns the `Left` into a script failure
/// (`runPlutusScriptWithLogs` → `explainPlutusEvaluationError`), which rejects
/// an `is_valid = true` transaction (`ValidationTagMismatch …
/// FailedUnexpectedly`) and is the legitimate outcome of an `is_valid = false`
/// one. In dugite the `FlatDecode` error below becomes
/// `PhaseTwoError::ScriptEvaluationFailed`, the same phase-2 class.
pub fn validate_plc_version_available(
    version: &(
        num_bigint::BigUint,
        num_bigint::BigUint,
        num_bigint::BigUint,
    ),
    language: ScriptLanguage,
    major_pv: u32,
) -> FlatResult<()> {
    if plc_version_available_in(version, language, major_pv) {
        Ok(())
    } else {
        Err(UplcError::FlatDecode(format!(
            "Plutus Core language version {}.{}.{} is not available for ledger language \
             {language:?} at protocol version {major_pv}",
            version.0, version.1, version.2
        )))
    }
}

/// The protocol MAJOR version at which each ledger Plutus language became
/// available — Haskell `ledgerLanguageIntroducedIn`:
/// PlutusV1 → Alonzo (5), PlutusV2 → Babbage/Vasil (7), PlutusV3 → Conway/Chang (9),
/// PlutusV4 → Dijkstra (12).
/// (Matches dugite-ledger's own reference-script PV gate in `validation/scripts.rs`.)
///
/// PlutusV4: `IntersectMBO/cardano-ledger` @
/// `4849c13d6f70e5ab46add9af6e0ec5c537b61f69`,
/// `libs/cardano-ledger-core/.../Language.hs` `guardPlutus`:
/// `PlutusV4 -> natVersion @12`.
pub fn ledger_language_introduced_in(language: ScriptLanguage) -> u32 {
    match language {
        ScriptLanguage::PlutusV1 => 5,
        ScriptLanguage::PlutusV2 => 7,
        ScriptLanguage::PlutusV3 => 9,
        ScriptLanguage::PlutusV4 => 12,
    }
}

/// Reject a script whose ledger language is not yet available at `major_pv`,
/// mirroring Haskell's `ledgerLanguageIntroducedIn ll <= pv` check, which runs
/// BEFORE the flat blob is decoded. Emits a typed, adversary-reachable
/// `FlatDecode` rejection (never an internal error). See issue #860.1.
pub fn validate_ledger_language_available(
    language: ScriptLanguage,
    major_pv: u32,
) -> FlatResult<()> {
    let introduced = ledger_language_introduced_in(language);
    if major_pv < introduced {
        Err(UplcError::FlatDecode(format!(
            "ledger language {language:?} is not available at protocol version {major_pv} \
             (introduced in protocol major {introduced})"
        )))
    } else {
        Ok(())
    }
}

fn validate_term_depth(
    term: &Term,
    language: ScriptLanguage,
    major_pv: u32,
    version_1_1_0_or_later: bool,
    depth: usize,
) -> FlatResult<()> {
    if depth > FLAT_MAX_DEPTH {
        return Err(UplcError::FlatDecode(format!(
            "term depth limit exceeded ({FLAT_MAX_DEPTH})"
        )));
    }
    // Mirrors `decode_term_depth`'s stack-growth guard above: the term
    // tree we're walking here already decoded successfully (so its depth
    // is already <= FLAT_MAX_DEPTH), but a plain recursive walk without
    // `stacker::maybe_grow` would re-introduce the same stack-overflow
    // risk on deeply-nested (but otherwise valid) real-world validators.
    stacker::maybe_grow(128 * 1024, 1024 * 1024, || {
        validate_term_inner(term, language, major_pv, version_1_1_0_or_later, depth)
    })
}

fn validate_term_inner(
    term: &Term,
    language: ScriptLanguage,
    major_pv: u32,
    version_1_1_0_or_later: bool,
    depth: usize,
) -> FlatResult<()> {
    match term {
        Term::Var(_) | Term::Error => Ok(()),
        Term::Const(c) => {
            // van Rossem `mbHeader`: reject constants whose TYPE tree exceeds
            // 32 (`checkConstant`/`defaultUniSize`). Unbounded before PV11.
            if major_pv >= VAN_ROSSEM_PV {
                let size = constant_uni_size(c);
                if size > MAX_CONSTANT_UNI_SIZE {
                    return Err(UplcError::FlatDecode(format!(
                        "constant of type size {size} is not available in protocol \
                         version {major_pv} (maximum {MAX_CONSTANT_UNI_SIZE} from \
                         protocol version {VAN_ROSSEM_PV})"
                    )));
                }
            }
            Ok(())
        }
        Term::Lam(body) | Term::Delay(body) | Term::Force(body) => {
            validate_term_depth(body, language, major_pv, version_1_1_0_or_later, depth + 1)
        }
        Term::App(fun, arg) => {
            validate_term_depth(fun, language, major_pv, version_1_1_0_or_later, depth + 1)?;
            validate_term_depth(arg, language, major_pv, version_1_1_0_or_later, depth + 1)
        }
        Term::Builtin(id) => {
            if id.is_available_in(language, major_pv) {
                Ok(())
            } else {
                Err(UplcError::FlatDecode(format!(
                    "builtin function {} is not available in language {:?} \
                     at and protocol version {major_pv}",
                    id.name(),
                    language
                )))
            }
        }
        // NB: the `Constr` tag is deliberately ignored — `maxBoundsByPV` bounds
        // the field count only (see `MAX_CONSTR_FIELDS`).
        Term::Constr { tag: _, args } => {
            if !version_1_1_0_or_later {
                return Err(UplcError::FlatDecode(
                    "'constr' is not allowed before version 1.1.0".into(),
                ));
            }
            if major_pv >= VAN_ROSSEM_PV && args.len() > MAX_CONSTR_FIELDS {
                return Err(UplcError::FlatDecode(format!(
                    "constr with {} fields is not available in protocol version \
                     {major_pv} (maximum {MAX_CONSTR_FIELDS} from protocol version \
                     {VAN_ROSSEM_PV})",
                    args.len()
                )));
            }
            for a in args {
                validate_term_depth(a, language, major_pv, version_1_1_0_or_later, depth + 1)?;
            }
            Ok(())
        }
        Term::Case {
            scrutinee,
            branches,
        } => {
            if !version_1_1_0_or_later {
                return Err(UplcError::FlatDecode(
                    "'case' is not allowed before version 1.1.0".into(),
                ));
            }
            validate_term_depth(
                scrutinee,
                language,
                major_pv,
                version_1_1_0_or_later,
                depth + 1,
            )?;
            for b in branches {
                validate_term_depth(b, language, major_pv, version_1_1_0_or_later, depth + 1)?;
            }
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// Term codec
// ---------------------------------------------------------------------------

fn decode_term_depth(r: &mut BitReader<'_>, depth: usize) -> FlatResult<Term> {
    if depth > FLAT_MAX_DEPTH {
        return Err(UplcError::FlatDecode(format!(
            "term depth limit exceeded ({FLAT_MAX_DEPTH})"
        )));
    }
    // Deeply-nested scripts (large DeFi validators can exceed 500 levels) can
    // overflow the OS thread stack under default nextest / tokio thread sizes.
    // `stacker::maybe_grow` transparently extends the stack when the remaining
    // guard zone falls below 128 KiB, so we never crash and never need to know
    // the script's actual depth. The depth counter above still guards against
    // adversarial inputs that try to exhaust the heap via unbounded allocation.
    stacker::maybe_grow(128 * 1024, 1024 * 1024, || decode_term_inner(r, depth))
}

fn decode_term_inner(r: &mut BitReader<'_>, depth: usize) -> FlatResult<Term> {
    let tag = r.read_bits8(TERM_TAG_WIDTH)?;
    match tag {
        0 => {
            // De Bruijn `Index` is a genuinely-bounded `Word64` in
            // Haskell (`PlutusCore.DeBruijn.Internal`) — use the strict
            // decode that rejects (rather than silently truncates) a
            // value beyond `u64::MAX` (issue #842).
            let idx = r.read_word64_strict()?;
            Ok(Term::Var(idx))
        }
        1 => {
            let body = decode_term_depth(r, depth + 1)?;
            Ok(Term::Delay(Rc::new(body)))
        }
        2 => {
            // Binder is encoded as zero bits for De Bruijn UPLC — see
            // `instance Flat (Binder DeBruijn)` in Haskell. Read
            // nothing and recurse straight into the body.
            let body = decode_term_depth(r, depth + 1)?;
            Ok(Term::Lam(Rc::new(body)))
        }
        3 => {
            let fun = decode_term_depth(r, depth + 1)?;
            let arg = decode_term_depth(r, depth + 1)?;
            Ok(Term::App(Rc::new(fun), Rc::new(arg)))
        }
        4 => {
            let c = decode_constant_in_scope(r)?;
            Ok(Term::Const(c))
        }
        5 => {
            let body = decode_term_depth(r, depth + 1)?;
            Ok(Term::Force(Rc::new(body)))
        }
        6 => Ok(Term::Error),
        7 => {
            let raw = r.read_bits8(BUILTIN_TAG_WIDTH)?;
            // `from_u8` covers the full builtin table (0..=100) and rejects
            // anything above it with a typed error rather than wrapping or
            // panicking — pinned by `term::tests::from_u8_round_trip_full_table`.
            let id = BuiltinId::from_u8(raw)?;
            Ok(Term::Builtin(id))
        }
        8 => {
            // Constr: varint(tag) + cons-list(term).  Matches Haskell
            // `encodeTerm (Constr _ i ts) = encodeTermTag 8 <> encode i
            //                                              <> encodeListWith encode ts`.
            // `Constr`'s tag is a genuinely-bounded `Word64` in Haskell
            // (`UntypedPlutusCore.Core.Type`) — same strict decode as
            // the De Bruijn index above (issue #842).
            let ctag = r.read_word64_strict()?;
            let args = decode_term_list(r, depth + 1)?;
            Ok(Term::Constr { tag: ctag, args })
        }
        9 => {
            // Case: scrutinee (term) + cons-list(term) branches.  Matches
            // Haskell `encodeTerm (Case _ t ts) = encodeTermTag 9
            //                                    <> encode t <> encodeListWith encode ts`.
            let scrutinee = decode_term_depth(r, depth + 1)?;
            let branches = decode_term_list(r, depth + 1)?;
            Ok(Term::Case {
                scrutinee: Rc::new(scrutinee),
                branches,
            })
        }
        _ => Err(UplcError::FlatDecode(format!(
            "unknown term tag {tag:#06b}"
        ))),
    }
}

/// Decode a `Flat`-encoded cons-list of terms.  Each element is prefixed
/// by a `1` continuation bit; a `0` terminates the list.  Mirrors
/// Haskell `decodeListWith decode`.
fn decode_term_list(r: &mut BitReader<'_>, depth: usize) -> FlatResult<Vec<Rc<Term>>> {
    let mut out = Vec::new();
    while r.read_bit()? {
        out.push(Rc::new(decode_term_depth(r, depth)?));
    }
    Ok(out)
}

fn encode_term_depth(w: &mut BitWriter, t: &Term, depth: usize) -> FlatResult<()> {
    if depth > FLAT_MAX_DEPTH {
        return Err(UplcError::Encode(format!(
            "term depth limit exceeded ({FLAT_MAX_DEPTH})"
        )));
    }
    // As decoding: any depth up to the limit fits on any stack.
    stacker::maybe_grow(128 * 1024, 1024 * 1024, || encode_term_inner(w, t, depth))
}

fn encode_term_inner(w: &mut BitWriter, t: &Term, depth: usize) -> FlatResult<()> {
    match t {
        Term::Var(i) => {
            w.write_bits8(0, TERM_TAG_WIDTH)?;
            w.write_natural_u64(*i)?;
        }
        Term::Delay(body) => {
            w.write_bits8(1, TERM_TAG_WIDTH)?;
            encode_term_depth(w, body, depth + 1)?;
        }
        Term::Lam(body) => {
            w.write_bits8(2, TERM_TAG_WIDTH)?;
            // Binder is zero bits for De Bruijn UPLC.
            encode_term_depth(w, body, depth + 1)?;
        }
        Term::App(fun, arg) => {
            w.write_bits8(3, TERM_TAG_WIDTH)?;
            encode_term_depth(w, fun, depth + 1)?;
            encode_term_depth(w, arg, depth + 1)?;
        }
        Term::Const(c) => {
            w.write_bits8(4, TERM_TAG_WIDTH)?;
            encode_constant(w, c)?;
        }
        Term::Force(body) => {
            w.write_bits8(5, TERM_TAG_WIDTH)?;
            encode_term_depth(w, body, depth + 1)?;
        }
        Term::Error => {
            w.write_bits8(6, TERM_TAG_WIDTH)?;
        }
        Term::Builtin(id) => {
            w.write_bits8(7, TERM_TAG_WIDTH)?;
            let raw = id.as_u8();
            if raw >= 128 {
                // 7-bit field overflow guard — should be unreachable
                // given the enum's largest discriminant is 87, but we
                // surface as a typed error rather than truncate.
                return Err(UplcError::Encode(format!(
                    "BuiltinId discriminant {raw} exceeds 7-bit wire field"
                )));
            }
            w.write_bits8(raw, BUILTIN_TAG_WIDTH)?;
        }
        Term::Constr { tag, args } => {
            w.write_bits8(8, TERM_TAG_WIDTH)?;
            w.write_natural_u64(*tag)?;
            encode_term_list(w, args, depth + 1)?;
        }
        Term::Case {
            scrutinee,
            branches,
        } => {
            w.write_bits8(9, TERM_TAG_WIDTH)?;
            encode_term_depth(w, scrutinee, depth + 1)?;
            encode_term_list(w, branches, depth + 1)?;
        }
    }
    Ok(())
}

/// Encode a slice of terms as a `Flat` cons-list (each element prefixed
/// by a `1` bit; terminator `0`).
fn encode_term_list(w: &mut BitWriter, terms: &[Rc<Term>], depth: usize) -> FlatResult<()> {
    for t in terms {
        w.write_bit(true);
        encode_term_depth(w, t, depth)?;
    }
    w.write_bit(false);
    Ok(())
}

// ---------------------------------------------------------------------------
// Constant codec — universe-tag list (full DefaultUni support)
// ---------------------------------------------------------------------------

/// Haskell `PlutusCore.Default.Universe.defaultUniSize`: the size of a
/// constant's type-application tree. Every base type counts 1, and each
/// application adds 1 for the `DefaultUniApply` node plus its operands.
///
/// `List(a)` = `Apply(ProtoList, a)` ⇒ `1 + 1 + size(a)`, and
/// `Pair(a,b)` = `Apply(Apply(ProtoPair, a), b)` ⇒ `1 + (1 + 1 + size(a)) + size(b)`.
/// `Array` is encoded as `Apply(ProtoArray, a)`, so it matches `List`.
pub fn uni_size(tag: &TypeTag) -> usize {
    // Iterative: below PV11 a constant's type can be as deep as the script
    // allows, so one native stack frame per level is not safe.
    let mut size = 0usize;
    let mut pending: Vec<&TypeTag> = vec![tag];
    while let Some(t) = pending.pop() {
        super::work::step();
        match t {
            // Apply(ProtoList, a) / Apply(ProtoArray, a)
            TypeTag::List(a) | TypeTag::Array(a) => {
                size += 2;
                pending.push(a);
            }
            // Apply(Apply(ProtoPair, a), b)
            TypeTag::Pair(a, b) => {
                size += 3;
                pending.push(a);
                pending.push(b);
            }
            _ => size += 1,
        }
    }
    size
}

/// [`uni_size`] of a constant's type, without building (cloning) the
/// [`TypeTag`] first: that clone is itself a recursive walk of the type.
pub fn constant_uni_size(c: &Constant) -> usize {
    match c {
        Constant::ProtoList { elem_type, .. } | Constant::Array { elem_type, .. } => {
            2 + uni_size(elem_type)
        }
        Constant::ProtoPair { a_type, b_type, .. } => 3 + uni_size(a_type) + uni_size(b_type),
        _ => 1,
    }
}

/// Read a flat-encoded cons-list of 4-bit universe-tag atoms and return
/// the full [`TypeTag`]. This is the authoritative type-tag decoder.
///
/// ## Haskell flat encoding for DefaultUni
///
/// The Plutus `DefaultUni` type is serialised as a *flat cons-list* of
/// 4-bit atom tags (each preceded by a `1` continuation bit; a `0` bit
/// terminates the list). The atom alphabet is:
///
/// | atom | constructor        | wire role                          |
/// |------|--------------------|------------------------------------|
/// |  0   | `DefaultUniInt`    | Integer                            |
/// |  1   | `DefaultUniBS`     | ByteString                         |
/// |  2   | `DefaultUniStr`    | String                             |
/// |  3   | `DefaultUniUnit`   | Unit                               |
/// |  4   | `DefaultUniBool`   | Bool                               |
/// |  5   | `DefaultUniProtoList` | type-constructor for List       |
/// |  6   | `DefaultUniProtoPair` | type-constructor for Pair       |
/// |  7   | `DefaultUniApply`  | type-application (connector)       |
/// |  8   | `DefaultUniData`   | Data (CBOR-encoded PlutusData)     |
/// |  9   | `DefaultUniBls12_381_G1_Element` | BLS12-381 G1        |
/// | 10   | `DefaultUniBls12_381_G2_Element` | BLS12-381 G2        |
/// | 11   | `DefaultUniBls12_381_MlResult`   | BLS12-381 MlResult |
/// | 12   | `DefaultUniProtoArray` | type-constructor for Array     |
/// | 13   | `DefaultUniValue`  | builtin multi-asset Value          |
///
/// Compound type atom sequences are a PRE-ORDER (root-first) serialisation of
/// the application tree, so the `Apply` atom (7) comes FIRST:
///
/// * `List(a)`   → `[1][7][1][5][…type-a…][0]`              (`Apply(ProtoList, a)`)
/// * `Array(a)`  → `[1][7][1][12][…type-a…][0]`             (`Apply(ProtoArray, a)`)
/// * `Pair(a,b)` → `[1][7][1][7][1][6][…a…][…b…][0]`        (`Apply(Apply(ProtoPair, a), b)`)
/// * `Data`      → `[1][8][0]`
///
/// The Apply atom (7) is the application node: reading it consumes two
/// sub-universes (function then argument). The higher-kinded constructors
/// `ProtoList` (5) / `ProtoPair` (6) are only valid as the function side of
/// an Apply.
///
/// Reference: `IntersectMBO/plutus`,
/// `plutus-core/plutus-core/src/PlutusCore/Default/Universe.hs`
/// (`encodeUni`: `DefaultUniApply f a = 7 : encodeUni f ++ encodeUni a`;
/// `withDecodedUni`).
fn decode_type_tag(r: &mut BitReader<'_>) -> FlatResult<TypeTag> {
    // Read the cons-list of atoms into a flat Vec.
    // Each element: 1-bit cons (must be 1), 4-bit atom; terminated by 0 bit.
    let atoms = read_atom_list(r)?;
    if atoms.is_empty() {
        return Err(UplcError::FlatDecode("empty universe-tag list".into()));
    }
    // Parse the atom sequence into a TypeTag.
    parse_type_from_atoms(&atoms)
}

/// Read the raw cons-list of 4-bit type atoms from the bit stream.
///
/// The list length is NOT bounded here, because plutus does not bound it below
/// protocol version 11. `IntersectMBO/plutus` @ `1.71.0.0`,
/// `plutus-core/plutus-core/src/PlutusCore/FlatInstances.hs` L128-135:
///
/// ```haskell
/// decodeKindedUniFlat :: Closed uni => Get (SomeTypeIn (Kinded uni))
/// decodeKindedUniFlat =
///   go . decodeKindedUni . map (fromIntegral :: Word8 -> Int)
///     =<< decodeListWith decodeConstant
/// ```
///
/// reads the whole list with no limit, and the only bound on the resulting type
/// is `checkConstant` (`defaultUniSize uni <= mbHeader`, `SerialisedScript.hs`
/// L205-211), where `maxBoundsByPV` (`Versions.hs` L397-402) is `maxBound`
/// below van Rossem (PV11) and `32` from it. That bound is applied after the
/// decode, by [`validate_term_depth`], for PV >= 11 only.
///
/// A fixed cap here (it was 64) refused, at every protocol version, a type
/// that cardano-node accepts at PV7-10.
///
/// No resource bound is needed to keep this loop safe: each iteration consumes
/// 5 bits (`1` + a 4-bit atom) and `read_bit`/`read_bits8` fail at the end of
/// the input, so the list is at most `input_bits / 5` atoms long and the input
/// is itself bounded by the script's CBOR bytestring, hence by the transaction
/// size limit. The atoms are parsed iteratively ([`parse_type_from_atoms`]) so
/// the length of the list cannot overflow the native stack either.
fn read_atom_list(r: &mut BitReader<'_>) -> FlatResult<Vec<u8>> {
    let mut atoms = Vec::new();
    while r.read_bit()? {
        atoms.push(r.read_bits8(CONST_TAG_WIDTH)?);
    }
    Ok(atoms)
}

/// Intermediate node while parsing the pre-order universe-tag atom list.
///
/// Mirrors Haskell `withDecodedUni` (PlutusCore.Default.Universe): the
/// `Apply` atom (7) is the ROOT of a compound type, and the higher-kinded
/// constructors `ProtoList` (5) / `ProtoPair` (6) only become a concrete
/// [`TypeTag`] once fully applied. `encodeUni` is a pre-order (root-first)
/// serialisation of the application tree, so `List a = Apply(ProtoList, a)`
/// encodes as `[7, 5, …a]` and `Pair a b = Apply(Apply(ProtoPair, a), b)`
/// encodes as `[7, 7, 6, …a, …b]` — the Apply tag(s) come FIRST.
enum UniNode {
    /// A fully-applied, concrete type.
    Complete(Rc<TypeTag>),
    /// `DefaultUniProtoList` — awaits one argument.
    ProtoList,
    /// `DefaultUniProtoArray` — awaits one argument.
    ProtoArray,
    /// `DefaultUniProtoPair` — awaits two arguments.
    ProtoPair,
    /// `DefaultUniProtoPair` applied to its first argument — awaits the second.
    ProtoPair1(Rc<TypeTag>),
}

/// Hash-consing table for the types of one decode. Equal subtrees become ONE
/// `Rc`, so a type is stored once per distinct shape and two equal types are
/// pointer-equal (`TypeTag::eq` and the builtins' type checks then answer in
/// O(1) instead of walking a type that can be tens of thousands of levels
/// deep). Keys are the node kind and the identities of the already-interned
/// children, so a lookup is O(1). This is an optimisation only: structural
/// equality is the fallback and the verdict never depends on it.
#[derive(Default)]
struct TypeInterner {
    table: std::collections::HashMap<(u8, usize, usize), Rc<TypeTag>>,
    /// Types whose value carries no information: `unit` and pairs of such.
    /// plutus builds the value of such a type once and shares it
    /// (`decodeDefaultUniValue`'s `compile`: `Pure`), keyed here by the
    /// interned pointer of the type.
    all_unit: std::collections::HashSet<usize>,
    /// The shared value of each all-unit type that has been decoded.
    all_unit_values: std::collections::HashMap<usize, ConstBox>,
}

impl TypeInterner {
    /// Empty the tables and free their memory. `HashMap::clear` keeps the
    /// capacity, so the thread would go on holding tables sized for the
    /// largest type it ever decoded.
    fn clear(&mut self) {
        *self = TypeInterner::default();
    }

    fn leaf(&mut self, kind: u8, t: TypeTag) -> Rc<TypeTag> {
        let is_unit = matches!(t, TypeTag::Unit);
        let rc = self
            .table
            .entry((kind, 0, 0))
            .or_insert_with(|| Rc::new(t))
            .clone();
        if is_unit {
            self.all_unit.insert(Rc::as_ptr(&rc) as usize);
        }
        rc
    }

    fn list(&mut self, elem: Rc<TypeTag>) -> Rc<TypeTag> {
        let key = (100, Rc::as_ptr(&elem) as usize, 0);
        self.table
            .entry(key)
            .or_insert_with(|| Rc::new(TypeTag::List(elem)))
            .clone()
    }

    fn array(&mut self, elem: Rc<TypeTag>) -> Rc<TypeTag> {
        let key = (101, Rc::as_ptr(&elem) as usize, 0);
        self.table
            .entry(key)
            .or_insert_with(|| Rc::new(TypeTag::Array(elem)))
            .clone()
    }

    fn pair(&mut self, a: Rc<TypeTag>, b: Rc<TypeTag>) -> Rc<TypeTag> {
        let key = (102, Rc::as_ptr(&a) as usize, Rc::as_ptr(&b) as usize);
        let both_unit = self.all_unit.contains(&key.1) && self.all_unit.contains(&key.2);
        let rc = self
            .table
            .entry(key)
            .or_insert_with(|| Rc::new(TypeTag::Pair(a, b)))
            .clone();
        if both_unit {
            self.all_unit.insert(Rc::as_ptr(&rc) as usize);
        }
        rc
    }
}

thread_local! {
    /// The interner of the outermost decode in progress on this thread, and
    /// how many decode entry points are open (the table is dropped when the
    /// outermost one returns, so it never outlives a decode).
    static TYPE_INTERNER: std::cell::RefCell<(usize, TypeInterner)> =
        std::cell::RefCell::new((0, TypeInterner::default()));
}

/// Keeps the type interner alive for the duration of one public decode.
struct InternScope;

impl InternScope {
    fn open() -> InternScope {
        TYPE_INTERNER.with(|c| c.borrow_mut().0 += 1);
        InternScope
    }
}

impl Drop for InternScope {
    fn drop(&mut self) {
        TYPE_INTERNER.with(|c| {
            let mut c = c.borrow_mut();
            c.0 = c.0.saturating_sub(1);
            if c.0 == 0 {
                c.1.clear();
            }
        });
    }
}

/// Apply `func` to `arg` — the `DefaultUniApply` node (Haskell `withApplicable`).
fn apply_uni_nodes(it: &mut TypeInterner, func: UniNode, arg: UniNode) -> FlatResult<UniNode> {
    let arg_tag = match arg {
        UniNode::Complete(t) => t,
        _ => {
            return Err(UplcError::FlatDecode(
                "universe-tag Apply argument is an unapplied type constructor".into(),
            ))
        }
    };
    Ok(match func {
        UniNode::ProtoList => UniNode::Complete(it.list(arg_tag)),
        UniNode::ProtoArray => UniNode::Complete(it.array(arg_tag)),
        UniNode::ProtoPair => UniNode::ProtoPair1(arg_tag),
        UniNode::ProtoPair1(first) => UniNode::Complete(it.pair(first, arg_tag)),
        UniNode::Complete(_) => {
            return Err(UplcError::FlatDecode(
                "universe-tag Apply of a fully-applied (non-constructor) type".into(),
            ))
        }
    })
}

/// Parse the pre-order atom list into one universe node, ITERATIVELY.
///
/// Mirrors Haskell `withDecodedUni`: an `Apply` (7) is the root of a compound
/// type and is followed by its function side then its argument side. The list
/// is scanned right to left with a value stack, which evaluates a prefix
/// expression without recursion: when `Apply` is reached, the function side's
/// node is on top of the stack and the argument side's node is below it.
///
/// The recursive form this replaces needed one native stack frame per nested
/// type level, which is harmless under a 64-atom cap but not once the type is
/// unbounded (below PV11 it can be as long as the transaction allows).
///
/// Accepts exactly the lists the recursive parser accepted: one well-formed
/// application tree and nothing else. A list with leftover atoms leaves more
/// than one node on the stack, and an `Apply` without two operands underflows
/// it.
fn parse_uni_from_atoms(it: &mut TypeInterner, atoms: &[u8]) -> FlatResult<UniNode> {
    let mut stack: Vec<UniNode> = Vec::new();
    for &atom in atoms.iter().rev() {
        super::work::step();
        let node = match atom {
            0 => UniNode::Complete(it.leaf(0, TypeTag::Integer)),
            1 => UniNode::Complete(it.leaf(1, TypeTag::ByteString)),
            2 => UniNode::Complete(it.leaf(2, TypeTag::String)),
            3 => UniNode::Complete(it.leaf(3, TypeTag::Unit)),
            4 => UniNode::Complete(it.leaf(4, TypeTag::Bool)),
            5 => UniNode::ProtoList,
            6 => UniNode::ProtoPair,
            7 => {
                let underflow =
                    || UplcError::FlatDecode("unexpected end of universe-tag atom list".into());
                let func = stack.pop().ok_or_else(underflow)?;
                let arg = stack.pop().ok_or_else(underflow)?;
                apply_uni_nodes(it, func, arg)?
            }
            8 => UniNode::Complete(it.leaf(8, TypeTag::Data)),
            9 => UniNode::Complete(it.leaf(9, TypeTag::Bls12_381G1Element)),
            10 => UniNode::Complete(it.leaf(10, TypeTag::Bls12_381G2Element)),
            11 => UniNode::Complete(it.leaf(11, TypeTag::Bls12_381MlResult)),
            // `withDecodedUni`: `12 -> k DefaultUniProtoArray`, `13 -> k DefaultUniValue`.
            // Neither is gated by protocol version or ledger language (see
            // `decode_value_payload` for the provenance).
            12 => UniNode::ProtoArray,
            13 => UniNode::Complete(it.leaf(13, TypeTag::Value)),
            _ => {
                return Err(UplcError::FlatDecode(format!(
                    "unknown universe tag atom {atom:#06b}"
                )))
            }
        };
        stack.push(node);
    }
    let node = stack
        .pop()
        .ok_or_else(|| UplcError::FlatDecode("empty universe-tag list".into()))?;
    if !stack.is_empty() {
        return Err(UplcError::FlatDecode(format!(
            "universe-tag list has {} leftover node(s) after parsing type",
            stack.len()
        )));
    }
    Ok(node)
}

/// Parse a single concrete [`TypeTag`] from the whole pre-order atom list. The
/// top-level node must be fully applied (an unapplied `ProtoList`/`ProtoPair`
/// is a malformed constant type) and nothing may follow it.
///
/// Equal subtrees are shared through the decode's interner.
pub(crate) fn parse_type_from_atoms(atoms: &[u8]) -> FlatResult<TypeTag> {
    let node = TYPE_INTERNER.with(|c| {
        let mut c = c.borrow_mut();
        let r = parse_uni_from_atoms(&mut c.1, atoms);
        // No decode entry point is open (a direct call): do not keep the table.
        if c.0 == 0 {
            c.1.clear();
        }
        r
    })?;
    match node {
        UniNode::Complete(t) => Ok((*t).clone()),
        _ => Err(UplcError::FlatDecode(
            "universe-tag list is an unapplied type constructor (List/Pair/Array without argument)"
                .into(),
        )),
    }
}

/// Encode a full [`TypeTag`] as a flat cons-list of 4-bit atoms.
///
/// The atom sequence for compound types is pre-order (Apply tag 7 first):
/// - `List(a)` → `[1-cons][7][1-cons][5][…atoms for a…][0-term]`
/// - `Pair(a,b)` → `[1-cons][7][1-cons][7][1-cons][6][…a atoms…][…b atoms…][0-term]`
/// - `Data` → `[1-cons][8][0-term]`
fn encode_type_tag(w: &mut BitWriter, t: &TypeTag) -> FlatResult<()> {
    // Collect all atoms for this type tag, then write them as a cons-list.
    let mut atoms: Vec<u8> = Vec::new();
    collect_type_atoms(t, &mut atoms)?;
    for &atom in &atoms {
        w.write_bit(true); // cons-bit: element follows
        w.write_bits8(atom, CONST_TAG_WIDTH)?;
    }
    w.write_bit(false); // list terminator
    Ok(())
}

/// Collect the flat 4-bit atom sequence for a type, in pre-order, iteratively
/// (a type can be as deep as the script allows; see [`read_atom_list`]).
pub(crate) fn collect_type_atoms(t: &TypeTag, atoms: &mut Vec<u8>) -> FlatResult<()> {
    let mut pending: Vec<&TypeTag> = vec![t];
    while let Some(t) = pending.pop() {
        super::work::step();
        match t {
            TypeTag::Integer => atoms.push(0),
            TypeTag::ByteString => atoms.push(1),
            TypeTag::String => atoms.push(2),
            TypeTag::Unit => atoms.push(3),
            TypeTag::Bool => atoms.push(4),
            TypeTag::List(elem) => {
                // List a = Apply(ProtoList, a) → pre-order [7, 5, …a].
                atoms.extend_from_slice(&[7, 5]);
                pending.push(elem);
            }
            TypeTag::Pair(a, b) => {
                // Pair a b = Apply(Apply(ProtoPair, a), b) → pre-order [7, 7, 6, …a, …b].
                atoms.extend_from_slice(&[7, 7, 6]);
                pending.push(b);
                pending.push(a);
            }
            TypeTag::Data => atoms.push(8),
            TypeTag::Bls12_381G1Element => atoms.push(9),
            TypeTag::Bls12_381G2Element => atoms.push(10),
            TypeTag::Bls12_381MlResult => atoms.push(11),
            TypeTag::Array(elem) => {
                // Array a = Apply(ProtoArray, a) → pre-order [7, 12, …a].
                atoms.extend_from_slice(&[7, 12]);
                pending.push(elem);
            }
            TypeTag::Value => atoms.push(13),
        }
    }
    Ok(())
}

fn constant_type_tag(c: &Constant) -> FlatResult<TypeTag> {
    match c {
        Constant::Integer(_) => Ok(TypeTag::Integer),
        Constant::ByteString(_) => Ok(TypeTag::ByteString),
        Constant::String(_) => Ok(TypeTag::String),
        Constant::Unit => Ok(TypeTag::Unit),
        Constant::Bool(_) => Ok(TypeTag::Bool),
        Constant::ProtoList { elem_type, .. } => Ok(TypeTag::List(Rc::new(elem_type.clone()))),
        Constant::ProtoPair { a_type, b_type, .. } => Ok(TypeTag::Pair(
            Rc::new(a_type.clone()),
            Rc::new(b_type.clone()),
        )),
        Constant::Data(_) => Ok(TypeTag::Data),
        Constant::Bls12_381G1Element(_) => Ok(TypeTag::Bls12_381G1Element),
        Constant::Bls12_381G2Element(_) => Ok(TypeTag::Bls12_381G2Element),
        Constant::Bls12_381MlResult(_) => Ok(TypeTag::Bls12_381MlResult),
        Constant::Array { elem_type, .. } => Ok(TypeTag::Array(Rc::new(elem_type.clone()))),
        Constant::Value(_) => Ok(TypeTag::Value),
    }
}

fn decode_constant_value(r: &mut BitReader<'_>, tag: &TypeTag) -> FlatResult<Constant> {
    // A list-of-list-of-... value recurses once per type level, and below PV11
    // the type is not bounded, so grow the stack as `decode_term_depth` does.
    stacker::maybe_grow(128 * 1024, 1024 * 1024, || {
        decode_constant_value_inner(r, tag)
    })
}

/// Whether `ty` (an interned type of the decode in progress) is all-unit:
/// `unit`, or a pair of all-unit types. Its value is a single point and
/// occupies no bits.
fn is_all_unit(ty: &Rc<TypeTag>) -> bool {
    TYPE_INTERNER.with(|c| c.borrow().1.all_unit.contains(&(Rc::as_ptr(ty) as usize)))
}

/// The value of an all-unit type, built ONCE per decode and shared.
///
/// plutus does the same: `PlutusCore/Default/Universe.hs` L167-186
/// (`decodeDefaultUniValue`, "sharing all-unit subtrees across values"),
/// where `compile DefaultUniUnit = pure ()` and `compile (DefaultUniPair a b)`
/// of two `Pure` sides is `Pure`, so a list of such pairs holds one value
/// however many elements it has. Without it a list of `n` elements of a
/// `d`-deep all-unit pair would cost `n * d` constructed nodes for only `n`
/// bits of input.
fn shared_unit_value(r: &mut BitReader<'_>, ty: &Rc<TypeTag>) -> FlatResult<ConstBox> {
    let key = Rc::as_ptr(ty) as usize;
    if let Some(b) = TYPE_INTERNER.with(|c| c.borrow().1.all_unit_values.get(&key).cloned()) {
        return Ok(b);
    }
    // Reads no bits, whatever the depth.
    let value = ConstBox::new(decode_constant_value(r, ty)?);
    TYPE_INTERNER.with(|c| c.borrow_mut().1.all_unit_values.insert(key, value.clone()));
    Ok(value)
}

/// One side of a pair: shared if its type is all-unit.
fn decode_pair_side(r: &mut BitReader<'_>, ty: &Rc<TypeTag>) -> FlatResult<ConstBox> {
    if is_all_unit(ty) {
        shared_unit_value(r, ty)
    } else {
        Ok(ConstBox::new(decode_constant_value(r, ty)?))
    }
}

/// The elements of a list or array: a 1 bit before each, a 0 bit to end.
/// Elements of an all-unit type are all the one shared value.
fn decode_elements(r: &mut BitReader<'_>, elem_type: &Rc<TypeTag>) -> FlatResult<Vec<Constant>> {
    let mut elements = Vec::new();
    if is_all_unit(elem_type) {
        let mut shared: Option<ConstBox> = None;
        while r.read_bit()? {
            super::work::step();
            if shared.is_none() {
                shared = Some(shared_unit_value(r, elem_type)?);
            }
            if let Some(v) = &shared {
                elements.push((**v).clone());
            }
        }
    } else {
        while r.read_bit()? {
            super::work::step();
            elements.push(decode_constant_value(r, elem_type)?);
        }
    }
    Ok(elements)
}

fn decode_constant_value_inner(r: &mut BitReader<'_>, tag: &TypeTag) -> FlatResult<Constant> {
    super::work::step();
    // Before the node is built: a decode that has grown large waits here for its turn.
    crate::big_decode::node()?;
    match tag {
        TypeTag::Integer => {
            // Haskell `Flat Integer` is zig-zag of a Natural with
            // arbitrary-width 7-bit chunks. Real Plutus scripts can carry
            // arbitrary-precision integers (e.g., large nonces or amounts),
            // so we use the arbitrary-precision path.
            let v = read_integer_bigint(r)?;
            Ok(Constant::Integer(v.into()))
        }
        TypeTag::ByteString => {
            let bs = r.read_bytestring()?;
            Ok(Constant::ByteString(bs.into()))
        }
        TypeTag::String => {
            let bs = r.read_bytestring()?;
            let s = String::from_utf8(bs).map_err(|e| {
                UplcError::FlatDecode(format!("String constant not valid UTF-8: {e}"))
            })?;
            Ok(Constant::String(s.into()))
        }
        TypeTag::Unit => Ok(Constant::Unit),
        TypeTag::Bool => {
            let b = r.read_bit()?;
            Ok(Constant::Bool(b))
        }
        TypeTag::Data => {
            // Data is encoded as a flat bytestring containing the CBOR-encoded
            // PlutusData value.  Read the raw bytes, then CBOR-decode them
            // into a `crate::data::Data` value.
            let raw = r.read_bytestring()?;
            let d = Data::from_cbor(&raw).map_err(|e| {
                UplcError::FlatDecode(format!("Data constant: CBOR decode failed: {e}"))
            })?;
            Ok(Constant::Data(std::rc::Rc::new(d)))
        }
        TypeTag::List(elem_type) => {
            // A list constant is a flat cons-list: each element is preceded
            // by a 1-continuation bit; a 0 bit terminates.
            // Each element value is decoded recursively with the element type.
            let elements = decode_elements(r, elem_type)?;
            Ok(Constant::ProtoList {
                elem_type: (**elem_type).clone(),
                elements: elements.into(),
            })
        }
        TypeTag::Pair(a_type, b_type) => {
            // A pair constant is just the two element values back-to-back
            // (no separator bits). A side whose type is all-unit carries no
            // bits and is built once and shared (see [`shared_unit_value`]).
            let a = decode_pair_side(r, a_type)?;
            let b = decode_pair_side(r, b_type)?;
            Ok(Constant::ProtoPair {
                a_type: (**a_type).clone(),
                b_type: (**b_type).clone(),
                a,
                b,
            })
        }
        TypeTag::Array(elem_type) => {
            // `decodeDefaultUniValue`: `compile (DefaultUniArray a) =
            // Strict.fromList <$> decodeListWith (compile a)` — bit-identical
            // to a list constant, with no condition beyond the element decoder.
            let elements = decode_elements(r, elem_type)?;
            Ok(Constant::Array {
                elem_type: (**elem_type).clone(),
                elements: elements.into(),
            })
        }
        TypeTag::Value => decode_value_payload(r),
        TypeTag::Bls12_381G1Element | TypeTag::Bls12_381G2Element | TypeTag::Bls12_381MlResult => {
            Err(UplcError::FlatDecode(format!(
                "constant payload for type {tag:?} not yet wired"
            )))
        }
    }
}

fn encode_constant_value(w: &mut BitWriter, c: &Constant) -> FlatResult<()> {
    match c {
        Constant::Integer(n) => {
            // Full arbitrary-precision integer encoding (zig-zag + Natural).
            write_integer_bigint(w, n)?;
        }
        Constant::ByteString(bs) => {
            w.write_bytestring(bs)?;
        }
        Constant::String(s) => {
            w.write_bytestring(s.as_bytes())?;
        }
        Constant::Unit => {
            // Zero bits.
        }
        Constant::Bool(b) => {
            w.write_bit(*b);
        }
        Constant::Data(d) => {
            // Data is encoded as a bytestring containing the CBOR of the value.
            let raw = d.to_cbor().map_err(|e| {
                UplcError::Encode(format!("Data constant: CBOR encode failed: {e}"))
            })?;
            w.write_bytestring(&raw)?;
        }
        Constant::ProtoList {
            elem_type,
            elements,
        } => {
            // Cons-list: each element preceded by 1-bit, terminated by 0-bit.
            for elem in elements.iter() {
                w.write_bit(true);
                encode_constant_value(w, &elem)?;
            }
            w.write_bit(false);
            let _ = elem_type; // used in type tag, not value encoding
        }
        Constant::ProtoPair { a, b, .. } => {
            // Two values back-to-back.
            encode_constant_value(w, a)?;
            encode_constant_value(w, b)?;
        }
        Constant::Bls12_381G1Element(_)
        | Constant::Bls12_381G2Element(_)
        | Constant::Bls12_381MlResult(_) => {
            return Err(UplcError::Encode(
                "BLS12-381 constants cannot appear in flat-encoded \
                 scripts per Haskell reference"
                    .into(),
            ));
        }
        Constant::Array { elements, .. } => {
            // Orphan `Flat (Strict.Vector a)`: `encode = encode . Strict.toList`.
            for elem in elements.iter() {
                w.write_bit(true);
                encode_constant_value(w, &elem)?;
            }
            w.write_bit(false);
        }
        Constant::Value(outer) => {
            // `Flat Value`: `encode (Value v _ _ _) = Flat.encode v` over
            // `Map K (Map K Quantity)`, i.e. an ascending-key list of
            // `(currency, list (token, quantity))`. `BTreeMap` iterates in
            // ascending byte order, matching strict `ByteString` `Ord`.
            for (currency, inner) in outer.iter() {
                w.write_bit(true);
                w.write_bytestring(currency)?;
                for (token, qty) in inner {
                    w.write_bit(true);
                    w.write_bytestring(token)?;
                    write_integer_bigint(w, &BigInt::from(*qty))?;
                }
                w.write_bit(false);
            }
            w.write_bit(false);
        }
    }
    Ok(())
}

/// Maximum byte length of a `value` currency symbol or token name —
/// `PlutusCore.Value.maxKeyLen = 32` (both keys; no 28-byte rule).
const VALUE_MAX_KEY_LEN: usize = 32;

/// Decode a flat `value` constant payload.
///
/// Haskell (`IntersectMBO/plutus` @ `83fb488e05046a3698d0a80013c5fa76be2c0cf2`,
/// plutus-core 1.70.0.0 — the version cardano-node 11.1.3 ships;
/// `plutus-core/plutus-core/src/PlutusCore/Value.hs`):
///
/// ```haskell
/// instance Flat.Flat Value where
///   decode = do
///     outer <- Flat.decodeListWith $ do
///       currency <- Flat.decode
///       inner <- Flat.decodeListWith ((,) <$> Flat.decode <*> Flat.decode)
///       pure (currency, inner)
///     buildValueWith "Value Flat decoder" pure pure outer
/// ```
///
/// Each key is a `K` (`Flat ByteString`, then `k b = if B.length b <=
/// maxKeyLen ...` else fail) and each amount a `Quantity` (`Flat Integer`,
/// then fail outside `[-2^127, 2^127 - 1]`). `buildValueWith` then fails
/// unless currency symbols are strictly ascending, token names are strictly
/// ascending, no quantity is zero, and no inner map is empty. Every failure
/// is the same generic deserialisation failure, so check order only decides
/// the message, never acceptance.
///
/// No protocol-version or ledger-language gate applies to this constant
/// type: `withDecodedUni` decodes tag 13 unconditionally and
/// `scriptCBORDecoder`'s `checkConstant` bounds only `defaultUniSize` (1 for
/// `value`). Identical at plutus 1.63.0.0 and 1.71.0.0.
fn decode_value_payload(r: &mut BitReader<'_>) -> FlatResult<Constant> {
    use std::collections::BTreeMap;
    let mut outer: BTreeMap<Vec<u8>, BTreeMap<Vec<u8>, i128>> = BTreeMap::new();
    let mut prev_currency: Option<Vec<u8>> = None;
    while r.read_bit()? {
        let currency = read_value_key(r)?;
        if prev_currency.as_ref().is_some_and(|p| *p >= currency) {
            return Err(UplcError::FlatDecode(
                "value constant: currency symbols not strictly ascending".into(),
            ));
        }
        let mut inner: BTreeMap<Vec<u8>, i128> = BTreeMap::new();
        let mut prev_token: Option<Vec<u8>> = None;
        while r.read_bit()? {
            let token = read_value_key(r)?;
            let qty = read_integer_bigint(r)?;
            let qty = i128::try_from(&qty).map_err(|_| {
                UplcError::FlatDecode(format!(
                    "value constant: quantity out of signed 128-bit integer bounds: {qty}"
                ))
            })?;
            if prev_token.as_ref().is_some_and(|p| *p >= token) {
                return Err(UplcError::FlatDecode(
                    "value constant: token names not strictly ascending".into(),
                ));
            }
            if qty == 0 {
                return Err(UplcError::FlatDecode(
                    "value constant: zero quantity".into(),
                ));
            }
            prev_token = Some(token.clone());
            inner.insert(token, qty);
        }
        if inner.is_empty() {
            return Err(UplcError::FlatDecode(
                "value constant: empty inner map".into(),
            ));
        }
        prev_currency = Some(currency.clone());
        outer.insert(currency, inner);
    }
    Ok(Constant::Value(outer.into()))
}

/// Read one `value` key (`Flat K`): a flat bytestring of at most
/// [`VALUE_MAX_KEY_LEN`] bytes.
fn read_value_key(r: &mut BitReader<'_>) -> FlatResult<Vec<u8>> {
    let key = r.read_bytestring()?;
    if key.len() > VALUE_MAX_KEY_LEN {
        return Err(UplcError::FlatDecode(format!(
            "value constant: key of {} bytes exceeds {VALUE_MAX_KEY_LEN}",
            key.len()
        )));
    }
    Ok(key)
}

/// Encode an arbitrary-precision integer into the flat bit stream.
///
/// Applies zig-zag encoding (n>=0 → 2n; n<0 → 2|n|-1) then encodes the
/// resulting Natural as chunked 7-bit groups (LSB first, cont bit first).
fn write_integer_bigint(w: &mut BitWriter, n: &BigInt) -> FlatResult<()> {
    use num_traits::Zero;
    // Zig-zag encode to a non-negative Natural.
    let zigzag: BigInt = if n.sign() != Sign::Minus {
        // non-negative: 2n
        n << 1
    } else {
        // negative: 2|n| - 1 = (-n * 2) - 1
        ((-n) << 1) - 1u64
    };
    // Encode the Natural as chunked 7-bit groups (LSB-first).
    let mut remaining = zigzag;
    loop {
        let chunk: u8 = (remaining.iter_u64_digits().next().unwrap_or(0) & 0x7f) as u8;
        remaining >>= 7;
        let more = !remaining.is_zero();
        w.write_bit(more);
        w.write_bits8(chunk, 7)?;
        if !more {
            break;
        }
    }
    Ok(())
}

/// Read an arbitrary-precision integer from the flat bit stream.
///
/// The Haskell `Flat Integer` encoding is zig-zag over a `Natural`:
/// - Non-negative n → encoded as `2n`
/// - Negative n → encoded as `2|n| - 1`
///
/// The Natural itself is encoded as chunked 7-bit groups (LSB first),
/// each prefixed by a 1-bit continuation flag (1=more, 0=last).
///
/// This is the full arbitrary-precision implementation: each chunk is
/// accumulated into a `BigInt`. Scripts with large integer constants
/// (big nonces, hash values, etc.) need this path.
fn read_integer_bigint(r: &mut BitReader<'_>) -> FlatResult<BigInt> {
    // Read Natural (unsigned arbitrary-precision integer) as a BigInt.
    // Each iteration: 1 cont bit + 7 data bits (LSB first across chunks).
    let mut value = BigInt::from(0u64);
    let mut shift: u32 = 0;
    loop {
        let more = r.read_bit()?;
        let chunk = r.read_bits8(7)? as u64;
        if shift > 0 {
            value += BigInt::from(chunk) << shift;
        } else {
            value = BigInt::from(chunk);
        }
        if !more {
            break;
        }
        shift = shift
            .checked_add(7)
            .ok_or_else(|| UplcError::FlatDecode("Integer natural varint shift overflow".into()))?;
    }
    // Zig-zag decode: even → non-negative, odd → negative.
    let decoded = if value.bit(0) {
        // odd: -(value + 1) / 2
        let shifted: BigInt = (value + 1u64) >> 1;
        -shifted
    } else {
        // even: value / 2
        value >> 1
    };
    Ok(decoded)
}

/// Convert a [`BigInt`] to `i64`, rejecting out-of-range values with
/// a typed error. This is the i64-bounded subset of the Haskell
/// `Flat Integer` rule; arbitrary-precision support lives in the
/// follow-on commit.
fn bigint_to_i64(n: &BigInt) -> FlatResult<i64> {
    if n.sign() == Sign::NoSign {
        return Ok(0);
    }
    let digits: Vec<u64> = n.iter_u64_digits().collect();
    if digits.len() > 1 {
        return Err(UplcError::Encode(format!(
            "Integer outside i64 range for current flat encoder \
             (arbitrary-precision support pending): magnitude has \
             {} u64-digits",
            digits.len()
        )));
    }
    let mag = digits.first().copied().unwrap_or(0);
    match n.sign() {
        Sign::Plus => i64::try_from(mag)
            .map_err(|_| UplcError::Encode(format!("positive Integer {mag} exceeds i64::MAX"))),
        Sign::Minus => {
            // Negate carefully: -i64::MIN is i64::MAX + 1, which can't
            // fit. Build via signed conversion of the magnitude.
            if mag <= i64::MAX as u64 {
                Ok(-(mag as i64))
            } else if mag == (i64::MAX as u64) + 1 {
                Ok(i64::MIN)
            } else {
                Err(UplcError::Encode(format!(
                    "negative Integer magnitude {mag} exceeds i64 range"
                )))
            }
        }
        Sign::NoSign => unreachable_zero(),
    }
}

/// Unreachable in `bigint_to_i64` since we short-circuit `NoSign` at
/// the top of the function, but expressed as a typed error rather
/// than `unreachable!` to honour the no-panic invariant.
fn unreachable_zero() -> FlatResult<i64> {
    Err(UplcError::Internal(
        "bigint_to_i64: Sign::NoSign reached the body".into(),
    ))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// #860.1: a script whose ledger language is not yet available at the current
    /// protocol version is rejected; an available one passes. Thresholds V1@5,
    /// V2@7, V3@9, V4@12 (`ledgerLanguageIntroducedIn` — V4's 12 is issue
    /// #1000, oracle-verified `guardPlutus: PlutusV4 -> natVersion @12`).
    #[test]
    fn ledger_language_availability_gate_860_1() {
        use ScriptLanguage::*;
        // Unavailable below the introduction PV.
        for (lang, introduced) in [
            (PlutusV1, 5u32),
            (PlutusV2, 7),
            (PlutusV3, 9),
            (PlutusV4, 12),
        ] {
            assert_eq!(ledger_language_introduced_in(lang), introduced);
            assert!(
                validate_ledger_language_available(lang, introduced - 1).is_err(),
                "{lang:?} must be rejected at PV {}",
                introduced - 1
            );
            // Available at and above the introduction PV.
            assert!(validate_ledger_language_available(lang, introduced).is_ok());
            assert!(validate_ledger_language_available(lang, introduced + 3).is_ok());
        }
        // A V3 script at PV 8 (Babbage-ish) is the canonical rejected case.
        assert!(validate_ledger_language_available(PlutusV3, 8).is_err());
    }

    fn rt_term(t: Term) -> Term {
        let mut w = BitWriter::new();
        encode_term(&mut w, &t).expect("encode");
        let bytes = w.finish();
        let mut r = BitReader::new(&bytes);
        decode_term(&mut r).expect("decode")
    }

    /// Test-only ergonomic constructor for a `Program` version triple
    /// (`BigUint`-typed since #842's residual arbitrary-precision fix).
    fn ver(
        major: u64,
        minor: u64,
        patch: u64,
    ) -> (
        num_bigint::BigUint,
        num_bigint::BigUint,
        num_bigint::BigUint,
    ) {
        (
            num_bigint::BigUint::from(major),
            num_bigint::BigUint::from(minor),
            num_bigint::BigUint::from(patch),
        )
    }

    fn atoms(t: &TypeTag) -> Vec<u8> {
        let mut v = Vec::new();
        collect_type_atoms(t, &mut v).expect("collect");
        v
    }

    // Byte-exact universe-tag atom order must match Haskell `encodeUni`
    // (pre-order, Apply tag 7 first):
    //   List a   = Apply(ProtoList, a)          → [7, 5, …a]
    //   Pair a b = Apply(Apply(ProtoPair,a), b) → [7, 7, 6, …a, …b]
    // Reference (cardano-haskell-oracle, verified against IntersectMBO/plutus
    // PlutusCore/Default/Universe.hs `encodeUni`):
    //   encodeUni (DefaultUniApply f a) = 7 : encodeUni f ++ encodeUni a
    // Regression for the 69×/block "Apply atom (7) outside List/Pair" decode
    // failures on real preprod Babbage scripts (decoder had the order reversed).
    #[test]
    fn universe_tag_atom_order_matches_haskell() {
        assert_eq!(atoms(&TypeTag::Integer), vec![0]);
        assert_eq!(atoms(&TypeTag::Data), vec![8]);
        // List Integer = [7, 5, 0]
        assert_eq!(
            atoms(&TypeTag::List(std::rc::Rc::new(TypeTag::Integer))),
            vec![7, 5, 0]
        );
        // Pair Integer ByteString = [7, 7, 6, 0, 1]
        assert_eq!(
            atoms(&TypeTag::Pair(
                std::rc::Rc::new(TypeTag::Integer),
                std::rc::Rc::new(TypeTag::ByteString)
            )),
            vec![7, 7, 6, 0, 1]
        );
        // Nested: List (Pair Data Data) = [7, 5, 7, 7, 6, 8, 8]
        assert_eq!(
            atoms(&TypeTag::List(std::rc::Rc::new(TypeTag::Pair(
                std::rc::Rc::new(TypeTag::Data),
                std::rc::Rc::new(TypeTag::Data)
            )))),
            vec![7, 5, 7, 7, 6, 8, 8]
        );
    }

    #[test]
    fn parse_type_from_haskell_atom_order() {
        // Apply-first sequences (as emitted by Haskell encodeUni) must decode.
        let t = parse_type_from_atoms(&[7, 5, 0]).expect("List Integer");
        assert_eq!(t, TypeTag::List(std::rc::Rc::new(TypeTag::Integer)));

        let t = parse_type_from_atoms(&[7, 7, 6, 0, 1]).expect("Pair Int BS");
        assert_eq!(
            t,
            TypeTag::Pair(
                std::rc::Rc::new(TypeTag::Integer),
                std::rc::Rc::new(TypeTag::ByteString)
            )
        );

        // The old (reversed) order [5, 7, 0] is now an unapplied ProtoList → error.
        assert!(parse_type_from_atoms(&[5, 7, 0]).is_err());
        // Leftover atoms, an Apply without operands, and an empty list are errors.
        assert!(parse_type_from_atoms(&[0, 0]).is_err());
        assert!(parse_type_from_atoms(&[7, 5]).is_err());
        assert!(parse_type_from_atoms(&[]).is_err());
        assert!(parse_type_from_atoms(&[14]).is_err());
    }

    #[test]
    fn type_tag_atoms_roundtrip() {
        for t in [
            TypeTag::Integer,
            TypeTag::Bool,
            TypeTag::Data,
            TypeTag::List(std::rc::Rc::new(TypeTag::Integer)),
            TypeTag::Pair(
                std::rc::Rc::new(TypeTag::Integer),
                std::rc::Rc::new(TypeTag::ByteString),
            ),
            TypeTag::List(std::rc::Rc::new(TypeTag::Pair(
                std::rc::Rc::new(TypeTag::Data),
                std::rc::Rc::new(TypeTag::Data),
            ))),
        ] {
            let a = atoms(&t);
            let decoded = parse_type_from_atoms(&a).expect("decode");
            assert_eq!(decoded, t, "roundtrip {t:?}");
        }
    }

    /// The hand-written iterative `Clone`/`PartialEq` of `TypeTag` agree with
    /// structure: a clone equals its source, and any one-atom difference is
    /// unequal.
    #[test]
    fn type_tag_clone_and_eq_are_structural() {
        let t = TypeTag::Pair(
            std::rc::Rc::new(TypeTag::List(std::rc::Rc::new(TypeTag::Array(
                std::rc::Rc::new(TypeTag::Bool),
            )))),
            std::rc::Rc::new(TypeTag::Pair(
                std::rc::Rc::new(TypeTag::Data),
                std::rc::Rc::new(TypeTag::Value),
            )),
        );
        assert_eq!(t.clone(), t);
        let other = TypeTag::Pair(
            std::rc::Rc::new(TypeTag::List(std::rc::Rc::new(TypeTag::Array(
                std::rc::Rc::new(TypeTag::Bool),
            )))),
            std::rc::Rc::new(TypeTag::Pair(
                std::rc::Rc::new(TypeTag::Data),
                std::rc::Rc::new(TypeTag::Unit),
            )),
        );
        assert_ne!(t, other);
        assert_ne!(
            TypeTag::List(std::rc::Rc::new(TypeTag::Integer)),
            TypeTag::Array(std::rc::Rc::new(TypeTag::Integer))
        );
        assert_ne!(TypeTag::Integer, TypeTag::ByteString);
        assert_eq!(TypeTag::Integer, TypeTag::Integer);
    }

    /// The previous RECURSIVE pre-order parser, kept as the reference for the
    /// differential test below.
    fn reference_parse(
        it: &mut TypeInterner,
        atoms: &[u8],
        pos: usize,
    ) -> Option<(UniNode, usize)> {
        let atom = *atoms.get(pos)?;
        Some(match atom {
            0 => (UniNode::Complete(it.leaf(0, TypeTag::Integer)), pos + 1),
            1 => (UniNode::Complete(it.leaf(1, TypeTag::ByteString)), pos + 1),
            5 => (UniNode::ProtoList, pos + 1),
            6 => (UniNode::ProtoPair, pos + 1),
            7 => {
                let (func, after_f) = reference_parse(it, atoms, pos + 1)?;
                let (arg, after_a) = reference_parse(it, atoms, after_f)?;
                (apply_uni_nodes(it, func, arg).ok()?, after_a)
            }
            8 => (UniNode::Complete(it.leaf(8, TypeTag::Data)), pos + 1),
            12 => (UniNode::ProtoArray, pos + 1),
            _ => return None,
        })
    }

    fn reference_type(atoms: &[u8]) -> Option<TypeTag> {
        let mut it = TypeInterner::default();
        match reference_parse(&mut it, atoms, 0)? {
            (UniNode::Complete(t), n) if n == atoms.len() => Some((*t).clone()),
            _ => None,
        }
    }

    /// Every atom string up to length 7 over a representative alphabet gives
    /// the same verdict and the same type from the iterative parser as from
    /// the recursive one it replaced.
    #[test]
    fn iterative_atom_parser_matches_the_recursive_reference() {
        let alphabet = [0u8, 1, 5, 6, 7, 8, 12];
        let base = alphabet.len() as u32;
        let mut checked = 0usize;
        let mut accepted = 0usize;
        for len in 1..=7u32 {
            for n in 0..base.pow(len) {
                let mut v = Vec::new();
                let mut m = n;
                for _ in 0..len {
                    v.push(alphabet[(m % base) as usize]);
                    m /= base;
                }
                let got = parse_type_from_atoms(&v).ok();
                assert_eq!(got, reference_type(&v), "atoms {v:?}");
                checked += 1;
                accepted += usize::from(got.is_some());
            }
        }
        assert!(accepted > 100, "the alphabet must reach well-formed types");
        assert!(checked > 100_000);
    }

    /// `list^depth integer` with an empty value, flat-encoded as a constant,
    /// written atom by atom so no recursive `TypeTag` is built to make it.
    fn deep_list_constant_bytes(depth: usize) -> Vec<u8> {
        let mut w = BitWriter::new();
        for _ in 0..depth {
            for atom in [7u8, 5] {
                w.write_bit(true);
                w.write_bits8(atom, CONST_TAG_WIDTH).expect("atom");
            }
        }
        w.write_bit(true);
        w.write_bits8(0, CONST_TAG_WIDTH).expect("atom");
        w.write_bit(false); // end of the type list
        w.write_bit(false); // the value: an empty list
        w.finish()
    }

    /// No cap on the type's atom count: more than 64 atoms decode, and the
    /// size is `2 * depth + 1`.
    #[test]
    fn constant_type_atom_count_is_not_capped() {
        for depth in [31usize, 32, 33, 100, 500] {
            let bytes = deep_list_constant_bytes(depth);
            let mut r = BitReader::new(&bytes);
            let c = decode_constant(&mut r).expect("decode");
            assert_eq!(uni_size(&c.type_tag()), 2 * depth + 1, "depth {depth}");
        }
    }

    /// Equal types inside one decode are ONE allocation: the subtrees are
    /// hash-consed, so a type is materialised once however often it occurs
    /// and `TypeTag::eq` answers on the first pointer comparison. Two
    /// separate decodes share nothing.
    #[test]
    fn equal_types_in_one_decode_share_their_subtrees() {
        let one = deep_list_constant_bytes(50);
        // Two constants decoded SEPARATELY (nothing shared), then encoded as
        // ONE term `[(con T) (con T)]` and decoded again as one.
        let constant = || {
            let mut r = BitReader::new(&one);
            decode_constant(&mut r).expect("decode")
        };
        let mut w = BitWriter::new();
        let term = Term::App(
            Rc::new(Term::Const(constant())),
            Rc::new(Term::Const(constant())),
        );
        encode_term(&mut w, &term).expect("encode");
        let bytes = w.finish();
        let mut r = BitReader::new(&bytes);
        let Term::App(f, x) = &decode_term(&mut r).expect("decode") else {
            panic!("expected an application");
        };
        let (
            Term::Const(Constant::ProtoList { elem_type: a, .. }),
            Term::Const(Constant::ProtoList { elem_type: b, .. }),
        ) = (&**f, &**x)
        else {
            panic!("expected two list constants");
        };
        let (TypeTag::List(ra), TypeTag::List(rb)) = (a, b) else {
            panic!("expected nested list types");
        };
        assert!(Rc::ptr_eq(ra, rb), "equal subtrees must be shared");
        assert_eq!(a, b);
        // A separate decode of the same bytes does not share with the first.
        let mut r2 = BitReader::new(&bytes);
        let Term::App(f2, _) = &decode_term(&mut r2).expect("decode") else {
            panic!("expected an application");
        };
        let Term::Const(Constant::ProtoList { elem_type: c, .. }) = &**f2 else {
            panic!("expected a list constant");
        };
        let TypeTag::List(rc) = c else { panic!() };
        assert!(!Rc::ptr_eq(ra, rc));
        assert_eq!(a, c);
    }

    #[test]
    fn var_roundtrip() {
        for i in [0u64, 1, 100, u32::MAX as u64, u64::MAX] {
            let t = Term::Var(i);
            assert_eq!(rt_term(t.clone()), t, "var index {i}");
        }
    }

    #[test]
    fn error_roundtrip() {
        assert_eq!(rt_term(Term::Error), Term::Error);
    }

    #[test]
    fn delay_force_roundtrip() {
        let t = Term::Delay(Rc::new(Term::Force(Rc::new(Term::Error))));
        assert_eq!(rt_term(t.clone()), t);
    }

    #[test]
    fn lam_app_roundtrip() {
        // (lam (var 1)) — innermost binder reference (1-based).
        let t = Term::Lam(Rc::new(Term::Var(1)));
        assert_eq!(rt_term(t.clone()), t);

        let app = Term::App(Rc::new(t.clone()), Rc::new(Term::Var(2)));
        assert_eq!(rt_term(app.clone()), app);
    }

    /// A term as deep as the limit is written on a worker's stack.
    #[test]
    fn a_deep_term_is_encoded_on_a_small_stack() {
        let job = || {
            let deep = |n| (0..n).fold(Term::Error, |t, _| Term::Delay(Rc::new(t)));
            let mut w = BitWriter::new();
            assert!(encode_term(&mut w, &deep(FLAT_MAX_DEPTH)).is_ok());
            assert!(encode_term(&mut BitWriter::new(), &deep(FLAT_MAX_DEPTH + 1)).is_err());
        };
        let thread = std::thread::Builder::new().stack_size(1 << 20);
        thread.spawn(job).unwrap().join().unwrap();
    }

    #[test]
    fn const_int_roundtrip() {
        for n in [0i64, 1, -1, 1_000_000, -1_000_000, i64::MAX, i64::MIN] {
            let t = Term::Const(Constant::Integer(n.into()));
            assert_eq!(rt_term(t.clone()), t, "int {n}");
        }
    }

    #[test]
    fn const_bytes_roundtrip() {
        for bs in [
            Vec::<u8>::new(),
            vec![0xab],
            (0..255u8).collect::<Vec<_>>(),
            (0..512u32).map(|i| (i & 0xff) as u8).collect(),
        ] {
            let t = Term::Const(Constant::ByteString(bs.clone().into()));
            assert_eq!(rt_term(t.clone()), t, "len={}", bs.len());
        }
    }

    #[test]
    fn const_string_roundtrip() {
        for s in ["", "x", "hello", "ünıçødé 🎉"] {
            let t = Term::Const(Constant::String(s.into()));
            assert_eq!(rt_term(t.clone()), t, "s={s:?}");
        }
    }

    #[test]
    fn const_unit_roundtrip() {
        assert_eq!(
            rt_term(Term::Const(Constant::Unit)),
            Term::Const(Constant::Unit)
        );
    }

    #[test]
    fn const_bool_roundtrip() {
        for b in [true, false] {
            let t = Term::Const(Constant::Bool(b));
            assert_eq!(rt_term(t.clone()), t, "b={b}");
        }
    }

    #[test]
    fn nested_structure_roundtrip() {
        // (app (lam (var 1)) (const #t))
        let t = Term::App(
            Rc::new(Term::Lam(Rc::new(Term::Var(1)))),
            Rc::new(Term::Const(Constant::Bool(true))),
        );
        assert_eq!(rt_term(t.clone()), t);
    }

    #[test]
    fn deeply_nested_terms_succeed_under_limit() {
        // Build a moderately deep `Force(Force(...))` chain. The
        // limit isn't testing FLAT_MAX_DEPTH itself (4096) — that
        // would risk a stack overflow from the recursive `Drop` of
        // the resulting `Box<Term>` tree on test thread stacks. We
        // only need to confirm "depth N works" for an N well above
        // any real-world script. The depth-limit *rejection* path
        // is exercised below in `rejects_overdeep_terms`.
        let depth = 128;
        let mut t = Term::Error;
        for _ in 0..depth {
            t = Term::Force(Rc::new(t));
        }
        assert_eq!(rt_term(t.clone()), t);
    }

    #[test]
    fn rejects_overdeep_terms_at_decode() {
        // Build a chain of `Force` tags past FLAT_MAX_DEPTH at the
        // bit level. Each `Force` is the 4-bit tag `0101` = 0x5,
        // and the chain terminates with `Error` (0110 = 0x6).
        //
        // For (FLAT_MAX_DEPTH + 4) levels, the encoder will fail
        // first (typed `Encode` error), so we hand-craft bits.
        let levels = FLAT_MAX_DEPTH + 4;
        let mut w = BitWriter::new();
        for _ in 0..levels {
            // Force tag (5 = 0b0101)
            w.write_bits8(5, TERM_TAG_WIDTH).unwrap();
        }
        // Error tag (6 = 0b0110)
        w.write_bits8(6, TERM_TAG_WIDTH).unwrap();
        let bytes = w.finish();
        let mut r = BitReader::new(&bytes);
        let result = decode_term(&mut r);
        assert!(
            matches!(result, Err(UplcError::FlatDecode(_))),
            "expected depth-limit error, got {result:?}"
        );
    }

    /// Hand-craft the bits of a malformed `Word64` varint: 9 chunks of
    /// `(continuation=true, value=0)` followed by a 10th chunk
    /// `(continuation=false, value=2)`. Chunk 10 lands at `shift=63`,
    /// where any value `> 1` requires a 65th value bit that doesn't
    /// exist in a `u64` — Haskell's `dWord64` rejects this exact shape
    /// (issue #842). No legitimate `u64` input can ever produce this
    /// encoding (`write_natural_u64` never emits it), so this can only
    /// be constructed by hand, matching an adversarial wire input.
    fn write_malformed_word64_overflow(w: &mut BitWriter) {
        for _ in 0..9 {
            w.write_bit(true);
            w.write_bits8(0, 7).unwrap();
        }
        w.write_bit(false);
        w.write_bits8(2, 7).unwrap();
    }

    #[test]
    fn var_index_beyond_u64_max_is_rejected() {
        // Var tag = 0b0000.
        let mut w = BitWriter::new();
        w.write_bits8(0, TERM_TAG_WIDTH).unwrap();
        write_malformed_word64_overflow(&mut w);
        let bytes = w.finish();
        let mut r = BitReader::new(&bytes);
        let err = decode_term(&mut r).unwrap_err();
        assert!(matches!(err, UplcError::FlatDecode(_)), "got {err:?}");
    }

    #[test]
    fn constr_tag_beyond_u64_max_is_rejected() {
        // Constr tag = 8 = 0b1000.
        let mut w = BitWriter::new();
        w.write_bits8(8, TERM_TAG_WIDTH).unwrap();
        write_malformed_word64_overflow(&mut w);
        let bytes = w.finish();
        let mut r = BitReader::new(&bytes);
        let err = decode_term(&mut r).unwrap_err();
        assert!(matches!(err, UplcError::FlatDecode(_)), "got {err:?}");
    }

    #[test]
    fn rejects_unknown_term_tag() {
        // 4-bit tag 10 (0b1010) is reserved-but-unwired (Constr).
        // 12+ is unknown.
        // Build the bytes manually: just 4 bits of 1100 (= 12)
        // followed by filler. 0b1100_0000: tag=12, then 4 padding bits.
        let bytes = vec![0xc0u8];
        let mut r = BitReader::new(&bytes);
        assert!(decode_term(&mut r).is_err());
    }

    #[test]
    fn reads_var_past_end_errors() {
        // tag=0 (Var) — 4 bits, then a Natural varint that's never
        // terminated.
        let bytes = vec![0x00];
        let mut r = BitReader::new(&bytes);
        let r_out = decode_term(&mut r);
        assert!(r_out.is_err(), "got {r_out:?}");
    }

    #[test]
    fn builtin_roundtrip_full_table() {
        for raw in 0u8..=87 {
            let id = BuiltinId::from_u8(raw).expect("from_u8");
            let t = Term::Builtin(id);
            let mut w = BitWriter::new();
            encode_term(&mut w, &t).expect("encode");
            let bytes = w.finish();
            let mut r = BitReader::new(&bytes);
            let decoded = decode_term(&mut r).expect("decode");
            assert_eq!(
                decoded,
                t,
                "builtin round-trip failed for {} (raw={raw})",
                id.name()
            );
        }
    }

    #[test]
    fn rejects_empty_universe_tag_list() {
        // tag=4 (Const), followed by a cons bit of 0 (empty list).
        // Layout: 0b0100_0xxx → 0x40 covers exactly tag=4 in the top
        // 4 bits + a single 0 cons bit at position 4.
        let bytes = vec![0x40, 0x00];
        let mut r = BitReader::new(&bytes);
        assert!(decode_term(&mut r).is_err());
    }

    // -----------------------------------------------------------------
    // #821: availability / version-gate validation pass
    // -----------------------------------------------------------------

    /// (a) A V1 script referencing a batch-4a builtin (BLS12-381) before
    /// PV11 must be rejected — V1 doesn't gain BLS/Keccak/Blake2b_224 until
    /// `vanRossemPV`.
    #[test]
    fn validate_rejects_unavailable_builtin_for_v1_before_pv11() {
        let t = Term::Builtin(BuiltinId::Bls12_381_G1_Add);
        let err = validate_program_availability(&t, &ver(1, 0, 0), ScriptLanguage::PlutusV1, 10)
            .unwrap_err();
        assert!(matches!(err, UplcError::FlatDecode(_)), "got {err:?}");
    }

    /// A V1 script referencing a batch5 (bitwise) builtin before PV11 must
    /// also be rejected.
    #[test]
    fn validate_rejects_unavailable_bitwise_builtin_for_v1_before_pv11() {
        let t = Term::Builtin(BuiltinId::AndByteString);
        let err = validate_program_availability(&t, &ver(1, 0, 0), ScriptLanguage::PlutusV1, 10)
            .unwrap_err();
        assert!(matches!(err, UplcError::FlatDecode(_)), "got {err:?}");
    }

    /// (d) The SAME builtin at a language/PV where it IS available must be
    /// accepted — the gate must not false-reject a valid script.
    #[test]
    fn validate_accepts_available_builtin_no_false_rejection() {
        // BLS at V1/PV11 (available).
        let t = Term::Builtin(BuiltinId::Bls12_381_G1_Add);
        validate_program_availability(&t, &ver(1, 0, 0), ScriptLanguage::PlutusV1, 11)
            .expect("BLS must be available to V1 at PV11");

        // BLS at V3/PV9 (available earlier for V3).
        let t = Term::Builtin(BuiltinId::Bls12_381_G1_Add);
        validate_program_availability(&t, &ver(1, 0, 0), ScriptLanguage::PlutusV3, 9)
            .expect("BLS must be available to V3 at PV9");

        // Base-set builtin available to every language at their respective
        // ledger-language introduction PV.
        let t = Term::Builtin(BuiltinId::AddInteger);
        validate_program_availability(&t, &ver(1, 0, 0), ScriptLanguage::PlutusV1, 5)
            .expect("addInteger must be available to V1 at PV5");
    }

    /// The availability gate must also fire when the offending builtin is
    /// nested inside other term constructors (Lam/Delay/Force/App), i.e.
    /// the walk actually recurses into children rather than only checking
    /// the top-level term.
    #[test]
    fn validate_rejects_unavailable_builtin_nested_in_lambda() {
        let inner = Term::Builtin(BuiltinId::Keccak_256);
        let t = Term::Lam(Rc::new(Term::Force(Rc::new(Term::App(
            Rc::new(Term::Delay(Rc::new(inner))),
            Rc::new(Term::Error),
        )))));
        let err = validate_program_availability(&t, &ver(1, 0, 0), ScriptLanguage::PlutusV1, 9)
            .unwrap_err();
        assert!(matches!(err, UplcError::FlatDecode(_)), "got {err:?}");
    }

    /// (b) A program declaring version 1.0.0 containing a `Constr` term
    /// must be rejected regardless of language/pv — `constr`/`case` syntax
    /// requires PLC version >= 1.1.0.
    #[test]
    fn validate_rejects_constr_before_plc_1_1_0() {
        let t = Term::Constr {
            tag: 0,
            args: vec![],
        };
        let err = validate_program_availability(&t, &ver(1, 0, 0), ScriptLanguage::PlutusV3, 11)
            .unwrap_err();
        assert!(matches!(err, UplcError::FlatDecode(_)), "got {err:?}");
    }

    /// Same gate for `Case`.
    #[test]
    fn validate_rejects_case_before_plc_1_1_0() {
        let t = Term::Case {
            scrutinee: Rc::new(Term::Error),
            branches: vec![],
        };
        let err = validate_program_availability(&t, &ver(1, 0, 0), ScriptLanguage::PlutusV3, 11)
            .unwrap_err();
        assert!(matches!(err, UplcError::FlatDecode(_)), "got {err:?}");
    }

    /// A program declaring version >= 1.1.0 must accept `Constr`/`Case`
    /// (no false rejection of legitimate PV1.1.0 scripts).
    #[test]
    fn validate_accepts_constr_case_at_plc_1_1_0() {
        let t = Term::Constr {
            tag: 0,
            args: vec![Rc::new(Term::Error)],
        };
        validate_program_availability(&t, &ver(1, 1, 0), ScriptLanguage::PlutusV3, 11)
            .expect("constr must be allowed at PLC 1.1.0");

        let t = Term::Case {
            scrutinee: Rc::new(Term::Error),
            branches: vec![Rc::new(Term::Error)],
        };
        validate_program_availability(&t, &ver(1, 1, 0), ScriptLanguage::PlutusV3, 11)
            .expect("case must be allowed at PLC 1.1.0");
    }

    /// van Rossem (PV11) `mbConstr` bounds the FIELD COUNT, not the tag:
    /// `constrPred (length fields)` in `UntypedPlutusCore.Core.Instance.Flat.
    /// decodeTerm`. 1025 fields must be rejected.
    #[test]
    fn validate_rejects_constr_over_1024_fields_at_pv11() {
        let t = Term::Constr {
            tag: 0,
            args: (0..1025).map(|_| Rc::new(Term::Error)).collect(),
        };
        let err = validate_program_availability(&t, &ver(1, 1, 0), ScriptLanguage::PlutusV3, 11)
            .unwrap_err();
        let msg = format!("{err:?}");
        assert!(
            matches!(err, UplcError::FlatDecode(_)) && msg.contains("1025"),
            "must report the offending field count: {msg}"
        );
    }

    /// The field-count bound is inclusive: exactly 1024 fields is accepted.
    #[test]
    fn validate_accepts_constr_exactly_1024_fields_at_pv11() {
        let t = Term::Constr {
            tag: 0,
            args: (0..1024).map(|_| Rc::new(Term::Error)).collect(),
        };
        validate_program_availability(&t, &ver(1, 1, 0), ScriptLanguage::PlutusV3, 11)
            .expect("1024 fields is exactly at the boundary and must be accepted");
    }

    /// Below PV11 `maxBoundsByPV` is unbounded, so a huge field count is legal.
    #[test]
    fn validate_does_not_bound_constr_fields_before_pv11() {
        let t = Term::Constr {
            tag: 0,
            args: (0..2000).map(|_| Rc::new(Term::Error)).collect(),
        };
        validate_program_availability(&t, &ver(1, 1, 0), ScriptLanguage::PlutusV3, 10)
            .expect("the constr field bound only applies from PV11");
    }

    /// `uni_size` must equal Haskell `defaultUniSize`:
    /// `DefaultUniApply f a -> size f + size a + 1`, base types 1.
    #[test]
    fn uni_size_matches_default_uni_size() {
        use crate::term::TypeTag as T;
        assert_eq!(uni_size(&T::Integer), 1);
        assert_eq!(uni_size(&T::Data), 1);
        assert_eq!(uni_size(&T::Value), 1);
        // Apply(ProtoList, integer) = 1 + 1 + 1
        assert_eq!(uni_size(&T::List(std::rc::Rc::new(T::Integer))), 3);
        // Apply(ProtoArray, integer) is encoded like List
        assert_eq!(uni_size(&T::Array(std::rc::Rc::new(T::Integer))), 3);
        // Apply(ProtoList, Apply(ProtoList, integer)) = 1 + 1 + 3
        assert_eq!(
            uni_size(&T::List(std::rc::Rc::new(T::List(std::rc::Rc::new(
                T::Integer
            ))))),
            5
        );
        // Apply(Apply(ProtoPair, integer), integer) = (1+1+1) + 1 + 1
        assert_eq!(
            uni_size(&T::Pair(
                std::rc::Rc::new(T::Integer),
                std::rc::Rc::new(T::Integer)
            )),
            5
        );
        // pair (list integer) (list integer) = 3 + 3 + 3
        assert_eq!(
            uni_size(&T::Pair(
                std::rc::Rc::new(T::List(std::rc::Rc::new(T::Integer))),
                std::rc::Rc::new(T::List(std::rc::Rc::new(T::Integer)))
            )),
            9
        );
    }

    /// `uni_size` must also equal the flat universe-tag ATOM COUNT, because
    /// `encodeUni (DefaultUniApply f a) = 7 : encodeUni f ++ encodeUni a` has
    /// the same recurrence as `defaultUniSize`. Verified by round-tripping a
    /// constant through the flat codec and counting the atoms on the wire.
    #[test]
    fn uni_size_equals_flat_atom_count() {
        use crate::term::TypeTag as T;
        for tag in [
            T::Integer,
            T::List(std::rc::Rc::new(T::Integer)),
            T::List(std::rc::Rc::new(T::List(std::rc::Rc::new(T::ByteString)))),
            T::Pair(std::rc::Rc::new(T::Integer), std::rc::Rc::new(T::Bool)),
            T::Pair(
                std::rc::Rc::new(T::List(std::rc::Rc::new(T::Integer))),
                std::rc::Rc::new(T::List(std::rc::Rc::new(T::Data))),
            ),
        ] {
            assert_eq!(
                uni_size(&tag),
                encoded_atom_count(&tag),
                "uni_size must equal the wire atom count for {tag:?}"
            );
        }
    }

    /// Count the 4-bit universe atoms `encode_type_tag` emits for `tag`.
    fn encoded_atom_count(tag: &crate::term::TypeTag) -> usize {
        use crate::term::TypeTag as T;
        match tag {
            T::List(a) | T::Array(a) => 2 + encoded_atom_count(a),
            T::Pair(a, b) => 3 + encoded_atom_count(a) + encoded_atom_count(b),
            _ => 1,
        }
    }

    /// van Rossem `mbHeader = 32`: a constant whose type tree exceeds 32 is
    /// rejected from PV11 and accepted below it (`maxBoundsByPV` is unbounded
    /// pre-vanRossem).
    ///
    /// Note every `DefaultUni` type size is ODD — base types are 1, `List`
    /// adds 2, and `Pair` adds 3 to two odd operands — so 32 itself is
    /// unreachable and the effective boundary is "accept ≤ 31, reject ≥ 33".
    #[test]
    fn validate_bounds_constant_uni_size_only_from_pv11() {
        use crate::term::{Constant, TypeTag as T};

        // size(list^n integer) = 2n + 1, so 15 levels = 31.
        let mut elem = T::Integer;
        for _ in 0..15 {
            elem = T::List(std::rc::Rc::new(elem));
        }
        assert_eq!(uni_size(&elem), 31);
        // The constant's own type is List(elem) ⇒ 2 + 31 = 33.
        let too_big = Term::Const(Constant::ProtoList {
            elem_type: elem.clone(),
            elements: vec![].into(),
        });
        assert_eq!(uni_size(&too_big_type(&too_big)), 33);

        let err =
            validate_program_availability(&too_big, &ver(1, 0, 0), ScriptLanguage::PlutusV3, 11)
                .unwrap_err();
        assert!(
            matches!(err, UplcError::FlatDecode(_)) && format!("{err:?}").contains("33"),
            "PV11 must reject a constant whose type size is 33: {err:?}"
        );
        validate_program_availability(&too_big, &ver(1, 0, 0), ScriptLanguage::PlutusV3, 10)
            .expect("below PV11 mbHeader is unbounded");

        // One level shallower: List(list^14 integer) ⇒ 2 + 29 = 31 ≤ 32.
        let mut ok_elem = T::Integer;
        for _ in 0..14 {
            ok_elem = T::List(std::rc::Rc::new(ok_elem));
        }
        let ok = Term::Const(Constant::ProtoList {
            elem_type: ok_elem,
            elements: vec![].into(),
        });
        assert_eq!(uni_size(&too_big_type(&ok)), 31);
        validate_program_availability(&ok, &ver(1, 0, 0), ScriptLanguage::PlutusV3, 11)
            .expect("a constant type of size 31 is within mbHeader = 32");
    }

    /// Helper: the `TypeTag` of a `Term::Const`.
    fn too_big_type(t: &Term) -> crate::term::TypeTag {
        match t {
            Term::Const(c) => c.type_tag(),
            other => panic!("expected Term::Const, got {other:?}"),
        }
    }

    /// The `Constr` TAG is a `Word64` and is NEVER bounded — not even at PV11.
    ///
    /// dugite previously bounded the tag at 1024 instead of the field count.
    /// That is a two-way consensus divergence: a real script with a large tag
    /// would be falsely REJECTED (halting chain advance, cf. #898), while one
    /// with > 1024 fields would be falsely ACCEPTED (forking from the network).
    #[test]
    fn validate_never_bounds_constr_tag_898_class() {
        for pv in [10u32, 11, 12] {
            for tag in [1025u64, 50_000, u64::MAX] {
                let t = Term::Constr {
                    tag,
                    args: vec![Rc::new(Term::Error)],
                };
                validate_program_availability(&t, &ver(1, 1, 0), ScriptLanguage::PlutusV3, pv)
                    .unwrap_or_else(|e| {
                        panic!(
                            "constr tag {tag} at PV{pv} must be accepted — the tag is \
                                never bounded by maxBoundsByPV; got {e:?}"
                        )
                    });
            }
        }
    }

    // -----------------------------------------------------------------
    // Program-version gate (`plcVersionsAvailableIn`, `mkTermToEvaluate`)
    // -----------------------------------------------------------------

    /// The seven node-diversity `uplc-conformance` vectors
    /// (`<pv>/<lang>/program/version/*`): each declares a version that
    /// cardano-node does not allow for its language at its PV.
    #[test]
    fn plc_version_gate_rejects_the_seven_conformance_vectors() {
        use ScriptLanguage::*;
        for (pv, lang, v) in [
            (10, PlutusV1, ver(1, 1, 0)),
            (10, PlutusV2, ver(1, 1, 0)),
            (10, PlutusV3, ver(2, 0, 0)),
            (11, PlutusV1, ver(2, 0, 0)),
            (11, PlutusV3, ver(1, 0, 1)),
            (11, PlutusV3, ver(1, 2, 0)),
            (11, PlutusV3, ver(2, 0, 0)),
        ] {
            let err = validate_program_availability(&Term::Error, &v, lang, pv)
                .expect_err(&format!("{v:?} as {lang:?} at PV{pv} must be rejected"));
            assert!(matches!(err, UplcError::FlatDecode(_)), "got {err:?}");
        }
    }

    /// A 1.2.0 program whose body is the one 1.2.0 feature the machine now
    /// implements (`case` on Data, conformance vector data-01) is still
    /// refused on chain at every Conway protocol version, for every
    /// language, by the program-version gate, before the CEK machine runs.
    /// Its 1.1.0 twin passes the gate where 1.1.0 is available, so the
    /// refusal is the version's, not the term's.
    #[test]
    fn plc_version_120_case_on_data_program_refused_at_conway_pvs() {
        use crate::data::Data;
        use ScriptLanguage::*;
        let term = Term::Case {
            scrutinee: Rc::new(Term::Const(Constant::Data(Rc::new(Data::constr(
                0,
                vec![],
            ))))),
            branches: vec![Rc::new(Term::Lam(Rc::new(Term::Const(Constant::Integer(
                42.into(),
            )))))],
        };
        for lang in [PlutusV1, PlutusV2, PlutusV3] {
            for pv in [9u32, 10, 11] {
                let err = validate_program_availability(&term, &ver(1, 2, 0), lang, pv)
                    .expect_err(&format!("1.2.0 as {lang:?} at PV{pv} must be refused"));
                match err {
                    UplcError::FlatDecode(m) => assert_eq!(
                        m,
                        format!(
                            "Plutus Core language version 1.2.0 is not available for \
                             ledger language {lang:?} at protocol version {pv}"
                        )
                    ),
                    other => panic!("{lang:?} PV{pv}: got {other:?}"),
                }
            }
            assert!(validate_program_availability(&term, &ver(1, 1, 0), lang, 11).is_ok());
        }
    }

    /// The whole (language, PV) table from PV5 to PV13 (plutus 1.70.0.0), written out
    /// independently of `plc_versions_introduced_in`, so a wrong entry there
    /// fails here. Candidate versions include near misses (1.0.1, 0.x, 2.0.0).
    #[test]
    fn plc_version_gate_matches_plcversionsavailablein_table() {
        use ScriptLanguage::*;
        let expected = |lang: ScriptLanguage, pv: u32| -> Vec<(u64, u64, u64)> {
            let mut out = Vec::new();
            let (v100, v110) = match lang {
                PlutusV1 => (5, 11),
                PlutusV2 => (7, 11),
                PlutusV3 => (9, 9),
                PlutusV4 => (12, 12),
            };
            if pv >= v100 {
                out.push((1, 0, 0));
            }
            if pv >= v110 {
                out.push((1, 1, 0));
            }
            // 1.2.0 is never available: plutus 1.70.0.0 (node 11.1.3) has no
            // `plcVersion120` entry for any language.
            out
        };
        let candidates = [
            (0, 0, 0),
            (0, 1, 0),
            (1, 0, 0),
            (1, 0, 1),
            (1, 1, 0),
            (1, 1, 1),
            (1, 2, 0),
            (1, 3, 0),
            (2, 0, 0),
        ];
        for lang in [PlutusV1, PlutusV2, PlutusV3, PlutusV4] {
            for pv in 5..=13 {
                let allowed = expected(lang, pv);
                for c in candidates {
                    let v = ver(c.0, c.1, c.2);
                    assert_eq!(
                        plc_version_available_in(&v, lang, pv),
                        allowed.contains(&c),
                        "{c:?} as {lang:?} at PV{pv}"
                    );
                    assert_eq!(
                        validate_program_availability(&Term::Error, &v, lang, pv).is_ok(),
                        allowed.contains(&c),
                        "validate_program_availability: {c:?} as {lang:?} at PV{pv}"
                    );
                }
            }
        }
    }

    /// A version component too large for any machine integer is decodable
    /// (Haskell `Natural`) and must be rejected by the gate, not panic.
    #[test]
    fn plc_version_gate_rejects_huge_version_components() {
        let huge = num_bigint::BigUint::from(u128::MAX) * 7u8;
        let v = (
            huge.clone(),
            num_bigint::BigUint::ZERO,
            num_bigint::BigUint::ZERO,
        );
        assert!(!plc_version_available_in(&v, ScriptLanguage::PlutusV3, 11));
        let v = (
            num_bigint::BigUint::from(1u8),
            huge,
            num_bigint::BigUint::ZERO,
        );
        assert!(!plc_version_available_in(&v, ScriptLanguage::PlutusV3, 11));
    }

    // ─────────────────────────────────────────────────────────────────
    // #845: differential round-trip property test for the flat Term
    // codec — the same motivation as `data::tests::data_cbor_round_trip_
    // is_identity`: `cargo fuzz`'s `dugite_uplc_program_decode` target
    // already fuzzes `Program::from_flat`/`to_flat` against arbitrary
    // bytes, but only under a manual `cargo +nightly fuzz run` session,
    // never as part of ordinary `cargo test`/`cargo nextest run`. This
    // exercises the identical `decode ∘ encode = id` property, generated
    // from arbitrary (bounded) `Term` TREES, entirely on stable Rust as
    // part of the normal test suite.
    // ─────────────────────────────────────────────────────────────────

    /// Recursive proptest strategy for an arbitrary (bounded) `Term`.
    /// Leaves are `Error`, a handful of `Constant` shapes, and a few
    /// representative `Builtin` ids (arity doesn't matter here — we only
    /// round-trip the flat encoding, never evaluate). The recursive case
    /// adds `Lam`/`Delay`/`Force`/`App`/`Constr`/`Case`, capped at depth
    /// 4 / 32 total nodes / up to 3 items per `Constr`/`Case` collection.
    fn arb_term() -> impl proptest::strategy::Strategy<Value = Term> {
        use proptest::prelude::*;
        let const_leaf = prop_oneof![
            any::<i64>().prop_map(|n| Term::Const(Constant::Integer(n.into()))),
            prop::collection::vec(any::<u8>(), 0..16)
                .prop_map(|b| Term::Const(Constant::ByteString(b.into()))),
            any::<bool>().prop_map(|b| Term::Const(Constant::Bool(b))),
            Just(Term::Const(Constant::Unit)),
        ];
        let builtin_leaf = prop_oneof![
            Just(Term::Builtin(BuiltinId::AddInteger)),
            Just(Term::Builtin(BuiltinId::IfThenElse)),
            Just(Term::Builtin(BuiltinId::Trace)),
        ];
        let leaf = prop_oneof![
            Just(Term::Error),
            (0u64..20).prop_map(Term::Var),
            const_leaf,
            builtin_leaf,
        ];
        leaf.prop_recursive(4, 32, 3, |inner| {
            prop_oneof![
                inner.clone().prop_map(|t| Term::Lam(Rc::new(t))),
                inner.clone().prop_map(|t| Term::Delay(Rc::new(t))),
                inner.clone().prop_map(|t| Term::Force(Rc::new(t))),
                (inner.clone(), inner.clone()).prop_map(|(f, a)| Term::App(Rc::new(f), Rc::new(a))),
                (0u64..200, prop::collection::vec(inner.clone(), 0..3)).prop_map(|(tag, args)| {
                    Term::Constr {
                        tag,
                        args: args.into_iter().map(Rc::new).collect(),
                    }
                }),
                (inner.clone(), prop::collection::vec(inner.clone(), 0..3)).prop_map(
                    |(scrutinee, branches)| Term::Case {
                        scrutinee: Rc::new(scrutinee),
                        branches: branches.into_iter().map(Rc::new).collect(),
                    }
                ),
            ]
        })
    }

    // -----------------------------------------------------------------------
    // `(array T)` and `value` constants (universe tags 12 and 13)
    // -----------------------------------------------------------------------
    //
    // Haskell: IntersectMBO/plutus @ 83fb488e05046a3698d0a80013c5fa76be2c0cf2
    // (plutus-core 1.70.0.0, shipped by cardano-node 11.1.3),
    // `PlutusCore/Default/Universe.hs` `encodeUni`/`withDecodedUni`
    // (`12 -> k DefaultUniProtoArray`, `13 -> k DefaultUniValue`) and
    // `PlutusCore/Value.hs` `Flat Value` / `buildValueWith`.

    use crate::term::{Constant as C, TypeTag as TT};
    use std::collections::BTreeMap;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// Decode `bytes` as a program, assert it re-encodes to the same bytes,
    /// and return its term.
    fn decode_round_trip(bytes: &[u8]) -> Term {
        let p = crate::program::Program::from_flat(bytes).expect("corpus program must decode");
        assert_eq!(
            p.to_flat().expect("re-encode"),
            bytes,
            "flat encoding must round-trip byte-for-byte"
        );
        p.term
    }

    /// `node-diversity uplc-conformance` `builtin/constant/array/emptyArray.flat`:
    /// `(program 1.1.0 (con (array integer) []))`.
    #[test]
    fn corpus_empty_array_decodes_and_round_trips() {
        let t = decode_round_trip(&hex("0101004bf201"));
        assert_eq!(
            t,
            Term::Const(C::Array {
                elem_type: TT::Integer,
                elements: vec![].into()
            })
        );
    }

    /// `.../constant/array/unitArray.flat`:
    /// `(program 1.1.0 (con (array unit) [(), (), (), (), ()]))` — unit
    /// elements are zero-width, so only the cons bits carry the length.
    #[test]
    fn corpus_unit_array_decodes_and_round_trips() {
        let t = decode_round_trip(&hex("0101004bf26f81"));
        assert_eq!(
            t,
            Term::Const(C::Array {
                elem_type: TT::Unit,
                elements: vec![C::Unit; 5].into()
            })
        );
    }

    /// `.../semantics/valueData/multi-currency.flat`:
    /// `[(builtin valueData) (con value [(#aa, [(#aa, 1)]), (#bb, [(#bb, 2)])])]`.
    #[test]
    fn corpus_value_constant_decodes_and_round_trips() {
        let t = decode_round_trip(&hex("01000037c49d4101aa008101aa00024101bb008101bb000401"));
        let Term::App(_, arg) = &t else {
            panic!("expected an application, got {t:?}")
        };
        let mut expected = BTreeMap::new();
        expected.insert(vec![0xaa], BTreeMap::from([(vec![0xaa], 1i128)]));
        expected.insert(vec![0xbb], BTreeMap::from([(vec![0xbb], 2i128)]));
        assert_eq!(**arg, Term::Const(C::Value(expected.into())));
    }

    /// Encode `(con value …)` from a RAW entry list, preserving whatever
    /// order, duplicates and zero entries the caller gives — the encoder for
    /// `Constant::Value` cannot express non-canonical input.
    type RawValueEntry = (Vec<u8>, Vec<(Vec<u8>, BigInt)>);

    fn raw_value_constant(entries: &[RawValueEntry]) -> Vec<u8> {
        let mut w = BitWriter::new();
        encode_type_tag(&mut w, &TT::Value).unwrap();
        for (currency, inner) in entries {
            w.write_bit(true);
            w.write_bytestring(currency).unwrap();
            for (token, qty) in inner {
                w.write_bit(true);
                w.write_bytestring(token).unwrap();
                write_integer_bigint(&mut w, qty).unwrap();
            }
            w.write_bit(false);
        }
        w.write_bit(false);
        w.finish()
    }

    fn decode_raw(bytes: &[u8]) -> FlatResult<Constant> {
        decode_constant(&mut BitReader::new(bytes))
    }

    fn entry(c: &[u8], inner: &[(&[u8], i128)]) -> RawValueEntry {
        (
            c.to_vec(),
            inner
                .iter()
                .map(|(t, q)| (t.to_vec(), BigInt::from(*q)))
                .collect(),
        )
    }

    /// Every `buildValueWith` / `K` / `Quantity` failure is a decode failure.
    #[test]
    fn value_constant_rejects_every_non_canonical_payload() {
        let cases: Vec<(&str, Vec<RawValueEntry>)> = vec![
            (
                "duplicate currency",
                vec![entry(b"a", &[(b"t", 1)]), entry(b"a", &[(b"u", 1)])],
            ),
            (
                "descending currency",
                vec![entry(b"b", &[(b"t", 1)]), entry(b"a", &[(b"t", 1)])],
            ),
            (
                "prefix currency after its extension",
                vec![entry(b"ab", &[(b"t", 1)]), entry(b"a", &[(b"t", 1)])],
            ),
            (
                "duplicate token",
                vec![entry(b"a", &[(b"t", 1), (b"t", 2)])],
            ),
            (
                "descending token",
                vec![entry(b"a", &[(b"u", 1), (b"t", 2)])],
            ),
            ("zero quantity", vec![entry(b"a", &[(b"t", 0)])]),
            ("empty inner map", vec![entry(b"a", &[])]),
            ("33-byte currency", vec![entry(&[0xaa; 33], &[(b"t", 1)])]),
            ("33-byte token", vec![entry(b"a", &[(&[0xaa; 33], 1)])]),
            (
                "quantity 2^127",
                vec![(
                    b"a".to_vec(),
                    vec![(b"t".to_vec(), BigInt::from(1) << 127u32)],
                )],
            ),
            (
                "quantity -2^127 - 1",
                vec![(
                    b"a".to_vec(),
                    vec![(b"t".to_vec(), -(BigInt::from(1) << 127u32) - 1)],
                )],
            ),
        ];
        for (name, entries) in cases {
            let err = decode_raw(&raw_value_constant(&entries))
                .expect_err(&format!("{name}: must be rejected"));
            assert!(
                matches!(err, UplcError::FlatDecode(_)),
                "{name}: expected FlatDecode, got {err:?}"
            );
        }
    }

    /// The boundary cases Haskell accepts: empty value, empty and 32-byte
    /// keys, negative quantities, and both signed-128 extremes.
    #[test]
    fn value_constant_accepts_canonical_boundaries() {
        assert_eq!(
            decode_raw(&raw_value_constant(&[])).unwrap(),
            C::Value(BTreeMap::new().into())
        );
        let entries = vec![
            entry(b"", &[(b"", i128::MIN)]),
            entry(b"a", &[(b"t", -1), (&[0xff; 32], i128::MAX)]),
            entry(&[0xff; 32], &[(b"t", 7)]),
        ];
        let C::Value(v) = decode_raw(&raw_value_constant(&entries)).unwrap() else {
            panic!("expected a value constant")
        };
        assert_eq!(v.len(), 3);
        assert_eq!(v.amount(b"a", &[0xff; 32]), i128::MAX);
        assert_eq!(v.amount(&[], &[]), i128::MIN);
        // And our own encoder emits exactly the canonical bytes back.
        let mut w = BitWriter::new();
        encode_constant(&mut w, &C::Value(v)).unwrap();
        assert_eq!(w.finish(), raw_value_constant(&entries));
    }

    /// Universe-tag shapes around tag 12: `array` is a one-argument type
    /// constructor, so a bare or doubly-applied `12` is ill-kinded, and 14/15
    /// are still unknown (`withDecodedUni`'s `_ -> empty`).
    #[test]
    fn array_universe_tag_kind_checks() {
        fn with_atoms(atoms: &[u8]) -> Vec<u8> {
            let mut w = BitWriter::new();
            for &a in atoms {
                w.write_bit(true);
                w.write_bits8(a, CONST_TAG_WIDTH).unwrap();
            }
            w.write_bit(false);
            w.write_bit(false); // empty list/array payload
            w.finish()
        }
        for bad in [&[12][..], &[7, 12, 12], &[7, 12], &[7, 0, 12], &[14], &[15]] {
            assert!(
                matches!(decode_raw(&with_atoms(bad)), Err(UplcError::FlatDecode(_))),
                "atoms {bad:?} must be rejected"
            );
        }
        // array (list integer) and list (array integer) are both well-kinded.
        assert_eq!(
            decode_raw(&with_atoms(&[7, 12, 7, 5, 0])).unwrap(),
            C::Array {
                elem_type: TT::List(std::rc::Rc::new(TT::Integer)),
                elements: vec![].into()
            }
        );
        assert_eq!(
            decode_raw(&with_atoms(&[7, 5, 7, 12, 0])).unwrap(),
            C::ProtoList {
                elem_type: TT::Array(std::rc::Rc::new(TT::Integer)),
                elements: vec![].into()
            }
        );
    }

    /// `scriptCBORDecoder` gates these constants by NOTHING but the
    /// `defaultUniSize <= mbHeader` bound: every ledger language at every
    /// protocol version from its introduction accepts them.
    #[test]
    fn array_and_value_constants_are_not_language_or_pv_gated() {
        let consts = [
            Term::Const(C::Value(BTreeMap::new().into())),
            Term::Const(C::Array {
                elem_type: TT::Integer,
                elements: vec![C::Integer(1.into())].into(),
            }),
        ];
        for t in &consts {
            for (lang, from) in [
                (ScriptLanguage::PlutusV1, 5),
                (ScriptLanguage::PlutusV2, 7),
                (ScriptLanguage::PlutusV3, 9),
                (ScriptLanguage::PlutusV4, 12),
            ] {
                for pv in from..=12 {
                    // Only versions the program-version gate allows here, so a
                    // rejection can only come from the constant.
                    for v in [ver(1, 0, 0), ver(1, 1, 0)]
                        .into_iter()
                        .filter(|v| plc_version_available_in(v, lang, pv))
                    {
                        validate_program_availability(t, &v, lang, pv).unwrap_or_else(|e| {
                            panic!("{lang:?} at PV{pv} must accept {t:?}: {e:?}")
                        });
                    }
                }
            }
        }
        // The size bound still applies from PV11: array^16 integer has size 33.
        let mut ty = TT::Integer;
        for _ in 0..15 {
            ty = TT::Array(std::rc::Rc::new(ty));
        }
        let deep = Term::Const(C::Array {
            elem_type: ty,
            elements: vec![].into(),
        });
        assert_eq!(uni_size(&too_big_type(&deep)), 33);
        assert!(
            validate_program_availability(&deep, &ver(1, 1, 0), ScriptLanguage::PlutusV3, 11)
                .is_err()
        );
        validate_program_availability(&deep, &ver(1, 1, 0), ScriptLanguage::PlutusV3, 10)
            .expect("mbHeader is unbounded below PV11");
    }

    proptest::proptest! {
        /// `decode_term(encode_term(t))` must be the identity for any
        /// (bounded) `Term` — the flat-codec analogue of `Data`'s
        /// serialiseData round-trip property, and the property a decoder/
        /// encoder asymmetry (a historical source of script-hash
        /// divergences per `dugite_uplc_program_decode`'s fuzz-target doc
        /// comment) would break.
        #[test]
        fn term_flat_round_trip_is_identity(t in arb_term()) {
            let mut w = BitWriter::new();
            encode_term(&mut w, &t).expect("encode must not fail on a well-formed Term");
            let bytes = w.finish();
            let mut r = BitReader::new(&bytes);
            let decoded = decode_term(&mut r).expect("decode must not fail on our own encoder's output");
            proptest::prop_assert_eq!(&decoded, &t, "decode_term(encode_term(t)) must equal t");
        }
    }
}
