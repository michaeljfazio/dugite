//! CEK values.

use crate::machine::env::Env;
use crate::term::{BuiltinId, Constant, DebugScope, Term};
use std::collections::HashSet;
use std::rc::Rc;

/// Extract the owned `Term` from an `Rc<Term>`.
///
/// When this is the sole live reference (ref_count == 1), `Rc::try_unwrap`
/// succeeds and moves the term out for free — zero allocation, zero copy.
/// When the env node still holds a second reference (ref_count ≥ 2), we fall
/// back to a `(*rc).clone()` — the same cost as the old `Box<Term>` path, but
/// this now happens at most once per *distinct* apply site rather than once per
/// *lookup*. For a lambda called N times from the same env binding, the Rc path
/// saves N-1 deep-clone+drop cycles over the `Box` path.
#[inline]
pub fn rc_into_term(rc: Rc<Term>) -> Term {
    Rc::try_unwrap(rc).unwrap_or_else(|rc| (*rc).clone())
}

/// A CEK value.
///
/// `Clone` is O(1) in the size of the value: the machine clones on every
/// variable lookup, and a script can use one value many times, so everything a
/// value holds is shared, as in the Haskell machine. The parts are immutable
/// once built. A shared value can stand for exponentially many nodes, so
/// nothing may walk one as if it were a tree: `PartialEq` visits each shared
/// pair of parts once, `Drop` frees each part once and without recursion, and
/// `Debug` is bounded.
#[derive(Clone)]
pub enum Value {
    Const(Constant),
    /// Lambda closure. The body is wrapped in `Rc<Term>` so that
    /// `Value::clone()` — called on every De Bruijn `Var`-lookup from
    /// the env — copies only a reference count instead of deep-cloning
    /// the full term tree.
    ///
    /// The body term is immutable after construction; sharing the same
    /// allocation between multiple closure copies is semantically
    /// identical to the old `Box<Term>` ownership model.
    Lambda {
        body: Rc<Term>,
        env: Env,
    },
    /// Delay thunk. Same `Rc`-sharing rationale as `Lambda`: the body
    /// is the frozen thunk code, cloned by reference not by value.
    Delay {
        body: Rc<Term>,
        env: Env,
    },
    Builtin {
        id: BuiltinId,
        forces: u8,
        args: Args,
    },
    Constr {
        tag: u64,
        args: Args,
    },
}

impl Value {
    pub fn is_unit(&self) -> bool {
        matches!(self, Value::Const(Constant::Unit))
    }
}

/// The arguments of a `constr` value or of a partly applied builtin: a shared
/// vector, `None` when empty so that a bare builtin allocates nothing.
#[derive(Clone, Default)]
pub struct Args(Option<Rc<Vec<Value>>>);

impl Args {
    /// Append an argument, in place if the arguments are not shared. A shared
    /// vector is copied, its values are not.
    pub fn push(&mut self, value: Value) {
        Rc::make_mut(self.0.get_or_insert_with(Default::default)).push(value);
    }

    /// The arguments as an owned vector, moved out if they are not shared.
    pub fn into_vec(mut self) -> Vec<Value> {
        self.0.take().map_or_else(Vec::new, Rc::unwrap_or_clone)
    }

    fn ptr(&self) -> usize {
        self.0.as_ref().map_or(0, |rc| Rc::as_ptr(rc) as usize)
    }
}

impl From<Vec<Value>> for Args {
    fn from(values: Vec<Value>) -> Self {
        Args((!values.is_empty()).then(|| Rc::new(values)))
    }
}

impl std::ops::Deref for Args {
    type Target = [Value];
    fn deref(&self) -> &[Value] {
        self.0.as_ref().map_or(&[], |rc| rc.as_slice())
    }
}

impl IntoIterator for Args {
    type Item = Value;
    type IntoIter = std::vec::IntoIter<Value>;
    fn into_iter(self) -> Self::IntoIter {
        self.into_vec().into_iter()
    }
}

impl Drop for Args {
    fn drop(&mut self) {
        if let Some(Ok(values)) = self.0.take().map(Rc::try_unwrap) {
            release(values);
        }
    }
}

/// Free values without recursion, however deep they nest: whatever only they
/// hold joins the list. A part that is still shared is left to its last owner.
pub(super) fn release(mut pending: Vec<Value>) {
    while let Some(value) = pending.pop() {
        match value {
            Value::Const(_) => {}
            Value::Constr { mut args, .. } | Value::Builtin { mut args, .. } => {
                if let Some(Ok(values)) = args.0.take().map(Rc::try_unwrap) {
                    pending.extend(values);
                }
            }
            Value::Lambda { mut env, .. } | Value::Delay { mut env, .. } => {
                env.release_into(&mut pending);
            }
        }
    }
}

