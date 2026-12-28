//! De Bruijn environment for the CEK machine.
//!
//! Environments are cons-list "stacks" of values bound by enclosing
//! `Lam`s. Lookup is 1-based De Bruijn (the innermost binder is
//! index 1; index 0 is the sentinel for free variables and yields an
//! error per the Haskell reference's `checkScope` rule).
//!
//! ## Representation: shared persistent cons-list
//!
//! The environment is an `Rc`-linked cons-list — the same shape as the
//! Haskell CEK machine's `Env` (a chain of value cells). `extend` is
//! **O(1)**: it allocates a single node pointing at the existing tail
//! (an `Rc` pointer bump), so the parent environment is *shared*, never
//! copied. This is critical for deeply-recursive Plutus scripts: a naive
//! `Vec<Value>` that clones the whole vector on every binder push costs
//! O(depth) per extend and O(depth²·value_size) overall, which let a
//! single recursive Alonzo script balloon the heap to tens of GB
//! (issue #26). The CEK machine's only memory bound is the `ExBudget`
//! memory dimension, which charges *abstract* `ExMemory` units — it does
//! not account for an implementation that physically copies the
//! environment, so the representation itself must be allocation-frugal
//! and share structure the way the reference machine does.
//!
//! Lookup walks the parent chain (`O(index)`), matching the reference
//! machine's cons-list lookup.

use crate::machine::value::{equal, release, Value};
use crate::UplcError;
use std::collections::HashSet;
use std::rc::Rc;

/// A single environment cell: a bound value and a shared pointer to the
/// enclosing environment.
struct Node {
    value: Value,
    parent: Option<Rc<Node>>,
}

/// CEK environment — a shared persistent cons-list of bound values.
#[derive(Clone, Default)]
pub struct Env {
    /// Innermost binder (De Bruijn index 1). `None` is the empty env.
    head: Option<Rc<Node>>,
    /// Cached depth so `lookup` bounds-checks and `depth()` stay O(1).
    depth: usize,
}

impl Env {
    pub fn new() -> Self {
        Self::default()
    }

    /// Resolve a 1-based De Bruijn index. The innermost binder is index 1.
    ///
    /// Both failure arms below are adversary-reachable: a gossiped witness
    /// script's applied term can legitimately contain an out-of-scope
    /// variable (index 0, the free-variable sentinel) or an index deeper
    /// than the current environment — neither is a dugite-uplc bug, so
    /// both surface as [`UplcError::MachineError`], not `Internal` (#840).
    pub fn lookup(&self, index: u64) -> Result<&Value, UplcError> {
        if index == 0 {
            return Err(UplcError::MachineError(
                "CEK env: De Bruijn index 0 is the free-variable sentinel".into(),
            ));
        }
        let out_of_range = || {
            UplcError::MachineError(format!(
                "CEK env: De Bruijn index {index} out of range (env depth {})",
                self.depth
            ))
        };
        if index > self.depth as u64 {
            return Err(out_of_range());
        }
        // index 1 → head; index i → walk i-1 parents. The bound check above
        // guarantees the chain is long enough, but we resolve fallibly rather
        // than panic if a future change ever desyncs `depth` from the chain.
        let mut node: &Node = self.head.as_deref().ok_or_else(out_of_range)?;
        for _ in 1..index {
            node = node.parent.as_deref().ok_or_else(out_of_range)?;
        }
        Ok(&node.value)
    }

    /// Push a binder. O(1): the parent environment is shared, not copied.
    pub fn extend(&self, v: Value) -> Self {
        Env {
            head: Some(Rc::new(Node {
                value: v,
                parent: self.head.clone(),
            })),
            depth: self.depth + 1,
        }
    }

    pub fn depth(&self) -> usize {
        self.depth
    }

