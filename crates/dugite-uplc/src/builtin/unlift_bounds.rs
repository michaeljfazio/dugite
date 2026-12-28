//! Bounded `CInteger` / `CByteString` builtin arguments.
//!
//! Under the post-van-Rossem semantics variants D and E (PV 11) and F and G
//! (PV 12 and later) the Plutus builtins listed below no longer unlift their
//! arguments as unbounded `Integer` / `ByteString` but as the Cardano on-chain
//! newtypes `CInteger` / `CByteString`. The bound is enforced while the
//! argument is read, before the builtin is costed and before its body runs, so
//! a violation is an evaluation failure that charges the builtin nothing.
//!
//! ## Haskell source (plutus-core 1.71.0.0, the version cardano-node 11.2.x pins)
//!
//! * `PlutusCore/Default/Universe/Cardano.hs`:
//!   `maxBoundInteger = shiftL 1 262143 - 1`,
//!   `minBoundInteger = negate (shiftL 1 262143)`,
//!   `maxBoundByteString = 65536`.
//! * `PlutusCore/Default/Universe.hs` L893-942: `ReadKnownIn ... CInteger`
//!   throws `operationalUnliftingError "Integer out of bounds"` outside those
//!   bounds; `ReadKnownIn ... CByteString` throws
//!   `operationalUnliftingError "ByteString overflow"` above 65536 bytes.
//!   (`MakeKnownIn` has the same checks, but no builtin RETURNS a `CInteger` or
//!   `CByteString`: every result type is plain `Integer` / `ByteString`, so
//!   results are never bounded.)
//! * `PlutusCore/Default/Builtins.hs`: the per-builtin `...D` denotations that
//!   take `CInteger` / `CByteString`, guarded by `ensurableInteger` (D, E) and
//!   `ensurableByteString` (D, E, F, G), L2806-2820.
//!
//! The bound applies to the value of a builtin ARGUMENT only. A script may
//! carry a larger constant, produce a larger value with a builtin, or embed
//! one in `Data`, and it fails only where such a value reaches one of the
//! argument positions below. `equalsInteger` and `lengthOfByteString` are not
//! in the list: Haskell keeps their plain `Integer` / `ByteString` types.

use crate::builtin::semantics::SemanticsVariant;
use crate::machine::value::Value;
use crate::term::{BuiltinId, Constant};
use crate::UplcError;
use num_bigint::BigInt;

/// `maxBoundByteString`: the longest `CByteString` argument, in bytes.
pub const MAX_BOUND_BYTE_STRING: usize = 65_536;

/// The exponent of `maxBoundInteger = 2^262143 - 1` and
/// `minBoundInteger = -2^262143`.
pub const INTEGER_BOUND_BITS: u64 = 262_143;

/// Which positions of a builtin's value arguments are bounded.
#[derive(Clone, Copy)]
struct Bounded {
    /// `CInteger` argument positions (variants D and E only).
    integers: &'static [usize],
    /// `CByteString` argument positions (variants D, E, F and G).
    byte_strings: &'static [usize],
}

const NONE: &[usize] = &[];

/// The bounded argument positions of `id` under `variant`, per the Haskell
/// denotations cited in the module docs.
fn bounded_positions(id: BuiltinId, variant: SemanticsVariant) -> Bounded {
    use BuiltinId::*;
    let (integers, byte_strings): (&'static [usize], &'static [usize]) = match id {
        // `*D :: CInteger -> CInteger -> ...` (ensurableInteger).
        AddInteger | SubtractInteger | MultiplyInteger | DivideInteger | QuotientInteger
        | RemainderInteger | ModInteger | LessThanInteger | LessThanEqualsInteger => {
            (&[0, 1], NONE)
        }
        // `consByteStringMeaning_V1` is the lenient (V1/V2) meaning, used by D
        // and F: `CInteger -> CByteString` under D, `Integer -> CByteString`
        // under F. `_V2` (E, G) takes a `Word8`, which is no `CInteger`.
        ConsByteString => (
            if variant == SemanticsVariant::D {
                &[0]
            } else {
                NONE
            },
            &[1],
        ),
        AppendByteString
        | EqualsByteString
        | LessThanByteString
        | LessThanEqualsByteString => (NONE, &[0, 1]),
        SliceByteString => (NONE, &[2]),
        IndexByteString
        | Sha2_256
        | Sha3_256
        | Blake2b_256
        | Blake2b_224
        | Keccak_256
        | Ripemd_160
        | DecodeUtf8
        | ComplementByteString
        | ReadBit
        | CountSetBits
        | FindFirstSetBit
        // `hashToGroup :: CByteString -> ByteString -> ...`: the message only.
        | Bls12_381_G1_HashToGroup
        | Bls12_381_G2_HashToGroup => (NONE, &[0]),
        // `verify...D :: ByteString -> CByteString -> ByteString -> ...`: the
        // message only, not the key or the signature. ECDSA is unchanged.
        VerifyEd25519Signature | VerifySchnorrSecp256k1Signature => (NONE, &[1]),
        // `byteStringToIntegerD :: Bool -> CByteString -> Integer`.
        ByteStringToInteger => (NONE, &[1]),
        // `andByteStringD :: Bool -> CByteString -> CByteString -> ...`.
        AndByteString | OrByteString | XorByteString => (NONE, &[1, 2]),
        _ => (NONE, NONE),
    };
    Bounded {
        integers: if variant.ensurable_integer() {
            integers
        } else {
            NONE
        },
        byte_strings: if variant.ensurable_byte_string() {
            byte_strings
        } else {
            NONE
        },
    }
}