/// Structural equality with an explicit stack. Each pair of shared parts is
/// compared once: if it was met before, it is being compared already, and any
/// difference makes the whole comparison false.
pub(super) fn equal<'a>(mut values: Vec<(&'a Value, &'a Value)>) -> bool {
    let mut seen: HashSet<(usize, usize)> = HashSet::new();
    let same_body = |a: &Rc<Term>, b: &Rc<Term>| Rc::ptr_eq(a, b) || a == b;
    while let Some((a, b)) = values.pop() {
        match (a, b) {
            (Value::Const(a), Value::Const(b)) => {
                if a != b {
                    return false;
                }
            }
            (Value::Lambda { body: a, env: ea }, Value::Lambda { body: b, env: eb })
            | (Value::Delay { body: a, env: ea }, Value::Delay { body: b, env: eb }) => {
                if !same_body(a, b) || !ea.pairs(eb, &mut seen, &mut values) {
                    return false;
                }
            }
            (
                Value::Builtin {
                    id: ia,
                    forces: fa,
                    args: a,
                },
                Value::Builtin {
                    id: ib,
                    forces: fb,
                    args: b,
                },
            ) if ia == ib && fa == fb && a.len() == b.len() => {
                if a.ptr() != b.ptr() && seen.insert((a.ptr(), b.ptr())) {
                    values.extend(a.iter().zip(b.iter()));
                }
            }
            (Value::Constr { tag: ta, args: a }, Value::Constr { tag: tb, args: b })
                if ta == tb && a.len() == b.len() =>
            {
                if a.ptr() != b.ptr() && seen.insert((a.ptr(), b.ptr())) {
                    values.extend(a.iter().zip(b.iter()));
                }
            }
            _ => return false,
        }
    }
    true
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        equal(vec![(self, other)])
    }
}

impl Eq for Value {}

impl std::fmt::Debug for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Some(_scope) = DebugScope::enter() else {
            return f.write_str("…");
        };
        match self {
            Value::Const(c) => f.debug_tuple("Const").field(c).finish(),
            Value::Lambda { env, .. } => f.debug_struct("Lambda").field("env", env).finish(),
            Value::Delay { env, .. } => f.debug_struct("Delay").field("env", env).finish(),
            Value::Builtin { id, forces, args } => f
                .debug_struct("Builtin")
                .field("id", id)
                .field("forces", forces)
                .field("args", args)
                .finish(),
            Value::Constr { tag, args } => f
                .debug_struct("Constr")
                .field("tag", tag)
                .field("args", args)
                .finish(),
        }
    }
}

impl std::fmt::Debug for Args {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use num_bigint::BigInt;

    #[test]
    fn const_integer_inequality() {
        let a = Value::Const(Constant::Integer(BigInt::from(1)));
        let b = Value::Const(Constant::Integer(BigInt::from(2)));
        assert_ne!(a, b);
    }

    #[test]
    fn unit_predicate() {
        assert!(Value::Const(Constant::Unit).is_unit());
        assert!(!Value::Const(Constant::Bool(true)).is_unit());
    }

    /// #838 Fix 2: cloning a `Value::Const(Constant::Data(..))` — the CEK
    /// env-lookup hot path exercised on every `(var ctx)` reference to a
    /// large ScriptContext — must be an O(1) refcount bump, not an
    /// O(size) deep clone of the `Data` tree. `Value` derives `Clone`, so
    /// this pins the *representation* invariant that makes that true:
    /// `Constant::Data` holds an `Rc<Data>`, and cloning it shares the
    /// allocation (`Rc::ptr_eq`) rather than reallocating.
    #[test]
    fn const_data_clone_shares_rc_allocation_not_deep_clone() {
        let data = Rc::new(crate::data::Data::I(BigInt::from(42)));
        let v = Value::Const(Constant::Data(Rc::clone(&data)));

        // Simulate two separate CEK env lookups of the same bound value
        // (e.g. two `(var ctx)` occurrences in the compiled term).
        let looked_up_once = v.clone();
        let looked_up_twice = v.clone();

        let Value::Const(Constant::Data(rc1)) = looked_up_once else {
            panic!("expected Const(Data(_))");
        };
        let Value::Const(Constant::Data(rc2)) = looked_up_twice else {
            panic!("expected Const(Data(_))");
        };
        assert!(
            Rc::ptr_eq(&data, &rc1) && Rc::ptr_eq(&data, &rc2),
            "Value::clone() on a Data constant must share the allocation via Rc, \
             not deep-clone the Data tree"
        );
        // data(1) + v's own Rc(2) + rc1(3) + rc2(4) — every clone is a
        // pointer, never a fresh allocation.
        assert_eq!(Rc::strong_count(&data), 4);
    }

