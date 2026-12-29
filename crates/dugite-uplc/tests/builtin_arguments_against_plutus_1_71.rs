//! Arguments that `cardano-node` 11.2.4 (plutus-core 1.71.0.0) refuses or
//! accepts and that plutus's conformance cases do not cover.
//!
//! The verdicts at protocol version 11 were measured with the `cardano-cli` of
//! that release (`transaction calculate-plutus-script-cost offline`), one
//! minting script per case.

use dugite_uplc::cost_models::CostModels;
use dugite_uplc::eval_redeemer::{eval_script_bytes_gated, ProgramEvalError};
use dugite_uplc::machine::{ExBudget, Value};
use dugite_uplc::redeemer_resolve::ScriptLanguage::{self, PlutusV1, PlutusV2, PlutusV3};
use dugite_uplc::term::{BuiltinId, TypeTag};
use dugite_uplc::{Constant, Program, Term};
use num_bigint::BigInt;
use std::rc::Rc;

/// The value of the term, or `None` if its evaluation fails.
fn eval(language: ScriptLanguage, pv: u32, term: Term) -> Option<Value> {
    let bytes = Program {
        version: Program::version_triple(1, 0, 0),
        term,
    }
    .to_cbor()
    .expect("encode");
    let models = CostModels {
        plutus_v1: Some(vec![1; 332]),
        plutus_v2: Some(vec![1; 332]),
        plutus_v3: Some(vec![1; 350]),
        plutus_v4: None,
    };
    let budget = ExBudget {
        cpu: i64::MAX / 2,
        mem: i64::MAX / 2,
    };
    match eval_script_bytes_gated(&bytes, language, pv, &models, budget) {
        Ok(outcome) => Some(outcome.value),
        Err(ProgramEvalError::Eval { .. }) => None,
        Err(other) => panic!("the script did not run: {other:?}"),
    }
}

fn run(language: ScriptLanguage, pv: u32, term: Term) -> bool {
    eval(language, pv, term).is_some()
}

fn call(id: BuiltinId, args: impl IntoIterator<Item = Constant>) -> Term {
    args.into_iter().fold(Term::Builtin(id), |f, a| {
        Term::App(Rc::new(f), Rc::new(Term::Const(a)))
    })
}

fn int(i: BigInt) -> Constant {
    Constant::Integer(i.into())
}

fn empty_list(elem_type: TypeTag) -> Constant {
    Constant::ProtoList {
        elem_type,
        elements: Vec::new().into(),
    }
}

/// A value of `count` tokens of one policy, `amount` of each.
fn value(count: u32, amount: i128) -> Constant {
    let tokens = (0..count).map(|t| (t.to_be_bytes().to_vec(), amount));
    let policies = (count > 0).then(|| (vec![1], tokens.collect()));
    Constant::Value(
        policies
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>()
            .into(),
    )
}

/// Value.hs `scaleQuantity`: `quantity (x * y)`, so the product is bounded and
/// the factor is not.
#[test]
fn scale_value_bounds_the_product_and_not_the_factor() {
    let scale =
        |factor: BigInt, v| run(PlutusV3, 11, call(BuiltinId::ScaleValue, [int(factor), v]));
    let two_127: BigInt = BigInt::from(1) << 127;
    assert!(scale(two_127.clone(), value(0, 0)), "2^127 * nothing");
    assert!(scale(two_127.clone(), value(1, -1)), "2^127 * -1 = -2^127");
    assert!(!scale(two_127.clone(), value(1, 1)), "2^127 * 1");
    assert!(!scale(two_127.clone(), value(1, -2)), "2^127 * -2");
    assert!(scale(-two_127.clone(), value(1, 1)), "-2^127 * 1");
    assert!(!scale(-two_127.clone(), value(1, -1)), "-2^127 * -1");
    assert!(
        scale(-(BigInt::from(1) * BigInt::from(2).pow(327)), value(0, 0)),
        "-2^327 * nothing"
    );
}

/// `scaleValue 0 v = empty`: no entry of amount zero stays behind.
#[test]
fn scale_value_by_zero_is_the_empty_value() {
    let term = call(BuiltinId::ScaleValue, [int(0.into()), value(3, 5)]);
    let empty = Value::Const(value(0, 0));
    assert_eq!(eval(PlutusV3, 11, term), Some(empty));
}

/// Value.hs `valueDataMaxSize = 40_000`, by the number of tokens.
#[test]
fn value_data_takes_at_most_40000_tokens() {
    let value_data = |count| run(PlutusV3, 11, call(BuiltinId::ValueData, [value(count, 1)]));
    assert!(value_data(40_000));
    assert!(!value_data(40_001));
}