    /// Take the cells only this environment holds and append their values to
    /// `pending` (see [`release`]). Values that hold nothing are freed here.
    pub(super) fn release_into(&mut self, pending: &mut Vec<Value>) {
        let mut link = self.head.take();
        while let Some(rc) = link {
            match Rc::try_unwrap(rc) {
                Ok(node) => {
                    link = node.parent;
                    if !matches!(node.value, Value::Const(_)) {
                        pending.push(node.value);
                    }
                }
                // Still shared: the rest is reachable elsewhere.
                Err(_) => break,
            }
        }
    }

    /// Append the pairs of values at the same depth of two environments to
    /// `values`, leaving out cells that are the same or in `seen`. False if the
    /// depths differ. See [`equal`].
    pub(super) fn pairs<'a>(
        &'a self,
        other: &'a Env,
        seen: &mut HashSet<(usize, usize)>,
        values: &mut Vec<(&'a Value, &'a Value)>,
    ) -> bool {
        let (mut a, mut b) = (&self.head, &other.head);
        while let (Some(x), Some(y)) = (a, b) {
            let cells = (Rc::as_ptr(x) as usize, Rc::as_ptr(y) as usize);
            if cells.0 == cells.1 || !seen.insert(cells) {
                break;
            }
            values.push((&x.value, &y.value));
            (a, b) = (&x.parent, &y.parent);
        }
        self.depth == other.depth
    }
}

impl PartialEq for Env {
    fn eq(&self, other: &Self) -> bool {
        let mut values = Vec::new();
        self.pairs(other, &mut HashSet::new(), &mut values) && equal(values)
    }
}

impl Eq for Env {}

impl std::fmt::Debug for Env {
    /// The depth only: an environment can hold any amount of shared values.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Env(depth {})", self.depth)
    }
}

impl Drop for Env {
    /// Free the cells and the values in them iteratively: a script can build a
    /// chain, or closures within closures, many thousands deep.
    fn drop(&mut self) {
        let mut pending = Vec::new();
        self.release_into(&mut pending);
        release(pending);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::Constant;
    use num_bigint::BigInt;

    fn int_val(n: i64) -> Value {
        Value::Const(Constant::Integer(BigInt::from(n)))
    }

    #[test]
    fn empty_env_lookup_errors() {
        let env = Env::new();
        assert!(env.lookup(1).is_err());
        assert_eq!(env.depth(), 0);
    }

    #[test]
    fn index_zero_is_sentinel_error() {
        let env = Env::new().extend(int_val(1));
        assert!(matches!(env.lookup(0), Err(UplcError::MachineError(_))));
    }

    #[test]
    fn innermost_binder_is_index_1() {
        let env = Env::new().extend(int_val(10)).extend(int_val(20));
        assert_eq!(env.lookup(1).unwrap(), &int_val(20));
        assert_eq!(env.lookup(2).unwrap(), &int_val(10));
    }

    #[test]
    fn index_past_bottom_errors() {
        let env = Env::new().extend(int_val(7));
        assert!(env.lookup(2).is_err());
    }

    #[test]
    fn extend_is_non_destructive_and_shares_parent() {
        let env1 = Env::new().extend(int_val(1));
        let env2 = env1.extend(int_val(2));
        assert_eq!(env1.depth(), 1);
        assert_eq!(env2.depth(), 2);
        assert_eq!(env2.lookup(1).unwrap(), &int_val(2));
        assert_eq!(env2.lookup(2).unwrap(), &int_val(1));
        // env1 still valid and unchanged after env2 extended from it.
        assert_eq!(env1.lookup(1).unwrap(), &int_val(1));
    }

    /// A deep chain must extend in O(1) per step and drop without
    /// overflowing the stack (regression for the recursive-script heap
    /// blowup, issue #26).
    #[test]
    fn deep_chain_extends_and_drops() {
        let mut env = Env::new();
        for i in 0..200_000i64 {
            env = env.extend(int_val(i));
        }
        assert_eq!(env.depth(), 200_000);
        assert_eq!(env.lookup(1).unwrap(), &int_val(199_999));
        assert_eq!(env.lookup(200_000).unwrap(), &int_val(0));
        // Dropping `env` here exercises the iterative Drop.
    }
}