    #[test]
    fn lambda_eq_requires_same_body() {
        let l1 = Value::Lambda {
            body: Rc::new(Term::Var(1)),
            env: Env::new(),
        };
        let l2 = Value::Lambda {
            body: Rc::new(Term::Var(1)),
            env: Env::new(),
        };
        assert_eq!(l1, l2);
    }

    #[test]
    fn lambda_clone_shares_body_rc() {
        // Cloning a Lambda bumps the Rc refcount — the body allocation
        // is shared, not duplicated.
        let body = Rc::new(Term::Var(1));
        let l1 = Value::Lambda {
            body: Rc::clone(&body),
            env: Env::new(),
        };
        let l2 = l1.clone();
        // Both l1 and l2 share the same Rc allocation as `body`.
        assert_eq!(Rc::strong_count(&body), 3); // body + l1.body + l2.body
        assert_eq!(l1, l2);
    }

    /// One level of nesting around a value, for each kind that holds values.
    /// `twice` puts the value in two places.
    fn wrap(kind: usize, v: &Value, twice: bool) -> Value {
        let held: Vec<Value> = vec![v.clone(); if twice { 2 } else { 1 }];
        let env = || held.iter().fold(Env::new(), |env, v| env.extend(v.clone()));
        let body = || Rc::new(Term::Var(1));
        match kind {
            0 => Value::Constr {
                tag: 0,
                args: held.into(),
            },
            1 => Value::Builtin {
                id: BuiltinId::ChooseData,
                forces: 1,
                args: held.into(),
            },
            2 => Value::Lambda {
                body: body(),
                env: env(),
            },
            _ => Value::Delay {
                body: body(),
                env: env(),
            },
        }
    }

    fn nested(kinds: &[usize], levels: usize, twice: bool) -> Value {
        let unit = Value::Const(Constant::Unit);
        (0..levels).fold(unit, |v, i| wrap(kinds[i % kinds.len()], &v, twice))
    }

    const KINDS: [&[usize]; 5] = [&[0], &[1], &[2], &[3], &[0, 1, 2, 3]];

    /// 60 doubled levels stand for 2^60 nodes: every operation must see the
    /// sharing. A failure of this test does not end.
    #[test]
    fn a_value_doubled_60_times_is_60_values() {
        for kinds in KINDS {
            let (a, b) = (nested(kinds, 60, true), nested(kinds, 60, true));
            assert!(a == b, "{kinds:?}");
            assert!(a != nested(kinds, 59, true), "{kinds:?}");
            let other = wrap(kinds[0], &nested(kinds, 60, true), true);
            assert!(a != other, "{kinds:?}");
            assert!(format!("{a:?}").len() < 1 << 20, "{kinds:?}");
            assert!(!a.is_unit());
            let copies = vec![a.clone(); 1000];
            drop(a);
            drop(copies);
        }
    }

    /// No operation recurses once per level: a stack of 256 KiB (a node's
    /// worker threads have 2 MiB) is enough for values 100,000 levels deep.
    #[test]
    fn a_value_nested_100000_deep_needs_no_stack() {
        let run = || {
            for kinds in KINDS {
                let (a, b) = (nested(kinds, 100_000, false), nested(kinds, 100_000, false));
                assert!(a == b, "{kinds:?}");
                assert!(!format!("{a:?}").is_empty());
                drop(a.clone());
                drop(a);
                drop(b);
            }
        };
        let thread = std::thread::Builder::new().stack_size(256 * 1024);
        thread
            .spawn(run)
            .expect("spawn")
            .join()
            .expect("no overflow");
    }

    #[test]
    fn values_differ_in_any_held_part() {
        let int = |n: i64| Value::Const(Constant::Integer(BigInt::from(n)));
        for kind in 0..4 {
            assert_ne!(wrap(kind, &int(1), true), wrap(kind, &int(2), true));
            assert_ne!(wrap(kind, &int(1), true), wrap(kind, &int(1), false));
            assert_eq!(wrap(kind, &int(1), true), wrap(kind, &int(1), true));
        }
    }

    /// Appending to shared arguments leaves the other owner's alone.
    #[test]
    fn push_does_not_change_a_shared_owner() {
        let mut a = Args::from(vec![Value::Const(Constant::Unit)]);
        let b = a.clone();
        a.push(Value::Const(Constant::Bool(true)));
        assert_eq!((a.len(), b.len()), (2, 1));
        assert_eq!(Args::default().len(), 0);
    }
}