/// KnownType.hs `readKnownConstant` compares the whole type of the constant, so
/// a list argument of a fixed type must have it also when it is empty.
#[test]
fn an_empty_list_of_the_wrong_type_is_no_argument() {
    use BuiltinId::{ConstrData, ListData, MapData, WriteBits};
    let data_pair = || TypeTag::Pair(Rc::new(TypeTag::Data), Rc::new(TypeTag::Data));
    let bits = |t| {
        let bytes = Constant::ByteString(vec![1].into());
        call(WriteBits, [bytes, empty_list(t), Constant::Bool(true)])
    };
    let constr = |t| call(ConstrData, [int(0.into()), empty_list(t)]);
    let list = |t| call(ListData, [empty_list(t)]);
    let map = |t| call(MapData, [empty_list(t)]);

    // From the first version of each language that has the builtin.
    for (lang, pv) in [(PlutusV1, 5), (PlutusV2, 7), (PlutusV3, 9), (PlutusV3, 11)] {
        assert!(run(lang, pv, constr(TypeTag::Data)), "{lang:?} {pv}");
        assert!(!run(lang, pv, constr(TypeTag::Integer)), "{lang:?} {pv}");
        assert!(run(lang, pv, list(TypeTag::Data)), "{lang:?} {pv}");
        assert!(!run(lang, pv, list(data_pair())), "{lang:?} {pv}");
        assert!(run(lang, pv, map(data_pair())), "{lang:?} {pv}");
        assert!(!run(lang, pv, map(TypeTag::Data)), "{lang:?} {pv}");
    }
    for (lang, pv) in [(PlutusV3, 10), (PlutusV3, 11), (PlutusV1, 11)] {
        assert!(run(lang, pv, bits(TypeTag::Integer)), "{lang:?} {pv}");
        assert!(!run(lang, pv, bits(TypeTag::ByteString)), "{lang:?} {pv}");
    }
}

/// `scalarMulE` (`Crypto/BLS12_381/G1.hs`, `G2.hs`) with the bounds of `Bounds.hs`: a signed integer
/// of 512 bytes, in every language from version 11. `scalarMul` had no bound before.
#[test]
fn scalar_mul_takes_a_scalar_of_at_most_512_bytes_from_version_11() {
    use BuiltinId::{
        Bls12_381_G1_HashToGroup, Bls12_381_G1_ScalarMul, Bls12_381_G2_HashToGroup,
        Bls12_381_G2_ScalarMul,
    };
    let bound: BigInt = BigInt::from(1) << 4095;
    let bytes = |b: u8| Constant::ByteString(vec![b].into());
    for (mul, hash) in [
        (Bls12_381_G1_ScalarMul, Bls12_381_G1_HashToGroup),
        (Bls12_381_G2_ScalarMul, Bls12_381_G2_HashToGroup),
    ] {
        let mul = |scalar: BigInt| {
            let point = call(hash, [bytes(0xaa), bytes(1)]);
            Term::App(Rc::new(call(mul, [int(scalar)])), Rc::new(point))
        };
        for (lang, pv) in [
            (PlutusV3, 9),
            (PlutusV3, 10),
            (PlutusV1, 11),
            (PlutusV2, 11),
            (PlutusV3, 11),
        ] {
            assert!(run(lang, pv, mul(&bound - 1i32)), "{lang:?} {pv}");
            assert!(run(lang, pv, mul(-&bound)), "{lang:?} {pv}");
            assert_eq!(run(lang, pv, mul(bound.clone())), pv < 11, "{lang:?} {pv}");
            assert_eq!(run(lang, pv, mul(-&bound - 1i32)), pv < 11, "{lang:?} {pv}");
        }
    }
}

/// `multiScalarMul` asks the bounds of every scalar (`any msmScalarOutOfBounds ss`), before the
/// lists are zipped, so also of a scalar that has no point.
#[test]
fn multi_scalar_mul_bounds_a_scalar_without_a_point() {
    use BuiltinId::{Bls12_381_G1_MultiScalarMul, Bls12_381_G2_MultiScalarMul};
    let bound: BigInt = BigInt::from(1) << 4095;
    for (id, point) in [
        (Bls12_381_G1_MultiScalarMul, TypeTag::Bls12_381G1Element),
        (Bls12_381_G2_MultiScalarMul, TypeTag::Bls12_381G2Element),
    ] {
        let mul = |scalar: BigInt| {
            let scalars = Constant::ProtoList {
                elem_type: TypeTag::Integer,
                elements: vec![int(scalar)].into(),
            };
            call(id, [scalars, empty_list(point.clone())])
        };
        for lang in [PlutusV1, PlutusV2, PlutusV3] {
            assert!(run(lang, 11, mul(&bound - 1i32)), "{id:?} {lang:?}");
            assert!(run(lang, 11, mul(-&bound)), "{id:?} {lang:?}");
            assert!(!run(lang, 11, mul(bound.clone())), "{id:?} {lang:?}");
            assert!(!run(lang, 11, mul(-&bound - 1i32)), "{id:?} {lang:?}");
        }
    }
}