/// Whether `n` is within `-2^262143 ..= 2^262143 - 1`.
fn integer_in_bounds(n: &BigInt) -> bool {
    let bits = n.bits();
    if bits <= INTEGER_BOUND_BITS {
        return true;
    }
    // The one value of 262144 bits that is in range is `-2^262143`.
    bits == INTEGER_BOUND_BITS + 1
        && n.sign() == num_bigint::Sign::Minus
        && n.magnitude().trailing_zeros() == Some(INTEGER_BOUND_BITS)
}

/// Enforce the `CInteger` / `CByteString` argument bounds of `id` under
/// `variant` on the saturated `args`.
///
/// Called before the builtin is costed: Haskell reads (unlifts) each argument
/// first, so an out-of-bounds argument fails the evaluation without charging
/// the builtin. An argument of the wrong type is left to the denotation, which
/// reports it.
pub fn check_unlift_bounds(
    id: BuiltinId,
    args: &[Value],
    variant: SemanticsVariant,
) -> Result<(), UplcError> {
    let bounded = bounded_positions(id, variant);
    for &i in bounded.integers {
        if let Some(Value::Const(Constant::Integer(n))) = args.get(i) {
            if !integer_in_bounds(n) {
                return Err(UplcError::BuiltinTypeError {
                    builtin: id.name(),
                    reason: "Integer out of bounds".to_string(),
                });
            }
        }
    }
    for &i in bounded.byte_strings {
        if let Some(Value::Const(Constant::ByteString(b))) = args.get(i) {
            if b.len() > MAX_BOUND_BYTE_STRING {
                return Err(UplcError::BuiltinTypeError {
                    builtin: id.name(),
                    reason: "ByteString overflow".to_string(),
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use num_bigint::BigInt;

    fn int(n: BigInt) -> Value {
        Value::Const(Constant::Integer(n.into()))
    }
    fn bs(len: usize) -> Value {
        Value::Const(Constant::ByteString(vec![0u8; len].into()))
    }
    fn pow2(e: u64) -> BigInt {
        BigInt::from(1) << e
    }

    #[test]
    fn integer_bound_is_exactly_the_cardano_range() {
        let max = pow2(INTEGER_BOUND_BITS) - 1;
        let min = -pow2(INTEGER_BOUND_BITS);
        assert!(integer_in_bounds(&max));
        assert!(integer_in_bounds(&min));
        assert!(!integer_in_bounds(&(max.clone() + 1)));
        assert!(!integer_in_bounds(&(min.clone() - 1)));
        assert!(integer_in_bounds(&BigInt::from(0)));
        assert!(integer_in_bounds(&BigInt::from(-1)));
        // 2^262144 - 1 is far outside, and so is -(2^262143 + 1).
        assert!(!integer_in_bounds(&(pow2(INTEGER_BOUND_BITS + 1) - 1)));
        assert!(!integer_in_bounds(
            &-(pow2(INTEGER_BOUND_BITS) + BigInt::from(1))
        ));
    }

    #[test]
    fn byte_string_bound_is_65536_inclusive() {
        use SemanticsVariant::*;
        for v in [D, E, F, G] {
            assert!(
                check_unlift_bounds(BuiltinId::EqualsByteString, &[bs(65_536), bs(65_536)], v)
                    .is_ok()
            );
            assert!(
                check_unlift_bounds(BuiltinId::EqualsByteString, &[bs(65_536), bs(65_537)], v)
                    .is_err()
            );
            assert!(check_unlift_bounds(
                BuiltinId::IndexByteString,
                &[bs(65_537), int(0.into())],
                v
            )
            .is_err());
        }
    }

    #[test]
    fn nothing_is_bounded_before_van_rossem() {
        use SemanticsVariant::*;
        let big = bs(MAX_BOUND_BYTE_STRING + 1);
        let huge = int(pow2(INTEGER_BOUND_BITS));
        for v in [A, B, C] {
            assert!(check_unlift_bounds(
                BuiltinId::EqualsByteString,
                &[big.clone(), big.clone()],
                v
            )
            .is_ok());
            assert!(
                check_unlift_bounds(BuiltinId::AddInteger, &[huge.clone(), int(0.into())], v)
                    .is_ok()
            );
        }
    }

    #[test]
    fn integer_bound_applies_to_d_and_e_only() {
        use SemanticsVariant::*;
        let huge = int(pow2(INTEGER_BOUND_BITS));
        for (v, bounded) in [(D, true), (E, true), (F, false), (G, false)] {
            let r = check_unlift_bounds(BuiltinId::AddInteger, &[huge.clone(), int(0.into())], v);
            assert_eq!(r.is_err(), bounded, "{v:?}");
        }
    }

    #[test]
    fn equals_integer_and_length_are_never_bounded() {
        use SemanticsVariant::*;
        let huge = int(pow2(INTEGER_BOUND_BITS));
        for v in [D, E, F, G] {
            assert!(check_unlift_bounds(
                BuiltinId::EqualsInteger,
                &[huge.clone(), huge.clone()],
                v
            )
            .is_ok());
            assert!(check_unlift_bounds(
                BuiltinId::LengthOfByteString,
                &[bs(MAX_BOUND_BYTE_STRING + 1)],
                v
            )
            .is_ok());
        }
    }

    #[test]
    fn only_the_cbytestring_position_of_signatures_and_hash_to_group_is_bounded() {
        use SemanticsVariant::*;
        let big = bs(MAX_BOUND_BYTE_STRING + 1);
        // ed25519: (pk, msg, sig) -> only the message.
        assert!(check_unlift_bounds(
            BuiltinId::VerifyEd25519Signature,
            &[big.clone(), bs(0), big.clone()],
            E
        )
        .is_ok());
        assert!(check_unlift_bounds(
            BuiltinId::VerifyEd25519Signature,
            &[bs(0), big.clone(), bs(0)],
            E
        )
        .is_err());
        // hashToGroup: (msg, dst) -> only the message.
        assert!(check_unlift_bounds(
            BuiltinId::Bls12_381_G1_HashToGroup,
            &[bs(0), big.clone()],
            G
        )
        .is_ok());
        assert!(check_unlift_bounds(
            BuiltinId::Bls12_381_G1_HashToGroup,
            &[big.clone(), bs(0)],
            G
        )
        .is_err());
        // ECDSA is not bounded.
        assert!(check_unlift_bounds(
            BuiltinId::VerifyEcdsaSecp256k1Signature,
            &[bs(0), big.clone(), bs(0)],
            D
        )
        .is_ok());
    }

    #[test]
    fn cons_byte_string_integer_bound_is_variant_d_only() {
        use SemanticsVariant::*;
        let huge = int(pow2(INTEGER_BOUND_BITS));
        let args = [huge, bs(0)];
        assert!(check_unlift_bounds(BuiltinId::ConsByteString, &args, D).is_err());
        // E and G take a `Word8` (rejected by the denotation, not this check);
        // F takes a plain `Integer`.
        for v in [E, F, G] {
            assert!(
                check_unlift_bounds(BuiltinId::ConsByteString, &args, v).is_ok(),
                "{v:?}"
            );
        }
        // The ByteString position is bounded under all four.
        for v in [D, E, F, G] {
            assert!(check_unlift_bounds(
                BuiltinId::ConsByteString,
                &[int(1.into()), bs(MAX_BOUND_BYTE_STRING + 1)],
                v
            )
            .is_err());
        }
    }

    /// The complete Haskell list (plutus-core 1.71.0.0 `Builtins.hs`): for
    /// every builtin, the `CInteger` and `CByteString` argument positions.
    /// Every other builtin in the wire table must accept over-bound values in
    /// every position. `consByteString`'s integer is a `CInteger` under D only.
    #[test]
    fn the_bounded_positions_are_exactly_the_haskell_list() {
        use BuiltinId::*;
        use SemanticsVariant::*;
        // (builtin, arity, CInteger positions, CByteString positions)
        let table: &[(BuiltinId, usize, &[usize], &[usize])] = &[
            (AddInteger, 2, &[0, 1], &[]),
            (SubtractInteger, 2, &[0, 1], &[]),
            (MultiplyInteger, 2, &[0, 1], &[]),
            (DivideInteger, 2, &[0, 1], &[]),
            (QuotientInteger, 2, &[0, 1], &[]),
            (RemainderInteger, 2, &[0, 1], &[]),
            (ModInteger, 2, &[0, 1], &[]),
            (LessThanInteger, 2, &[0, 1], &[]),
            (LessThanEqualsInteger, 2, &[0, 1], &[]),
            (AppendByteString, 2, &[], &[0, 1]),
            (SliceByteString, 3, &[], &[2]),
            (IndexByteString, 2, &[], &[0]),
            (EqualsByteString, 2, &[], &[0, 1]),
            (LessThanByteString, 2, &[], &[0, 1]),
            (LessThanEqualsByteString, 2, &[], &[0, 1]),
            (Sha2_256, 1, &[], &[0]),
            (Sha3_256, 1, &[], &[0]),
            (Blake2b_256, 1, &[], &[0]),
            (VerifyEd25519Signature, 3, &[], &[1]),
            (VerifySchnorrSecp256k1Signature, 3, &[], &[1]),
            (DecodeUtf8, 1, &[], &[0]),
            (Bls12_381_G1_HashToGroup, 2, &[], &[0]),
            (Bls12_381_G2_HashToGroup, 2, &[], &[0]),
            (Keccak_256, 1, &[], &[0]),
            (Blake2b_224, 1, &[], &[0]),
            (ByteStringToInteger, 2, &[], &[1]),
            (AndByteString, 3, &[], &[1, 2]),
            (OrByteString, 3, &[], &[1, 2]),
            (XorByteString, 3, &[], &[1, 2]),
            (ComplementByteString, 1, &[], &[0]),
            (ReadBit, 2, &[], &[0]),
            (CountSetBits, 1, &[], &[0]),
            (FindFirstSetBit, 1, &[], &[0]),
            (Ripemd_160, 1, &[], &[0]),
        ];
        let over_int = || int(pow2(INTEGER_BOUND_BITS));
        let over_bs = || bs(MAX_BOUND_BYTE_STRING + 1);
        for variant in [D, E, F, G] {
            let ints_apply = variant.ensurable_integer();
            // consByteString: CByteString at 1 always; CInteger at 0 under D.
            let mut rows: Vec<(BuiltinId, usize, Vec<usize>, Vec<usize>)> = table
                .iter()
                .map(|(id, n, i, b)| (*id, *n, i.to_vec(), b.to_vec()))
                .collect();
            rows.push((
                ConsByteString,
                2,
                if variant == D { vec![0] } else { vec![] },
                vec![1],
            ));
            let listed: std::collections::HashSet<BuiltinId> = rows.iter().map(|r| r.0).collect();
            for (id, arity, ints, bss) in &rows {
                for pos in 0..*arity {
                    for (kind, over) in [("int", over_int()), ("bs", over_bs())] {
                        let mut args: Vec<Value> = (0..*arity).map(|_| int(0.into())).collect();
                        args[pos] = over;
                        let expect_err = match kind {
                            "int" => ints_apply && ints.contains(&pos),
                            _ => bss.contains(&pos),
                        };
                        let r = check_unlift_bounds(*id, &args, variant);
                        assert_eq!(
                            r.is_err(),
                            expect_err,
                            "{id:?} arg {pos} {kind} under {variant:?}"
                        );
                    }
                }
            }
            // No other builtin is bounded anywhere.
            for raw in 0u8..=127 {
                let Ok(id) = BuiltinId::from_u8(raw) else {
                    continue;
                };
                if listed.contains(&id) {
                    continue;
                }
                for over in [over_int(), over_bs()] {
                    let args = vec![over; 7];
                    assert!(
                        check_unlift_bounds(id, &args, variant).is_ok(),
                        "{id:?} must not be bounded under {variant:?}"
                    );
                }
            }
        }
    }
}
